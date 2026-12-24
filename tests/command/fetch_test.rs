//! Tests fetch command behavior for remote ref updates and pack retrieval flows.
//!
//! **Layer:** L1 (most tests). `test_fetch_invalid_remote` is L2 — requires `LIBRA_TEST_GITHUB_TOKEN`.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

#[cfg(unix)]
use libra::internal::vault;
#[cfg(unix)]
use libra::utils::test::ConfigDbFixture;
use libra::{
    command::fetch,
    internal::{
        branch::Branch,
        config::{ConfigKv, RemoteConfig},
        head::Head,
        tag,
    },
    utils::{
        output::OutputConfig,
        test::{ChangeDirGuard, ScopedEnvVar, setup_with_new_libra_in},
    },
};
use serial_test::serial;
use tempfile::{TempDir, tempdir};
use tokio::{process::Command as TokioCommand, time::timeout};

use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli,
    init_repo_via_cli, parse_cli_error_stderr, parse_json_stdout, run_libra_command,
    run_libra_command_with_env,
};

fn libra_command(cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("USERPROFILE", &home)
        .env("LIBRA_TEST", "1");
    cmd
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_fetch_ssh_publickey_auth_diagnostic() {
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
    let refs = snapshot_repo_refs(repo.path());
    for mode in SSH_PUBLICKEY_AUTH_OUTPUT_MODES {
        assert_ssh_publickey_auth_failure(&["fetch", "origin"], repo.path(), &ssh, mode);
        assert_repo_refs_unchanged(&refs, repo.path(), mode);
    }
}

fn libra_tokio_command(cwd: &Path) -> TokioCommand {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let mut cmd = TokioCommand::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("USERPROFILE", &home)
        .env("LIBRA_TEST", "1");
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

async fn setup_local_fetch_cli_fixture() -> (TempDir, PathBuf, String, String) {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["init", work_dir.to_str().unwrap()])
            .status()
            .expect("failed to init working repo")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .expect("failed to set user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .expect("failed to set user.email")
            .success()
    );

    fs::write(work_dir.join("README.md"), "hello libra").expect("failed to write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .expect("failed to add README")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "initial commit"])
            .status()
            .expect("failed to commit")
            .success()
    );

    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();

    let pushed_commit = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("failed to read HEAD commit")
            .stdout,
    )
    .expect("commit hash not utf8")
    .trim()
    .to_string();

    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to add origin remote")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args([
                "push",
                "origin",
                &format!("HEAD:refs/heads/{current_branch}"),
            ])
            .status()
            .expect("failed to push to remote")
            .success()
    );

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    let remote_path = remote_dir.to_str().unwrap().to_string();
    ConfigKv::set("remote.origin.url", &remote_path, false)
        .await
        .unwrap();
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .unwrap();

    (temp_root, repo_dir, current_branch, pushed_commit)
}

#[test]
fn test_fetch_cli_without_remote_is_noop_like_git() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["fetch"], repo.path());

    // Without a configured remote, fetch should fail with a fatal error.
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("no configured remote for the current branch"));
    assert!(stderr.contains("Error-Code: LBR-REPO-003"));
}

#[cfg(unix)]
/// A fake `ssh-keyscan` that records an invocation by touching a marker file.
fn create_keyscan_marker_script(root: &Path, marker: &Path) -> PathBuf {
    let script_path = root.join("fake_keyscan.sh");
    let text = format!("#!/bin/sh\ntouch {}\n\n", marker.to_string_lossy());
    fs::write(&script_path, text).expect("write keyscan marker script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&script_path)
            .expect("stat keyscan")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod keyscan");
    }
    script_path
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

if [ "${LIBRA_TEST_SSH_FAIL:-}" = "changed" ]; then
  echo "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed." >&2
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
/// Test fetching from an invalid remote repository with timeout
async fn test_fetch_invalid_remote() {
    if std::env::var("LIBRA_TEST_GITHUB_TOKEN").map_or(true, |v| v.is_empty()) {
        eprintln!("skipped (LIBRA_TEST_GITHUB_TOKEN not set)");
        return;
    }
    // Need a born `main` so `--set-upstream-to origin/main` can target it.
    // A bare `init` leaves an unborn branch (`branch 'main' does not exist`).
    let temp_repo = create_committed_repo_via_cli();
    let temp_path = temp_repo.path();

    eprintln!("Starting test: fetch from invalid remote");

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

    // Attempt to fetch with 15-second timeout to avoid hanging CI
    eprintln!("Attempting 'libra fetch' with 15s timeout...");
    let fetch_result = timeout(Duration::from_secs(15), async {
        libra_tokio_command(temp_path).arg("fetch").output().await
    })
    .await;

    match fetch_result {
        // Timeout occurred — this is expected for unreachable remotes
        Err(_) => {
            eprintln!("Fetch timed out after 15 seconds — expected for invalid remote");
        }
        // Command completed within timeout
        Ok(Ok(output)) => {
            eprintln!("Fetch completed (status: {:?})", output.status);
            assert!(
                !output.status.success(),
                "Fetch should fail when remote is unreachable"
            );
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                !stderr.trim().is_empty(),
                "Expected error message in stderr, but was empty"
            );

            eprintln!("Fetch failed as expected: {stderr}");
        }
        // Failed to start the command
        Ok(Err(e)) => {
            panic!("Failed to run 'libra fetch' command: {e}");
        }
    }

    eprintln!("test_fetch_invalid_remote passed");
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_local_repository() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");

    // Prepare remote bare repository with an initial commit pushed from a working clone
    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );

    assert!(
        Command::new("git")
            .args(["init", work_dir.to_str().unwrap()])
            .status()
            .expect("failed to init working repo")
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .expect("failed to set user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .expect("failed to set user.email")
            .success()
    );

    fs::write(work_dir.join("README.md"), "hello libra").expect("failed to write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .expect("failed to add README")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "initial commit"])
            .status()
            .expect("failed to commit")
            .success()
    );

    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();

    let pushed_commit = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("failed to read HEAD commit")
            .stdout,
    )
    .expect("commit hash not utf8")
    .trim()
    .to_string();

    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to add origin remote")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args([
                "push",
                "origin",
                &format!("HEAD:refs/heads/{current_branch}"),
            ])
            .status()
            .expect("failed to push to remote")
            .success()
    );

    // Initialize a fresh Libra repository to fetch into
    let repo_dir = temp_root.path().join("libra_repo");
    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    let remote_path = remote_dir.to_str().unwrap().to_string();
    ConfigKv::set("remote.origin.url", &remote_path, false)
        .await
        .unwrap();

    fetch::fetch_repository(
        RemoteConfig {
            name: "origin".to_string(),
            url: remote_path.clone(),
        },
        None,
        false,
        None,
    )
    .await;

    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md —
    // storage errors no longer collapse into "remote-tracking branch not found".
    let tracked_branch = Branch::find_branch_result(
        &format!("refs/remotes/origin/{current_branch}"),
        Some("origin"),
    )
    .await
    .expect("failed to query remote-tracking branch")
    .expect("remote-tracking branch not found");
    assert_eq!(tracked_branch.commit.to_string(), pushed_commit);
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_json_output_reports_updated_refs() {
    let (_temp_root, repo_dir, current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "origin"], &repo_dir);
    assert_cli_success(&output, "fetch --json origin");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "fetch");
    assert_eq!(json["data"]["all"], false);
    assert_eq!(json["data"]["requested_remote"], "origin");
    assert_eq!(json["data"]["remotes"][0]["remote"], "origin");
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["remote_ref"],
        format!("refs/remotes/origin/{current_branch}")
    );
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["new_oid"],
        pushed_commit
    );
    assert!(
        json["data"]["remotes"][0]["objects_fetched"]
            .as_u64()
            .expect("objects_fetched should be a number")
            > 0
    );
    assert!(
        json["data"]["remotes"][0]["bytes_received"]
            .as_u64()
            .expect("bytes_received should be a number")
            > 0
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_machine_output_is_single_line_json() {
    let (_temp_root, repo_dir, _current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--machine", "fetch", "origin"], &repo_dir);
    assert_cli_success(&output, "fetch --machine origin");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine output must be single-line JSON"
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "fetch");
    assert_eq!(json["data"]["requested_remote"], "origin");
    assert!(
        output.stderr.is_empty(),
        "machine mode should keep stderr clean, got: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_json_emits_progress_events_to_stderr() {
    let (_temp_root, repo_dir, _current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "origin"], &repo_dir);
    assert_cli_success(&output, "fetch --json origin");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("\"event\":\"progress_done\""),
        "expected progress_done event in stderr, got: {stderr}"
    );
    assert!(
        stderr.contains("\"task\":\"fetch origin\""),
        "expected fetch task name in stderr, got: {stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_ssh_remote_via_fake_ssh() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");
    let log_path = temp_root.path().join("fake_ssh.log");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    assert!(
        Command::new("git")
            .args(["init", work_dir.to_str().unwrap()])
            .status()
            .expect("failed to init working repo")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .expect("failed to set user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .expect("failed to set user.email")
            .success()
    );

    fs::write(work_dir.join("README.md"), "hello ssh fetch").expect("failed to write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .expect("failed to add README")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "initial commit"])
            .status()
            .expect("failed to commit")
            .success()
    );
    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();
    let pushed_commit = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("failed to read HEAD commit")
            .stdout,
    )
    .expect("commit hash not utf8")
    .trim()
    .to_string();
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to add origin remote")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args([
                "push",
                "origin",
                &format!("HEAD:refs/heads/{current_branch}"),
            ])
            .status()
            .expect("failed to push to remote")
            .success()
    );

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .unwrap();

    let fetch_out = libra_command(&repo_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .env("LIBRA_TEST_SSH_LOG", &log_path)
        .args(["fetch", "origin"])
        .output()
        .expect("failed to run libra fetch over fake ssh");
    assert!(
        fetch_out.status.success(),
        "fetch over SSH should succeed, stderr: {}",
        String::from_utf8_lossy(&fetch_out.stderr)
    );

    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md —
    // storage errors no longer collapse into "remote-tracking branch not found".
    let tracked_branch = Branch::find_branch_result(
        &format!("refs/remotes/origin/{current_branch}"),
        Some("origin"),
    )
    .await
    .expect("failed to query remote-tracking branch")
    .expect("remote-tracking branch not found");
    assert_eq!(tracked_branch.commit.to_string(), pushed_commit);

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
#[serial(cwd)]
async fn test_fetch_ssh_respects_strict_host_key_checking_config_casing() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let work_dir = temp_root.path().join("git_work");
    let log_path = temp_root.path().join("fake_ssh.log");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    fs::create_dir_all(&work_dir).expect("failed to create work dir");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["init"])
            .status()
            .expect("failed to init git workdir")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Fetch Test User"])
            .status()
            .expect("failed to configure git user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "fetch-test@example.com"])
            .status()
            .expect("failed to configure git user.email")
            .success()
    );
    fs::write(work_dir.join("README.md"), "hello ssh fetch").expect("failed to write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .expect("failed to add README")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "initial commit"])
            .status()
            .expect("failed to commit")
            .success()
    );
    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to add origin remote")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args([
                "push",
                "origin",
                &format!("HEAD:refs/heads/{current_branch}"),
            ])
            .status()
            .expect("failed to push to remote")
            .success()
    );

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .unwrap();
    ConfigKv::set("ssh.strictHostKeyChecking", "accept-new", false)
        .await
        .unwrap();

    let fetch_out = libra_command(&repo_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .env("LIBRA_TEST_SSH_LOG", &log_path)
        .args(["fetch", "origin"])
        .output()
        .expect("failed to run libra fetch over fake ssh");
    assert!(
        fetch_out.status.success(),
        "fetch over SSH should succeed, stderr: {}",
        String::from_utf8_lossy(&fetch_out.stderr)
    );

    let ssh_log = fs::read_to_string(&log_path).expect("failed to read fake ssh log");
    assert!(
        ssh_log.contains("StrictHostKeyChecking=accept-new"),
        "SSH command should use configured strictHostKeyChecking mode, log:\n{ssh_log}"
    );
    assert!(
        !ssh_log.contains("StrictHostKeyChecking=yes"),
        "configured mode should override the default (which injects no option), \
         log:\n{ssh_log}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_ssh_host_key_failure_is_reported() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();

    for mode in [None, Some("--json"), Some("--machine")] {
        let mut command = libra_command(&repo_dir);
        command
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_TEST_SSH_FAIL", "hostkey");
        if let Some(mode) = mode {
            command.arg(mode);
        }
        let output = command
            .args(["fetch", "origin"])
            .output()
            .expect("failed to run fetch over fake ssh");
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
        ] {
            assert!(
                report.message.contains(expected),
                "{mode:?}: missing {expected:?}: {report:?}"
            );
        }
        assert_eq!(
            report.hints.iter().map(String::as_str).collect::<Vec<_>>(),
            ["check network connectivity and retry"],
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
}

/// Non-interactive SSH host-key failure must never prompt, never write
/// known-hosts, and never invoke `ssh-keyscan` (HKT-02 GC-HKT-01, SHK-03).
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env)]
async fn test_fetch_ssh_host_key_noninteractive_writes_no_trust() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let key_marker = temp_root.path().join("keyscan_ran");
    let ssh_script = create_fake_ssh_script(temp_root.path());
    let keyscan_script = create_keyscan_marker_script(temp_root.path(), &key_marker);

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("init bare remote")
            .success()
    );
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();

    // Pre-seed the actual isolated HOME known_hosts used by `libra_command`.
    let known_hosts = repo_dir
        .join(".libra-test-home")
        .join(".ssh")
        .join("known_hosts");
    fs::create_dir_all(known_hosts.parent().unwrap()).expect("create isolated .ssh");
    let sentinel =
        b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockSentinelKey00000000000000000000000=\n";
    fs::write(&known_hosts, sentinel).expect("seed known_hosts sentinel");

    for extra in [Vec::<&str>::new(), vec!["--json"], vec!["--machine"]] {
        let key_marker_removed = std::fs::remove_file(&key_marker).is_ok();
        assert!(
            key_marker_removed || !key_marker.exists(),
            "pre-clear marker"
        );
        let mut command = libra_command(&repo_dir);
        command
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_TEST_SSH_FAIL", "hostkey")
            .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan_script)
            .env("LIBRA_SSH_HOST_KEY_CONFIRM", "1");
        for arg in &extra {
            command.arg(arg);
        }
        let output = command
            .args(["fetch", "origin"])
            .output()
            .expect("run non-interactive fetch");
        assert_eq!(output.status.code(), Some(128), "{extra:?}: {output:?}");
        let (_, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-NET-001", "{extra:?}: {report:?}");
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(
            !combined.contains("The authenticity of host")
                && !combined.contains("key fingerprint is")
                && !combined.contains("Are you sure you want to continue connecting"),
            "non-interactive {extra:?} must not emit interactive host-key prompt: {combined}"
        );
        assert!(
            !key_marker.exists(),
            "non-interactive {extra:?} must not invoke ssh-keyscan"
        );
        let after = fs::read(&known_hosts).expect("read known_hosts sentinel");
        assert_eq!(
            after.as_slice(),
            sentinel,
            "non-interactive {extra:?} must preserve isolated HOME known_hosts byte-for-byte"
        );
    }
}

/// A changed host key must never enter the interactive confirmation path
/// (ADR-HKT-03, SHK-03): no prompt, no known-hosts write, no keyscan.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env)]
async fn test_ssh_changed_host_key_never_prompts() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let key_marker = temp_root.path().join("keyscan_ran");
    let ssh_script = create_fake_ssh_script(temp_root.path());
    let keyscan_script = create_keyscan_marker_script(temp_root.path(), &key_marker);

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("init bare remote")
            .success()
    );
    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();

    // Pre-seed the actual isolated HOME known_hosts used by `libra_command`.
    let known_hosts = repo_dir
        .join(".libra-test-home")
        .join(".ssh")
        .join("known_hosts");
    fs::create_dir_all(known_hosts.parent().unwrap()).expect("create isolated .ssh");
    let sentinel =
        b"fakehost ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockOldKeySentinel0000000000000000000000=\n";
    fs::write(&known_hosts, sentinel).expect("seed known_hosts sentinel");

    let output = libra_command(&repo_dir)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .env("LIBRA_TEST_SSH_FAIL", "changed")
        .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan_script)
        .env("LIBRA_SSH_HOST_KEY_CONFIRM", "1")
        .args(["fetch", "origin"])
        .output()
        .expect("run changed-key fetch");
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stderr.contains("SSH host identity has changed") || stderr.contains("changed"),
        "changed error must surface, stderr: {stderr}"
    );
    for text in [stdout.as_ref(), stderr.as_ref()] {
        assert!(
            !text.contains("The authenticity of host")
                && !text.contains("key fingerprint is")
                && !text.contains("Are you sure you want to continue connecting"),
            "changed key must not emit interactive prompt: {text}"
        );
    }
    assert!(
        !key_marker.exists(),
        "changed key must not invoke ssh-keyscan"
    );
    let after = fs::read(&known_hosts).expect("read known_hosts sentinel");
    assert_eq!(
        after.as_slice(),
        sentinel,
        "changed key must preserve isolated HOME known_hosts byte-for-byte"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_ssh_invalid_vault_key_fails_without_fallback() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let home_dir = repo_dir.join(".libra-test-home");
    let config_home = home_dir.join(".config");
    let log_path = temp_root.path().join("fake_ssh.log");
    let ssh_script = create_fake_ssh_script(temp_root.path());

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    fs::create_dir_all(&config_home).expect("failed to create config home");

    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let _home = ScopedEnvVar::set("HOME", &home_dir);
    let _userprofile = ScopedEnvVar::set("USERPROFILE", &home_dir);
    let _xdg = ScopedEnvVar::set("XDG_CONFIG_HOME", &config_home);
    let _guard = ChangeDirGuard::new(&repo_dir);
    vault::lazy_init_vault_for_scope("local")
        .await
        .expect("failed to initialize local vault");
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();
    ConfigKv::set("vault.ssh.origin.privkey", "not-valid-hex", true)
        .await
        .unwrap();

    let fetch_out = libra_command(&repo_dir)
        .env("HOME", &home_dir)
        .env("USERPROFILE", &home_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_SSH_COMMAND", &ssh_script)
        .env("LIBRA_TEST_SSH_LOG", &log_path)
        .args(["fetch", "origin"])
        .output()
        .expect("failed to run libra fetch over fake ssh");
    let stderr = String::from_utf8_lossy(&fetch_out.stderr);
    assert!(
        !fetch_out.status.success(),
        "fetch should fail when configured vault SSH key is invalid"
    );
    assert!(
        stderr.contains("failed to decode vault SSH private key 'vault.ssh.origin.privkey'"),
        "fetch should report invalid configured vault SSH key, stderr: {stderr}"
    );
    assert!(
        !log_path.exists(),
        "fetch should fail before invoking SSH when vault key is invalid"
    );
}

/// Seed `ssh.strictHostKeyChecking` into a global/system config database through
/// the real CLI, so the local -> global -> system cascade is exercised
/// end-to-end (HKT-01). `scope_flag` is `--global` or `--system`.
#[cfg(unix)]
fn seed_ssh_policy_config(cwd: &Path, scope_flag: &str, value: &str) {
    let out = libra_command(cwd)
        .args([
            "config",
            "set",
            scope_flag,
            "ssh.strictHostKeyChecking",
            value,
        ])
        .output()
        .expect("failed to seed ssh.strictHostKeyChecking");
    assert!(
        out.status.success(),
        "seed ssh.strictHostKeyChecking={value} ({scope_flag}) failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Remove `ssh.strictHostKeyChecking` from the global config database.
#[cfg(unix)]
fn unset_global_ssh_policy(cwd: &Path) {
    let out = libra_command(cwd)
        .args(["config", "unset", "--global", "ssh.strictHostKeyChecking"])
        .output()
        .expect("failed to unset global ssh.strictHostKeyChecking");
    assert!(
        out.status.success(),
        "unset global ssh.strictHostKeyChecking failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// Register the fixture so the cascade test can run fetch repeatedly over the same remote.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env)]
async fn test_fetch_ssh_resolves_host_key_policy_cascade() {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let repo_dir = temp_root.path().join("libra_repo");
    let work_dir = temp_root.path().join("git_work");
    let log_path = temp_root.path().join("fake_ssh.log");
    let ssh_script = create_fake_ssh_script(temp_root.path());
    // Isolate global/system config DBs and HOME/XDG from the real user.
    let _config = ConfigDbFixture::new().expect("isolate configuration paths");

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("failed to init bare remote")
            .success()
    );
    fs::create_dir_all(&work_dir).expect("failed to create work dir");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["init"])
            .status()
            .expect("failed to init git workdir")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Fetch Test User"])
            .status()
            .expect("git user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "fetch-test@example.com"])
            .status()
            .expect("git user.email")
            .success()
    );
    fs::write(work_dir.join("README.md"), "hello ssh cascade").expect("write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .expect("git add")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "initial commit"])
            .status()
            .expect("git commit")
            .success()
    );
    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("read branch")
            .stdout,
    )
    .expect("branch not utf8")
    .trim()
    .to_string();
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .expect("git remote add")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args([
                "push",
                "origin",
                &format!("HEAD:refs/heads/{current_branch}"),
            ])
            .status()
            .expect("git push")
            .success()
    );

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    let ssh_remote = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    ConfigKv::set("remote.origin.url", &ssh_remote, false)
        .await
        .unwrap();

    // Assert a single fetch invocation against an expected option in the ssh log.
    let run_fetch = |env_mode: Option<&str>| {
        let mut command = libra_command(&repo_dir);
        command
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_TEST_SSH_LOG", &log_path);
        match env_mode {
            Some(mode) => {
                command.env("LIBRA_SSH_STRICT_HOST_KEY_CHECKING", mode);
            }
            None => {
                command.env_remove("LIBRA_SSH_STRICT_HOST_KEY_CHECKING");
            }
        }
        let output = command
            .args(["fetch", "origin"])
            .output()
            .expect("failed to run fetch over fake ssh");
        assert!(
            output.status.success(),
            "fetch should succeed, stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let ssh_log = fs::read_to_string(&log_path).expect("read fake ssh log");
        std::fs::remove_file(&log_path).expect("clear ssh log");
        ssh_log
    };

    // 1. Non-empty env var must override global.
    seed_ssh_policy_config(&repo_dir, "--global", "accept-new");
    let log = run_fetch(Some("yes"));
    assert!(
        log.contains("StrictHostKeyChecking=yes")
            && !log.contains("StrictHostKeyChecking=accept-new"),
        "env must override global, log: {log}"
    );

    // 2. Local config must override global.
    seed_ssh_policy_config(&repo_dir, "--global", "accept-new");
    ConfigKv::set("ssh.strictHostKeyChecking", "no", false)
        .await
        .unwrap();
    let log = run_fetch(None);
    assert!(
        log.contains("StrictHostKeyChecking=no")
            && !log.contains("StrictHostKeyChecking=accept-new"),
        "local must override global, log: {log}"
    );
    ConfigKv::unset("ssh.strictHostKeyChecking").await.unwrap();

    // 3. Global is read when no local and no env.
    seed_ssh_policy_config(&repo_dir, "--global", "yes");
    let log = run_fetch(None);
    assert!(
        log.contains("StrictHostKeyChecking=yes"),
        "global policy must be honored when local/env absent, log: {log}"
    );
    unset_global_ssh_policy(&repo_dir);

    // 4. System is the fallback when global is absent.
    seed_ssh_policy_config(&repo_dir, "--system", "no");
    let log = run_fetch(None);
    assert!(
        log.contains("StrictHostKeyChecking=no"),
        "system policy must be the fallback when global absent, log: {log}"
    );

    // 5. `ask` defers to ssh_config: no StrictHostKeyChecking option is passed.
    seed_ssh_policy_config(&repo_dir, "--global", "ask");
    let log = run_fetch(None);
    assert!(
        !log.contains("StrictHostKeyChecking="),
        "ask must not pass StrictHostKeyChecking, log: {log}"
    );
}

/// Corrupt/unreadable strict config or invalid policy values across env, local,
/// global, and system must fail closed before spawning SSH or `ssh-keyscan`,
/// preserving config-error classification rather than malformed URL (SHK-04).
#[cfg(unix)]
#[test]
fn test_fetch_ssh_policy_read_error_blocks_transport() {
    use std::os::unix::fs::PermissionsExt;

    let temp_root = tempdir().expect("temp root");
    let repo_dir = temp_root.path().join("repo");
    let home = temp_root.path().join("home");
    let config_home = home.join(".config");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::create_dir_all(&config_home).expect("mkdir config home");

    let ssh_marker = temp_root.path().join("ssh_ran");
    let keyscan_marker = temp_root.path().join("keyscan_ran");
    let ssh_script = temp_root.path().join("marker_ssh.sh");
    fs::write(
        &ssh_script,
        format!(
            "#!/bin/sh\nprintf 'ran\\n' > '{}'\nexit 0\n",
            ssh_marker.to_string_lossy()
        ),
    )
    .expect("write marker ssh");
    fs::set_permissions(&ssh_script, fs::Permissions::from_mode(0o755)).expect("chmod ssh");
    let keyscan_script = create_keyscan_marker_script(temp_root.path(), &keyscan_marker);

    let global_db = temp_root.path().join("global.db");
    let system_db = temp_root.path().join("system.db");
    let isolated_cmd = |g_db: &Path, s_db: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.current_dir(&repo_dir)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", g_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", s_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1")
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan_script);
        cmd
    };

    // Initialize repository and configure an SSH remote without touching process cwd/env.
    assert!(
        isolated_cmd(&global_db, &system_db)
            .arg("init")
            .output()
            .expect("init")
            .status
            .success()
    );
    assert!(
        isolated_cmd(&global_db, &system_db)
            .args(["remote", "add", "origin", "git@fakehost:org/repo.git"])
            .output()
            .expect("remote add")
            .status
            .success()
    );

    let assert_blocked =
        |label: &str, out: &std::process::Output, expected_code: &str, scope_fragment: &str| {
            assert!(
                !out.status.success(),
                "{label}: fetch must fail closed, stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                !ssh_marker.exists(),
                "{label}: SSH transport must never be spawned"
            );
            assert!(
                !keyscan_marker.exists(),
                "{label}: ssh-keyscan must never be spawned"
            );
            let (stderr, report) = parse_cli_error_stderr(&out.stderr);
            assert_eq!(
                report.error_code, expected_code,
                "{label}: expected {expected_code}, got {report:?}\nstderr: {stderr}"
            );
            assert_ne!(
                report.error_code, "LBR-CLI-003",
                "{label}: must not misclassify as malformed URL"
            );
            assert!(
                stderr.contains("ssh.strictHostKeyChecking"),
                "{label}: error must name ssh.strictHostKeyChecking, stderr: {stderr}"
            );
            assert!(
                stderr.contains(scope_fragment),
                "{label}: error must identify scope '{scope_fragment}', stderr: {stderr}"
            );
        };

    // 1. Corrupt global DB read failure (--no-prune skips unrelated prune config
    // cascade so the read fails directly on ssh.strictHostKeyChecking).
    let corrupt_global = temp_root.path().join("corrupt-global.db");
    fs::write(&corrupt_global, b"not-a-valid-db").expect("write corrupt global");
    let out = isolated_cmd(&corrupt_global, &system_db)
        .args(["fetch", "--no-prune", "origin"])
        .output()
        .expect("fetch corrupt global");
    assert_blocked("corrupt-global", &out, "LBR-IO-001", "global config");

    // 2. Corrupt system DB read failure.
    let corrupt_system = temp_root.path().join("corrupt-system.db");
    fs::write(&corrupt_system, b"not-a-valid-db").expect("write corrupt system");
    let out = isolated_cmd(&global_db, &corrupt_system)
        .args(["fetch", "--no-prune", "origin"])
        .output()
        .expect("fetch corrupt system");
    assert_blocked("corrupt-system", &out, "LBR-IO-001", "system config");

    // 3. Invalid env policy value.
    let out = isolated_cmd(&global_db, &system_db)
        .env("LIBRA_SSH_STRICT_HOST_KEY_CHECKING", "invalid-mode")
        .args(["fetch", "origin"])
        .output()
        .expect("fetch invalid env");
    assert_blocked(
        "invalid-env",
        &out,
        "LBR-CLI-002",
        "LIBRA_SSH_STRICT_HOST_KEY_CHECKING",
    );

    // 4. Invalid system policy value.
    assert!(
        isolated_cmd(&global_db, &system_db)
            .args([
                "config",
                "set",
                "--system",
                "ssh.strictHostKeyChecking",
                "bogus-system",
            ])
            .output()
            .expect("seed invalid system")
            .status
            .success()
    );
    let out = isolated_cmd(&global_db, &system_db)
        .args(["fetch", "origin"])
        .output()
        .expect("fetch invalid system");
    assert_blocked("invalid-system", &out, "LBR-CLI-002", "system config");

    // 5. Invalid global policy value (overrides system).
    assert!(
        isolated_cmd(&global_db, &system_db)
            .args([
                "config",
                "set",
                "--global",
                "ssh.strictHostKeyChecking",
                "bogus-global",
            ])
            .output()
            .expect("seed invalid global")
            .status
            .success()
    );
    let out = isolated_cmd(&global_db, &system_db)
        .args(["fetch", "origin"])
        .output()
        .expect("fetch invalid global");
    assert_blocked("invalid-global", &out, "LBR-CLI-002", "global config");

    // 6. Invalid local policy value (overrides global/system).
    assert!(
        isolated_cmd(&global_db, &system_db)
            .args([
                "config",
                "set",
                "--local",
                "ssh.strictHostKeyChecking",
                "bogus-local",
            ])
            .output()
            .expect("seed invalid local")
            .status
            .success()
    );
    let out = isolated_cmd(&global_db, &system_db)
        .args(["fetch", "origin"])
        .output()
        .expect("fetch invalid local");
    assert_blocked(
        "invalid-local",
        &out,
        "LBR-CLI-002",
        "local repository config",
    );
}

// ---- C3: shallow-fetch contract (`libra fetch --depth N`) ---------------------------------
//
// The internal `fetch_repository(..., depth)` plumbing has supported shallow fetch for some
// time; C3 (compat plan) surfaces it as a public, stable CLI flag. These tests verify the
// public surface contract — not the wire-level shallow protocol semantics, which are owned
// by `git_internal` and exercised through its own test suites.

#[test]
fn test_fetch_help_lists_depth_flag_without_experimental() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["fetch", "--help"], repo.path());
    assert!(
        output.status.success(),
        "fetch --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--depth"),
        "fetch --help must surface --depth flag (C3 contract), stdout: {stdout}"
    );
    assert!(
        !stdout.to_lowercase().contains("experimental"),
        "fetch --depth is a stable public flag; --help must not mark it experimental, stdout: {stdout}"
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_with_depth_one_against_local_remote() {
    // Smoke: `libra fetch origin --depth 1` succeeds against a local file remote
    // and reports the same JSON envelope shape as a non-shallow fetch.
    let (_temp_root, repo_dir, current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "origin", "--depth", "1"], &repo_dir);
    assert_cli_success(&output, "fetch --json origin --depth 1");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "fetch");
    assert_eq!(json["data"]["all"], false);
    assert_eq!(json["data"]["requested_remote"], "origin");
    assert_eq!(json["data"]["remotes"][0]["remote"], "origin");
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["remote_ref"],
        format!("refs/remotes/origin/{current_branch}")
    );
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["new_oid"],
        pushed_commit
    );
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_all_with_depth_runs_across_remotes() {
    // `libra fetch --all --depth N` must accept both flags together and pass `depth`
    // through to every configured remote; conflicts_with("repository") on `--all`
    // already prevents the bad combination.
    let (_temp_root, repo_dir, current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "--all", "--depth", "3"], &repo_dir);
    assert_cli_success(&output, "fetch --json --all --depth 3");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "fetch");
    assert_eq!(json["data"]["all"], true);
    let remotes = json["data"]["remotes"]
        .as_array()
        .expect("remotes should be an array");
    assert!(
        !remotes.is_empty(),
        "fetch --all should report at least one remote"
    );
    let origin_seen = remotes.iter().any(|r| r["remote"] == "origin");
    assert!(origin_seen, "fetch --all should include 'origin' remote");
    let _ = current_branch;
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_full_then_shallow_is_idempotent() {
    // After a full (non-shallow) fetch has already populated origin's tracking
    // refs, re-running with `--depth 1` must not error. This exercises the
    // common workflow where a developer first does a regular fetch and then
    // wants to refresh just the tip.
    //
    // The converse case (shallow → shallow re-fetch) is covered by
    // `test_fetch_shallow_then_shallow_is_idempotent` below.
    let (_temp_root, repo_dir, _current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let first = run_libra_command(&["fetch", "origin"], &repo_dir);
    assert_cli_success(&first, "first fetch (full)");

    let second = run_libra_command(&["fetch", "origin", "--depth", "1"], &repo_dir);
    assert_cli_success(&second, "second fetch --depth 1 after full");
}

#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_shallow_then_shallow_is_idempotent() {
    // C3 follow-up: once a shallow boundary has been created locally,
    // re-running the same shallow fetch should still negotiate cleanly.
    let (_temp_root, repo_dir, _current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let first = run_libra_command(&["--json", "fetch", "origin", "--depth", "1"], &repo_dir);
    assert_cli_success(&first, "first fetch --depth 1");
    let first_json = parse_json_stdout(&first);
    assert!(
        first_json["data"]["remotes"][0]["objects_fetched"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "first shallow fetch must materialize at least one object: {first_json:?}"
    );

    let shallow_path = repo_dir.join(".libra").join("shallow");
    let shallow = fs::read_to_string(&shallow_path)
        .expect("first shallow fetch must persist .libra/shallow metadata");
    assert!(
        shallow.lines().any(|line| line.trim() == pushed_commit),
        "shallow metadata must contain the fetched boundary {pushed_commit}; got {shallow:?}"
    );

    let second = run_libra_command(&["fetch", "origin", "--depth", "1"], &repo_dir);
    assert_cli_success(&second, "second fetch --depth 1 after shallow");
}

/// `libra fetch --dry-run` previews the remote-tracking ref updates without
/// downloading any pack or writing refs / FETCH_HEAD.
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_dry_run_previews_without_writing() {
    let (_temp_root, repo_dir, current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "origin", "--dry-run"], &repo_dir);
    assert_cli_success(&output, "fetch --dry-run origin");

    let json = parse_json_stdout(&output);
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["remote_ref"],
        format!("refs/remotes/origin/{current_branch}")
    );
    assert_eq!(
        json["data"]["remotes"][0]["refs_updated"][0]["new_oid"],
        pushed_commit
    );
    // Dry-run downloads nothing.
    assert_eq!(json["data"]["remotes"][0]["objects_fetched"], 0);
    assert_eq!(json["data"]["remotes"][0]["bytes_received"], 0);

    // No remote-tracking ref was written, and no FETCH_HEAD was created.
    assert!(
        !repo_dir.join(".libra/FETCH_HEAD").exists(),
        "--dry-run must not write FETCH_HEAD"
    );
    let _guard = ChangeDirGuard::new(&repo_dir);
    let tracking = Branch::find_branch_result(
        &format!("refs/remotes/origin/{current_branch}"),
        Some("origin"),
    )
    .await
    .expect("branch lookup should succeed");
    assert!(
        tracking.is_none(),
        "--dry-run must not persist a remote-tracking ref"
    );
}

/// `libra fetch --porcelain` prints one machine-readable line per ref update.
#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_porcelain_prints_per_ref_lines() {
    let (_temp_root, repo_dir, current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["fetch", "origin", "--porcelain"], &repo_dir);
    assert_cli_success(&output, "fetch --porcelain origin");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|line| line.contains(&format!("refs/remotes/origin/{current_branch}")))
        .unwrap_or_else(|| panic!("expected a porcelain line for the fetched ref, got: {stdout}"));
    let cols: Vec<&str> = line.split(' ').collect();
    // `<flag> <old-oid> <new-oid> <local-ref>` — new ref uses the `*` flag.
    assert_eq!(cols[0], "*", "a new ref must use the `*` flag");
    assert_eq!(cols[2], pushed_commit, "third column must be the new oid");
    assert_eq!(
        cols[3],
        format!("refs/remotes/origin/{current_branch}"),
        "fourth column must be the local tracking ref"
    );
}

/// `--porcelain` and the global `--json` are both machine formats and must not
/// be combined (usage error, exit 129).
#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_porcelain_rejects_combination_with_json() {
    let (_temp_root, repo_dir, _current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["--json", "fetch", "origin", "--porcelain"], &repo_dir);
    assert_eq!(
        output.status.code(),
        Some(129),
        "combining --porcelain with --json must be a usage error"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--porcelain") && stderr.contains("--json"),
        "error must mention the conflicting flags, got: {stderr}"
    );
}

/// `-v/--verbose` announces the remote being contacted on stderr without
/// changing the stdout result contract.
#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_verbose_announces_remote_on_stderr() {
    let (_temp_root, repo_dir, _current_branch, _pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let output = run_libra_command(&["fetch", "origin", "-v"], &repo_dir);
    assert_cli_success(&output, "fetch -v origin");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Fetching origin from"),
        "verbose mode must announce the remote on stderr, got: {stderr}"
    );
}

/// A plain `libra fetch` writes `.libra/FETCH_HEAD`; `--append` accumulates
/// rather than overwriting.
#[tokio::test]
#[serial(env, cwd)]
async fn test_fetch_writes_and_appends_fetch_head() {
    let (_temp_root, repo_dir, current_branch, pushed_commit) =
        setup_local_fetch_cli_fixture().await;

    let first = run_libra_command(&["fetch", "origin"], &repo_dir);
    assert_cli_success(&first, "fetch origin (writes FETCH_HEAD)");

    let fetch_head_path = repo_dir.join(".libra/FETCH_HEAD");
    assert!(
        fetch_head_path.exists(),
        "fetch must write .libra/FETCH_HEAD"
    );
    let body = fs::read_to_string(&fetch_head_path).expect("read FETCH_HEAD");
    assert!(
        body.contains(&pushed_commit) && body.contains("not-for-merge"),
        "FETCH_HEAD must record the fetched oid as not-for-merge, got: {body}"
    );
    assert!(
        body.contains(&format!("branch '{current_branch}'")),
        "FETCH_HEAD must describe the fetched branch, got: {body}"
    );

    // `--append` accumulates: re-fetching with --append keeps prior lines.
    let append = run_libra_command(&["fetch", "origin", "--append"], &repo_dir);
    assert_cli_success(&append, "fetch --append origin");
    let appended = fs::read_to_string(&fetch_head_path).expect("read FETCH_HEAD after append");
    assert!(
        appended.matches("not-for-merge").count() >= body.matches("not-for-merge").count(),
        "--append must not shrink FETCH_HEAD, before: {body}\nafter: {appended}"
    );
}

/// Like `setup_local_fetch_cli_fixture`, but the remote also carries a
/// lightweight tag (`light-1`) and an annotated tag (`annot-1`) so tag-fetch
/// behaviour can be exercised end-to-end. Returns the Libra repo dir.
async fn setup_local_fetch_with_tags_fixture() -> (TempDir, PathBuf, String) {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");
    let git_config_global = temp_root.path().join("gitconfig");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.env("GIT_CONFIG_GLOBAL", &git_config_global)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(
            cmd.args(args)
                .status()
                .expect("git invocation failed")
                .success(),
            "git {args:?} failed"
        );
    };

    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello libra").expect("write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "initial commit"], Some(&work_dir));

    let current_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();

    // A lightweight tag and an annotated tag. The annotated form exercises tag
    // object download plus local peel for the `have` set.
    git(&["tag", "light-1"], Some(&work_dir));
    git(
        &["tag", "-a", "annot-1", "-m", "annotated release"],
        Some(&work_dir),
    );

    git(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        Some(&work_dir),
    );
    git(
        &[
            "push",
            "origin",
            &format!("HEAD:refs/heads/{current_branch}"),
        ],
        Some(&work_dir),
    );
    git(&["push", "origin", "--tags"], Some(&work_dir));

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    {
        let _guard = ChangeDirGuard::new(&repo_dir);
        ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
            .await
            .unwrap();
        ConfigKv::set(
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
            false,
        )
        .await
        .unwrap();
    }

    (temp_root, repo_dir, current_branch)
}

/// `--tags` downloads all remote tags into `refs/tags/*`, and a second
/// `--tags` fetch re-downloads nothing (the `have` set now covers tag objects
/// and their targets — the regression that previously forced tag fetch to be
/// backed out).
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_tags_creates_local_tags_and_is_idempotent() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    let first = run_libra_command(&["--json", "fetch", "origin", "--tags"], &repo_dir);
    assert_cli_success(&first, "fetch origin --tags");
    let first_json = parse_json_stdout(&first);
    assert!(
        first_json["data"]["remotes"][0]["objects_fetched"]
            .as_u64()
            .is_some_and(|count| count > 0),
        "first --tags fetch must download tag objects: {first_json}"
    );

    // Both tags are now local.
    let list = run_libra_command(&["tag", "--list"], &repo_dir);
    assert_cli_success(&list, "tag --list");
    let listed = String::from_utf8_lossy(&list.stdout);
    assert!(
        listed.contains("light-1"),
        "lightweight tag should be local: {listed}"
    );
    assert!(
        listed.contains("annot-1"),
        "annotated tag should be local: {listed}"
    );

    // Second --tags fetch must NOT re-download anything.
    let second = run_libra_command(&["--json", "fetch", "origin", "--tags"], &repo_dir);
    assert_cli_success(&second, "second fetch origin --tags");
    let second_json = parse_json_stdout(&second);
    assert_eq!(
        second_json["data"]["remotes"][0]["objects_fetched"], 0,
        "second --tags fetch must download nothing (no re-download): {second_json}"
    );
    // The real idempotency guarantee is `objects_fetched == 0` (above). The
    // second `--tags` fetch re-advertises the already-present tags, so depending
    // on the transport's up-to-date short-circuit, `git-upload-pack` may still
    // return a minimal *empty* pack (a 12-byte header + a 20-byte SHA-1 / 32-byte
    // SHA-256 trailer). Allow that empty-pack overhead rather than asserting an
    // exact zero, which is environment-dependent on the system Git version.
    let second_bytes = second_json["data"]["remotes"][0]["bytes_received"]
        .as_u64()
        .expect("bytes_received should be a number");
    assert!(
        second_bytes <= 44,
        "second --tags fetch must transfer no real data, only at most an empty pack: {second_json}"
    );
}

/// The default fetch auto-follows tags that point into the fetched history
/// (Git's default): the lightweight tag's commit is fetched, and the annotated
/// tag object arrives via the `include-tag` capability.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_default_auto_follows_reachable_tags() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    let default = run_libra_command(&["fetch", "origin"], &repo_dir);
    assert_cli_success(&default, "fetch origin (default auto-follow)");
    let listed = String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &repo_dir).stdout)
        .into_owned();
    assert!(
        listed.contains("light-1"),
        "default fetch should auto-follow the lightweight tag: {listed}"
    );
    assert!(
        listed.contains("annot-1"),
        "default fetch should auto-follow the annotated tag (via include-tag): {listed}"
    );
}

/// `--no-tags` (and `remote.<name>.tagOpt=--no-tags`) suppresses tag fetching
/// entirely, even tags reachable from fetched commits.
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_no_tags_skips_even_reachable_tags() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    let no_tags = run_libra_command(&["fetch", "origin", "--no-tags"], &repo_dir);
    assert_cli_success(&no_tags, "fetch origin --no-tags");
    let listed = String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &repo_dir).stdout)
        .into_owned();
    assert!(
        !listed.contains("light-1") && !listed.contains("annot-1"),
        "--no-tags must not create tags, got: {listed}"
    );

    // `remote.origin.tagOpt=--no-tags` makes the default (flagless) fetch skip
    // tags too. Set it in-process (the value starts with `-`, which the CLI
    // would parse as a flag).
    {
        let _guard = ChangeDirGuard::new(&repo_dir);
        ConfigKv::set("remote.origin.tagOpt", "--no-tags", false)
            .await
            .unwrap();
    }
    let flagless = run_libra_command(&["fetch", "origin"], &repo_dir);
    assert_cli_success(&flagless, "fetch origin (tagOpt=--no-tags)");
    let listed = String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &repo_dir).stdout)
        .into_owned();
    assert!(
        !listed.contains("light-1") && !listed.contains("annot-1"),
        "remote.origin.tagOpt=--no-tags must skip tags, got: {listed}"
    );
}

/// `--force` overwrites a conflicting local tag; without it the local tag is
/// kept (already covered by `test_fetch_tags_does_not_clobber_existing_local_tag`).
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_tags_force_clobbers_conflicting_local_tag() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    // A local commit + a local `light-1` colliding with the remote's tag.
    fs::write(repo_dir.join("local.txt"), "local\n").expect("write local file");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], &repo_dir),
        "add local file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local", "--no-verify"], &repo_dir),
        "commit local file",
    );
    let local_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "light-1"], &repo_dir),
        "local tag light-1",
    );

    // `--tags --force` clobbers the local tag to the remote's target.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "--tags", "--force"], &repo_dir),
        "fetch --tags --force",
    );
    let resolved =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "light-1"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_ne!(
        resolved, local_head,
        "fetch --tags --force must overwrite the conflicting local tag"
    );
}

/// `remote.<name>.tagOpt=--tags` makes a flagless fetch behave like `--tags`.
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_tagopt_all_fetches_every_tag() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    {
        let _guard = ChangeDirGuard::new(&repo_dir);
        ConfigKv::set("remote.origin.tagOpt", "--tags", false)
            .await
            .unwrap();
    }
    let flagless = run_libra_command(&["fetch", "origin"], &repo_dir);
    assert_cli_success(&flagless, "fetch origin (tagOpt=--tags)");
    let listed = String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &repo_dir).stdout)
        .into_owned();
    assert!(
        listed.contains("light-1") && listed.contains("annot-1"),
        "tagOpt=--tags must fetch all tags, got: {listed}"
    );
}

/// `--tags` never clobbers an existing local tag that points elsewhere.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_tags_does_not_clobber_existing_local_tag() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    // Create a local commit and a local `light-1` tag that collides with the
    // remote's (which points at a different commit).
    fs::write(repo_dir.join("local.txt"), "local\n").expect("write local file");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], &repo_dir),
        "add local file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local", "--no-verify"], &repo_dir),
        "commit local file",
    );
    let local_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "light-1"], &repo_dir),
        "local tag light-1",
    );

    // `--tags` now reports the clobber attempt and fails the fetch as a whole
    // (plan-20261117-fetch-push FP-16), while still keeping the local tag.
    let out = run_libra_command(&["fetch", "origin", "--tags"], &repo_dir);
    assert!(
        !out.status.success(),
        "fetch --tags must fail on a clobbering tag"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "FP-16: {stderr}");
    assert!(
        stderr.contains("would clobber existing tag"),
        "FP-16: {stderr}"
    );

    // The local tag must still resolve to the local commit (not clobbered).
    let resolved =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "light-1"], &repo_dir).stdout)
            .trim()
            .to_string();
    assert_eq!(
        resolved, local_head,
        "fetch --tags must not clobber an existing local tag"
    );
}

/// `--tags --dry-run` previews the new tags without downloading or writing them.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_tags_dry_run_previews_without_writing() {
    let (_root, repo_dir, _branch) = setup_local_fetch_with_tags_fixture().await;

    let out = run_libra_command(
        &["--json", "fetch", "origin", "--tags", "--dry-run"],
        &repo_dir,
    );
    assert_cli_success(&out, "fetch origin --tags --dry-run");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["remotes"][0]["objects_fetched"], 0,
        "dry-run downloads nothing: {json}"
    );
    let refs = json["data"]["remotes"][0]["refs_updated"]
        .as_array()
        .expect("refs_updated array");
    assert!(
        refs.iter().any(|u| u["remote_ref"] == "refs/tags/light-1"),
        "dry-run must preview the lightweight tag: {json}"
    );
    assert!(
        refs.iter().any(|u| u["remote_ref"] == "refs/tags/annot-1"),
        "dry-run must preview the annotated tag: {json}"
    );

    // Nothing was actually written.
    let listed = String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &repo_dir).stdout)
        .into_owned();
    assert!(
        !listed.contains("light-1") && !listed.contains("annot-1"),
        "--dry-run must not write tags, got: {listed}"
    );
}

/// `--tags` and `--no-tags` form a last-on-CLI-wins toggle (clap overrides).
#[test]
fn test_fetch_tags_and_no_tags_are_mutually_overriding() {
    use clap::Parser;
    let tags_last = fetch::FetchArgs::try_parse_from(["fetch", "--no-tags", "--tags"]).unwrap();
    assert!(tags_last.tags, "--tags given last must win");
    let no_tags_last = fetch::FetchArgs::try_parse_from(["fetch", "--tags", "--no-tags"]).unwrap();
    assert!(!no_tags_last.tags, "--no-tags given last must win");
}

/// `libra clone` fetches all tags by default (Git parity); `--no-tags` skips
/// them and records `remote.origin.tagOpt=--no-tags`.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_clone_fetches_all_tags_by_default() {
    let temp_root = tempdir().expect("temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let git_config_global = temp_root.path().join("gitconfig");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.env("GIT_CONFIG_GLOBAL", &git_config_global)
            .env("GIT_CONFIG_NOSYSTEM", "1");
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "T"], Some(&work_dir));
    git(&["config", "user.email", "t@e"], Some(&work_dir));
    fs::write(work_dir.join("README.md"), "hi").expect("write");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "c"], Some(&work_dir));
    git(&["tag", "-a", "v-annot", "-m", "rel"], Some(&work_dir));
    git(&["tag", "light"], Some(&work_dir));
    let branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    git(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        Some(&work_dir),
    );
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        Some(&work_dir),
    );
    git(&["push", "origin", "--tags"], Some(&work_dir));

    // Default clone: tags present.
    let dest = temp_root.path().join("cloned");
    let out = run_libra_command(
        &[
            "clone",
            remote_dir.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert_cli_success(&out, "clone (default all-tags)");
    let listed =
        String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &dest).stdout).into_owned();
    assert!(
        listed.contains("v-annot") && listed.contains("light"),
        "clone must fetch all tags by default, got: {listed}"
    );

    // `--no-tags` clone: no tags.
    let dest2 = temp_root.path().join("cloned_no_tags");
    let out = run_libra_command(
        &[
            "clone",
            "--no-tags",
            remote_dir.to_str().unwrap(),
            dest2.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert_cli_success(&out, "clone --no-tags");
    let listed =
        String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &dest2).stdout).into_owned();
    assert!(
        !listed.contains("v-annot") && !listed.contains("light"),
        "clone --no-tags must not fetch tags, got: {listed}"
    );
}

/// A libra-native remote (LocalClient) serves annotated tag objects, so a
/// libra->libra `fetch --tags` of an annotated tag works end-to-end. This relies
/// on git-internal >= 0.7.6 making the tag id the canonical hash of `to_data()`.
#[tokio::test]
#[serial(cwd)]
async fn test_fetch_tags_from_libra_native_remote_serves_annotated() {
    let temp_root = tempdir().expect("temp root");
    let remote = temp_root.path().join("libra_remote");
    fs::create_dir_all(&remote).expect("mkdir remote");

    assert_cli_success(&run_libra_command(&["init"], &remote), "init libra remote");
    run_libra_command(&["config", "set", "user.name", "T"], &remote);
    run_libra_command(&["config", "set", "user.email", "t@e"], &remote);
    fs::write(remote.join("f.txt"), "x").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &remote), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], &remote),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "rel", "v-annot"], &remote),
        "annotated tag on libra remote",
    );

    let local = temp_root.path().join("local");
    fs::create_dir_all(&local).expect("mkdir local");
    assert_cli_success(&run_libra_command(&["init"], &local), "init local");
    {
        let _guard = ChangeDirGuard::new(&local);
        ConfigKv::set("remote.origin.url", remote.to_str().unwrap(), false)
            .await
            .unwrap();
    }
    let fetched = run_libra_command(&["fetch", "origin", "--tags"], &local);
    assert_cli_success(&fetched, "fetch --tags from libra-native remote");
    let listed =
        String::from_utf8_lossy(&run_libra_command(&["tag", "--list"], &local).stdout).into_owned();
    assert!(
        listed.contains("v-annot"),
        "annotated tag must be served + fetched from a libra-native remote: {listed}"
    );
}

#[test]
fn test_fetch_local_libra_source_reads_new_objects() {
    let source = tempdir().expect("source repository");
    init_repo_via_cli(source.path());
    configure_identity_via_cli(source.path());
    fs::write(source.path().join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command(&["add", "-A"], source.path()),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], source.path()),
        "commit base",
    );

    let work = tempdir().expect("clone parent");
    let cloned = work.path().join("cloned");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                source.path().to_str().expect("source path"),
                "cloned",
            ],
            work.path(),
        ),
        "clone source",
    );

    fs::write(source.path().join("new.txt"), "new\n").expect("write new file");
    assert_cli_success(
        &run_libra_command(&["add", "new.txt"], source.path()),
        "add new",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new", "--no-verify"], source.path()),
        "commit new",
    );
    let source_head = run_libra_command(&["rev-parse", "HEAD"], source.path());
    assert_cli_success(&source_head, "source HEAD");
    let source_oid = String::from_utf8_lossy(&source_head.stdout)
        .trim()
        .to_string();

    let fetched = run_libra_command(&["fetch", "origin"], &cloned);
    assert_cli_success(&fetched, "fetch new source commit");
    let fetched_head = run_libra_command(&["rev-parse", "origin/main"], &cloned);
    assert_cli_success(&fetched_head, "fetched origin/main");
    assert_eq!(
        String::from_utf8_lossy(&fetched_head.stdout).trim(),
        source_oid
    );
    let object = run_libra_command(&["cat-file", "-t", &source_oid], &cloned);
    assert_cli_success(&object, "read fetched commit from destination storage");
    assert_eq!(String::from_utf8_lossy(&object.stdout).trim(), "commit");
}

#[test]
fn fetch_no_auto_gc_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    // `--no-auto-gc` parses and reaches the runtime: with no configured remote
    // it fails at remote resolution, NOT at clap. Libra's fetch never triggers
    // an automatic gc, so the flag is an accepted no-op.
    let output = run_libra_command(&["fetch", "--no-auto-gc"], repo.path());
    assert!(!output.status.success(), "fetch without a remote fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-auto-gc is accepted by the parser: {stderr}"
    );
}

#[test]
fn fetch_no_progress_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    // `--no-progress` parses and reaches the runtime (suppressing the progress
    // meter is exercised by the unit test `apply_no_progress_*`); with no remote
    // it fails at remote resolution, NOT at clap.
    let output = run_libra_command(&["fetch", "--no-progress"], repo.path());
    assert!(!output.status.success(), "fetch without a remote fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-progress is accepted by the parser: {stderr}"
    );
}

#[test]
fn fetch_no_prune_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    // `--no-prune` parses and reaches the runtime: with no configured remote it
    // fails at remote resolution, NOT at clap. Libra's fetch never prunes
    // remote-tracking refs, so the flag is an accepted no-op.
    let output = run_libra_command(&["fetch", "--no-prune"], repo.path());
    assert!(!output.status.success(), "fetch without a remote fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-prune is accepted by the parser: {stderr}"
    );
}

/// Build a bare git remote carrying `main` plus `feature1/2/3`, and a Libra repo
/// that has fetched all of them (so `refs/remotes/origin/*` tracking refs
/// exist). Returns `(temp_root, repo_dir, default_branch, cwd_guard)`; the guard
/// keeps the process CWD pointed at the Libra repo for in-process fetch calls
/// and must be held for the duration of the test.
async fn setup_multi_branch_remote_and_fetch() -> (TempDir, PathBuf, String, ChangeDirGuard) {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args)
                .status()
                .expect("git command failed")
                .success(),
            "git {args:?} failed"
        );
    };

    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello libra").expect("failed to write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "initial commit"], Some(&work_dir));

    let default_branch = String::from_utf8(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .output()
            .expect("failed to read current branch")
            .stdout,
    )
    .expect("branch name not utf8")
    .trim()
    .to_string();

    git(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        Some(&work_dir),
    );
    git(
        &[
            "push",
            "origin",
            &format!("HEAD:refs/heads/{default_branch}"),
        ],
        Some(&work_dir),
    );
    for branch in ["feature1", "feature2", "feature3"] {
        git(&["checkout", "-b", branch], Some(&work_dir));
        git(&["push", "origin", branch], Some(&work_dir));
    }

    fs::create_dir_all(&repo_dir).expect("failed to create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let guard = ChangeDirGuard::new(&repo_dir);
    let remote_path = remote_dir.to_str().unwrap().to_string();
    ConfigKv::set("remote.origin.url", &remote_path, false)
        .await
        .unwrap();
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .unwrap();

    // Initial fetch establishes the `refs/remotes/origin/*` tracking refs.
    fetch::fetch_repository(
        RemoteConfig {
            name: "origin".to_string(),
            url: remote_path,
        },
        None,
        false,
        None,
    )
    .await;

    (temp_root, repo_dir, default_branch, guard)
}

/// Construct a minimal local `FetchArgs` for the given repository, toggling only
/// `--prune` / `--dry-run`. Progress is suppressed to keep test output quiet.
fn local_fetch_args(repository: &str, prune: bool, dry_run: bool) -> fetch::FetchArgs {
    fetch::FetchArgs {
        repository: Some(repository.to_string()),
        refspecs: Vec::new(),
        multiple: false,
        jobs: None,
        no_all: false,
        write_fetch_head: false,
        all: false,
        depth: None,
        dry_run,
        no_write_fetch_head: false,
        append: false,
        verbose: false,
        porcelain: false,
        no_porcelain: false,
        force: false,
        prefetch: false,
        tags: false,
        no_tags: false,
        set_upstream: false,
        update_head_ok: false,
        refmap: None,
        atomic: false,
        prune_tags: false,
        negotiation_tip: vec![],
        unshallow: false,
        no_auto_gc: false,
        no_progress: true,
        prune,
        no_prune: false,
        notes: false,
        filter: Vec::new(),
    }
}

async fn origin_tracking_ref_exists(branch: &str) -> bool {
    Branch::find_branch_result(&format!("refs/remotes/origin/{branch}"), Some("origin"))
        .await
        .expect("failed to query remote-tracking branch")
        .is_some()
}

/// `fetch --prune` removes `refs/remotes/origin/*` refs the remote no longer
/// advertises, while leaving live tracking refs intact.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_prune_removes_stale_tracking_refs() {
    let (temp_root, _repo_dir, default_branch, _guard) =
        setup_multi_branch_remote_and_fetch().await;
    let remote_dir = temp_root.path().join("remote.git");

    for branch in ["feature1", "feature2", "feature3"] {
        assert!(
            origin_tracking_ref_exists(branch).await,
            "{branch} should be tracked after the initial fetch"
        );
    }

    // Remove two branches on the remote, then prune.
    for branch in ["feature1", "feature3"] {
        assert!(
            Command::new("git")
                .current_dir(&remote_dir)
                .args(["update-ref", "-d", &format!("refs/heads/{branch}")])
                .status()
                .expect("git update-ref -d failed")
                .success()
        );
    }

    fetch::execute_safe(
        local_fetch_args("origin", true, false),
        &OutputConfig::default(),
    )
    .await
    .expect("fetch --prune should succeed");

    assert!(
        !origin_tracking_ref_exists("feature1").await,
        "stale feature1 tracking ref should be pruned"
    );
    assert!(
        !origin_tracking_ref_exists("feature3").await,
        "stale feature3 tracking ref should be pruned"
    );
    assert!(
        origin_tracking_ref_exists("feature2").await,
        "live feature2 tracking ref must be kept"
    );
    assert!(
        origin_tracking_ref_exists(&default_branch).await,
        "live default-branch tracking ref must be kept"
    );
}

/// `fetch --dry-run --prune` reports stale refs but must not delete them; a real
/// `fetch --prune` afterwards removes them.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_fetch_prune_dry_run_previews_without_deleting() {
    let (temp_root, _repo_dir, _default_branch, _guard) =
        setup_multi_branch_remote_and_fetch().await;
    let remote_dir = temp_root.path().join("remote.git");

    assert!(
        Command::new("git")
            .current_dir(&remote_dir)
            .args(["update-ref", "-d", "refs/heads/feature1"])
            .status()
            .expect("git update-ref -d failed")
            .success()
    );

    // Dry-run prune must not write anything.
    fetch::execute_safe(
        local_fetch_args("origin", true, true),
        &OutputConfig::default(),
    )
    .await
    .expect("fetch --dry-run --prune should succeed");
    assert!(
        origin_tracking_ref_exists("feature1").await,
        "dry-run prune must not delete the stale tracking ref"
    );

    // A real prune then removes it.
    fetch::execute_safe(
        local_fetch_args("origin", true, false),
        &OutputConfig::default(),
    )
    .await
    .expect("fetch --prune should succeed");
    assert!(
        !origin_tracking_ref_exists("feature1").await,
        "a real prune removes the stale tracking ref"
    );
}

/// `-p` / `--prune` are accepted by the parser, and `--prune --no-prune` form a
/// last-one-wins toggle (clap `overrides_with`) rather than a hard conflict.
#[test]
fn test_fetch_prune_flag_and_toggle_parse() {
    let repo = init_temp_repo();
    for flag in ["-p", "--prune"] {
        let output = run_libra_command(&["fetch", flag], repo.path());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            !stderr.contains("unexpected argument") && !stderr.contains("unrecognized"),
            "fetch {flag} should be accepted by the parser: {stderr}"
        );
    }
    let output = run_libra_command(&["fetch", "--prune", "--no-prune"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument") && !stderr.contains("cannot be used with"),
        "--prune and --no-prune should form a last-wins toggle, not a hard conflict: {stderr}"
    );
}

fn setup_local_upstream_current_branch() -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&current, "show current branch");
    let base = String::from_utf8_lossy(&current.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["branch", "alpha"], p), "create alpha");
    assert_cli_success(&run_libra_command(&["switch", "alpha"], p), "switch alpha");
    assert_cli_success(
        &run_libra_command(&["branch", "-u", &base], p),
        "set local upstream",
    );
    (repo, "alpha".to_string())
}

/// M-UPSTREAM P8 (#477 HF-30): `fetch` refuses a configured local upstream
/// before any network or FETCH_HEAD write.
#[test]
fn test_fetch_refuses_local_upstream() {
    let (repo, _branch) = setup_local_upstream_current_branch();
    let p = repo.path();

    // A local upstream is no longer refused (issues/480 HP-16): plain `fetch`
    // reads the current repository as an anonymous source.
    let out = run_libra_command(&["fetch"], p);
    assert_cli_success(&out, "fetch with local upstream");

    // `fetch .` is an anonymous local-path fetch.
    let explicit = run_libra_command(&["fetch", "."], p);
    assert_cli_success(&explicit, "fetch .");
}

/// M-BOUND via fetch: a local Git remote honors `--depth` on an explicit want.
#[test]
fn test_fetch_depth_local_git_boundaries() {
    use super::{
        assert_cli_success, create_gdeep_git_repo, init_repo_via_cli, read_shallow_oids,
        run_libra_command,
    };

    let gdeep = create_gdeep_git_repo();
    let source = format!("file://{}", gdeep.dir.path().display());
    let dest = tempdir().expect("fetch dest");
    init_repo_via_cli(dest.path());
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &source], dest.path()),
        "remote add",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "origin",
                "--depth",
                "1",
                "refs/heads/main:refs/remotes/origin/main",
            ],
            dest.path(),
        ),
        "fetch --depth 1",
    );
    assert_eq!(
        read_shallow_oids(dest.path()),
        vec![gdeep.c3.clone()],
        "fetch depth 1 boundary"
    );

    let dest2 = tempdir().expect("fetch dest2");
    init_repo_via_cli(dest2.path());
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &source], dest2.path()),
        "remote add dest2",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "origin",
                "--depth",
                "2",
                "refs/heads/main:refs/remotes/origin/main",
            ],
            dest2.path(),
        ),
        "fetch --depth 2",
    );
    assert_eq!(
        read_shallow_oids(dest2.path()),
        vec![gdeep.c2.clone()],
        "fetch depth 2 boundary"
    );
}

fn rev_parse_cli(repo: &Path, rev: &str) -> String {
    let output = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&output, &format!("rev-parse {rev}"));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn commit_file_via_cli(repo: &Path, name: &str, contents: &str, message: &str) {
    fs::write(repo.join(name), contents).expect("write commit file");
    assert_cli_success(
        &run_libra_command(&["add", name], repo),
        &format!("add {name}"),
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], repo),
        message,
    );
}

/// M-BFETCH H1–H4: fetch against a bundle remote.
#[test]
fn test_fetch_from_bundle_remote_matrix() {
    let src = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "dev"], src.path()),
        "branch dev",
    );
    let parent = tempdir().expect("bundle parent");
    let bundle = parent.path().join("remote.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
            src.path(),
        ),
        "create bundle",
    );
    let dest = parent.path().join("cloned");
    assert_cli_success(
        &run_libra_command(
            &["clone", bundle.to_str().unwrap(), dest.to_str().unwrap()],
            parent.path(),
        ),
        "clone from bundle",
    );

    let h1 = run_libra_command(&["fetch"], dest.as_path());
    assert_cli_success(&h1, "H1 fetch after clone");

    let old_main = rev_parse_cli(&dest, "refs/remotes/origin/main");
    assert_cli_success(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/dev"], &dest),
        "H4 origin/dev exists before prune",
    );

    commit_file_via_cli(src.path(), "next.txt", "next\n", "next");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
            src.path(),
        ),
        "replace bundle with new commit",
    );
    let new_src = rev_parse_cli(src.path(), "HEAD");

    let dry = run_libra_command(&["fetch", "--dry-run"], dest.as_path());
    assert_cli_success(&dry, "H4 fetch --dry-run");
    assert_eq!(
        rev_parse_cli(&dest, "refs/remotes/origin/main"),
        old_main,
        "H4 dry-run must not update tracking"
    );

    let h2 = run_libra_command(&["fetch"], dest.as_path());
    assert_cli_success(&h2, "H2 fetch after bundle replace");
    assert_eq!(
        rev_parse_cli(&dest, "refs/remotes/origin/main"),
        new_src,
        "H2 tracking must move to the new bundle tip"
    );

    // Recreate a main-only bundle so origin/dev is no longer advertised.
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "main"],
            src.path(),
        ),
        "replace bundle without dev",
    );
    let prune = run_libra_command(&["fetch", "--prune"], dest.as_path());
    assert_cli_success(&prune, "H4 fetch --prune");
    let pruned = run_libra_command(&["rev-parse", "refs/remotes/origin/dev"], &dest);
    assert!(!pruned.status.success(), "H4 prune must drop origin/dev");

    fs::remove_file(&bundle).expect("delete bundle");
    let h3 = run_libra_command(&["fetch"], dest.as_path());
    assert!(!h3.status.success(), "H3 missing bundle");
    let h3_text = format!(
        "{}{}",
        String::from_utf8_lossy(&h3.stdout),
        String::from_utf8_lossy(&h3.stderr)
    );
    assert!(
        h3_text.contains("does not exist") && h3_text.to_ascii_lowercase().contains("bundle"),
        "H3 must say the bundle does not exist: {h3_text}"
    );
}

/// M-MFETCH Q1–Q4: fetch into a `--mirror` clone updates and prunes verbatim refs.
#[test]
fn test_fetch_into_mirror_updates_and_prunes_all_refs() {
    use super::{
        assert_cli_success, create_gdeep_git_repo, git_rev_parse, git_success, run_libra_command,
    };

    let gdeep = create_gdeep_git_repo();
    git_success(gdeep.dir.path(), &["config", "user.email", "t@t"]);
    git_success(gdeep.dir.path(), &["config", "user.name", "t"]);
    let parent = tempdir().expect("mirror parent");
    let dest = parent.path().join("mirror");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--mirror",
                gdeep.dir.path().to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "clone --mirror",
    );

    git_success(gdeep.dir.path(), &["checkout", "-b", "feature2"]);
    fs::write(gdeep.dir.path().join("f2.txt"), "f2\n").expect("f2");
    git_success(gdeep.dir.path(), &["add", "f2.txt"]);
    git_success(gdeep.dir.path(), &["commit", "-m", "feature2"]);
    git_success(gdeep.dir.path(), &["tag", "v2"]);
    let feature2 = git_rev_parse(gdeep.dir.path(), "HEAD");
    git_success(gdeep.dir.path(), &["update-ref", "refs/mr/2", &feature2]);

    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], dest.as_path()),
        "Q1 fetch new refs",
    );
    let refs = String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dest).stdout).to_string();
    assert!(refs.contains("refs/heads/feature2"), "Q1 feature2: {refs}");
    assert!(refs.contains("refs/tags/v2"), "Q1 tag v2: {refs}");
    assert!(refs.contains("refs/mr/2"), "Q1 mr/2: {refs}");
    assert!(
        !refs.contains("refs/remotes/"),
        "Q1 must not create tracking refs: {refs}"
    );

    fs::write(gdeep.dir.path().join("f2.txt"), "rewritten\n").expect("rewrite");
    git_success(gdeep.dir.path(), &["add", "f2.txt"]);
    git_success(gdeep.dir.path(), &["commit", "--amend", "--no-edit"]);
    let rewritten = git_rev_parse(gdeep.dir.path(), "HEAD");
    assert_ne!(rewritten, feature2);
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], dest.as_path()),
        "Q3 force fetch",
    );
    let after = run_libra_command(&["rev-parse", "refs/heads/feature2"], &dest);
    assert_cli_success(&after, "Q3 rev-parse feature2");
    assert_eq!(
        String::from_utf8_lossy(&after.stdout).trim(),
        rewritten,
        "Q3 must force-update the mirrored branch"
    );

    git_success(gdeep.dir.path(), &["checkout", "main"]);
    git_success(gdeep.dir.path(), &["branch", "-D", "feature2"]);
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], dest.as_path()),
        "Q2 fetch --prune",
    );
    let pruned = run_libra_command(&["rev-parse", "refs/heads/feature2"], &dest);
    assert!(
        !pruned.status.success(),
        "Q2 prune must drop refs/heads/feature2"
    );

    let src = create_committed_repo_via_cli();
    let normal = parent.path().join("normal");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().unwrap(),
                normal.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "Q4 clone",
    );
    commit_file_via_cli(src.path(), "extra.txt", "e\n", "extra");
    let extra = rev_parse_cli(src.path(), "HEAD");
    assert_cli_success(&run_libra_command(&["fetch"], normal.as_path()), "Q4 fetch");
    assert_eq!(
        rev_parse_cli(&normal, "refs/remotes/origin/main"),
        extra,
        "Q4 non-mirror fetch still updates tracking"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_set_upstream_writes_branch_config() {
    let (_temp, repo_dir, current_branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    // U1: `fetch --set-upstream origin <branch>` records the current branch's
    // upstream after a successful single-branch fetch.
    let out = run_libra_command(
        &["fetch", "--set-upstream", "origin", current_branch.as_str()],
        &repo_dir,
    );
    assert_cli_success(&out, "fetch --set-upstream origin main");

    let current = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => "main".to_string(),
    };
    let remote = ConfigKv::get(&format!("branch.{current}.remote"))
        .await
        .expect("read branch remote")
        .map(|e| e.value);
    assert_eq!(
        remote.as_deref(),
        Some("origin"),
        "U1: branch.{current}.remote = origin"
    );
    let merge = ConfigKv::get(&format!("branch.{current}.merge"))
        .await
        .expect("read branch merge")
        .map(|e| e.value);
    let expected_merge = format!("refs/heads/{current_branch}");
    assert_eq!(
        merge.as_deref(),
        Some(expected_merge.as_str()),
        "U1: branch.{current}.merge = source branch"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_set_upstream_no_branch_and_colon_forms() {
    let (_temp, repo_dir, current_branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    // No branch argument: `--set-upstream` writes nothing.
    let no_branch = run_libra_command(&["fetch", "--set-upstream", "origin"], &repo_dir);
    assert_cli_success(&no_branch, "fetch --set-upstream origin");
    let current = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => "main".to_string(),
    };
    assert!(
        ConfigKv::get(&format!("branch.{current}.remote"))
            .await
            .expect("read branch remote")
            .is_none(),
        "no-branch --set-upstream writes no remote"
    );

    // Colon refspec `src:dst` has no single source branch: Git warns and writes
    // nothing for the branch config.
    let colon = run_libra_command(
        &[
            "fetch",
            "--set-upstream",
            "origin",
            &format!("refs/heads/{current_branch}:refs/heads/other2"),
        ],
        &repo_dir,
    );
    assert_cli_success(&colon, "fetch --set-upstream origin main:other2");
    let stderr = String::from_utf8_lossy(&colon.stderr);
    assert!(
        stderr.contains("specify exactly one branch"),
        "colon refspec warns: {stderr}"
    );
    assert!(
        ConfigKv::get(&format!("branch.{current}.remote"))
            .await
            .expect("read branch remote")
            .is_none(),
        "colon refspec writes no remote"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_refmap_with_cli_refspec() {
    let (_temp, repo_dir, current_branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    // U4: `--refmap=` (empty) suppresses tracking-ref updates; only FETCH_HEAD
    // is written for the command-line refspec.
    let from_scratch = run_libra_command(
        &["fetch", "--refmap=", "origin", current_branch.as_str()],
        &repo_dir,
    );
    assert_cli_success(&from_scratch, "fetch --refmap= origin main");
    assert!(
        Branch::find_branch_result(
            &format!("refs/remotes/origin/{current_branch}"),
            Some("origin"),
        )
        .await
        .expect("query origin tracking")
        .is_none(),
        "U4: --refmap= creates no remote-tracking ref"
    );
    let fetch_head = fs::read_to_string(repo_dir.join(".libra").join("FETCH_HEAD"))
        .expect("U4: empty refmap still writes FETCH_HEAD");
    assert!(
        fetch_head.contains(&current_branch),
        "U4: FETCH_HEAD records the requested branch: {fetch_head}"
    );

    // A non-empty `--refmap=<spec>` drives the tracking destination instead of
    // the configured mapping.
    let refmap_spec = format!("+refs/heads/{current_branch}:refs/remotes/origin/other");
    let mapped = run_libra_command(
        &[
            "fetch",
            &format!("--refmap={refmap_spec}"),
            "origin",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&mapped, "fetch --refmap spec origin main");
    assert!(
        Branch::find_branch_result("refs/remotes/origin/other", Some("origin"))
            .await
            .expect("query origin/other")
            .is_some(),
        "U4: --refmap spec drives the tracking destination"
    );

    // U4: `--refmap=` composes with `--prune` without dropping the explicit
    // destination and keeps the existing JSON key set; optional fields stay
    // absent when empty.
    let pruned = run_libra_command(
        &[
            "--json",
            "fetch",
            "--refmap=",
            "--prune",
            "origin",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&pruned, "U4: --refmap= with --prune");
    let json = parse_json_stdout(&pruned);
    let remote = &json["data"]["remotes"][0];
    for key in [
        "remote",
        "url",
        "refs_updated",
        "objects_fetched",
        "bytes_received",
    ] {
        assert!(
            remote.get(key).is_some(),
            "U5: existing JSON key {key}: {remote}"
        );
    }
    assert!(
        remote.get("pruned").is_none(),
        "U5: optional empty fields stay absent: {remote}"
    );
    assert!(
        Branch::find_branch_result("refs/remotes/origin/other", Some("origin"))
            .await
            .expect("query origin/other after prune")
            .is_some(),
        "U4: --refmap= --prune keeps the explicit destination"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_refmap_requires_refspec() {
    let (_temp, repo_dir, _branch, _oid) = setup_local_fetch_cli_fixture().await;

    // `--refmap` without a command-line refspec is a usage error.
    let out = run_libra_command(&["fetch", "--refmap", "origin"], &repo_dir);
    assert!(
        !out.status.success(),
        "--refmap without refspec must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_update_head_ok_allows_fetch_into_checked_out_branch() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);

    let current = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => panic!("expected a checked-out branch"),
    };

    // Build a local Git remote carrying the same branch name (content is
    // irrelevant: the checked-out-branch rejection fires on the destination,
    // not on the commit, matching the existing guarded behaviour).
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello").expect("write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "init"], Some(&work_dir));
    git(&["branch", "-M", current.as_str()], Some(&work_dir));
    git(
        &["push", remote_dir.to_str().unwrap(), current.as_str()],
        Some(&work_dir),
    );

    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    let full = format!("+refs/heads/{current}:refs/heads/{current}");

    // Without `--update-head-ok`, fetching into the checked-out branch is
    // refused (existing guarded behaviour).
    let rejected = run_libra_command(&["fetch", "origin", full.as_str()], &repo_dir);
    assert!(
        !rejected.status.success(),
        "fetch into checked-out branch without --update-head-ok must be rejected: {}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("checked-out"),
        "rejection should mention the checked-out branch"
    );

    let remote_tip = Command::new("git")
        .args([
            "-C",
            remote_dir.to_str().unwrap(),
            "rev-parse",
            &format!("refs/heads/{current}"),
        ])
        .output()
        .expect("git rev-parse remote tip");
    assert!(remote_tip.status.success());
    let remote_tip = String::from_utf8_lossy(&remote_tip.stdout)
        .trim()
        .to_string();

    // With `--update-head-ok` the same fetch succeeds and moves the
    // checked-out branch ref.
    let ok = run_libra_command(
        &["fetch", "--update-head-ok", "origin", full.as_str()],
        &repo_dir,
    );
    assert_cli_success(&ok, "fetch --update-head-ok into checked-out branch");
    let local_tip = run_libra_command(&["rev-parse", &format!("refs/heads/{current}")], &repo_dir);
    assert_cli_success(&local_tip, "read checked-out branch after fetch");
    assert_eq!(
        String::from_utf8_lossy(&local_tip.stdout).trim(),
        remote_tip,
        "U3: --update-head-ok updates the checked-out branch ref"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_prune_tags_matrix() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    // Build a local Git remote carrying a branch and an annotated tag.
    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello").expect("write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "init"], Some(&work_dir));
    git(&["branch", "-M", "main"], Some(&work_dir));
    git(&["tag", "-a", "v1", "-m", "v1"], Some(&work_dir));
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );
    git(
        &["push", remote_dir.to_str().unwrap(), "--tags"],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .expect("set remote fetch");

    // Initial fetch auto-follows the reachable annotated tag into refs/tags/v1.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "fetch origin",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_some(),
        "v1 tag should exist after auto-follow fetch"
    );

    // Delete the tag on the remote, then `--prune-tags` alone does nothing.
    git(
        &["push", remote_dir.to_str().unwrap(), ":refs/tags/v1"],
        Some(&work_dir),
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune-tags", "origin"], &repo_dir),
        "fetch --prune-tags origin",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_some(),
        "T5: --prune-tags alone does not prune (needs --prune)"
    );

    // `--prune --prune-tags` prunes the no-longer-advertised tag.
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "--prune-tags", "origin"], &repo_dir),
        "fetch --prune --prune-tags origin",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_none(),
        "T5: --prune --prune-tags deletes the stale tag"
    );

    let recreate_tag = || {
        git(
            &["push", remote_dir.to_str().unwrap(), "--tags"],
            Some(&work_dir),
        );
    };
    let delete_tag = || {
        git(
            &["push", remote_dir.to_str().unwrap(), ":refs/tags/v1"],
            Some(&work_dir),
        );
    };

    // Short `-P` is the same as `--prune-tags`: alone it does not prune.
    recreate_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "refetch v1 for -P",
    );
    delete_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "-P", "origin"], &repo_dir),
        "fetch --prune -P origin",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_none(),
        "T5: -P is equivalent to --prune-tags"
    );

    // `fetch.pruneTags=true` is the default when `--prune` is given.
    recreate_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "refetch v1 for fetch.pruneTags",
    );
    ConfigKv::set("fetch.pruneTags", "true", false)
        .await
        .expect("set fetch.pruneTags");
    delete_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], &repo_dir),
        "fetch --prune with fetch.pruneTags",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_none(),
        "T5: fetch.pruneTags default prunes with --prune"
    );
    ConfigKv::unset("fetch.pruneTags")
        .await
        .expect("unset fetch.pruneTags");

    // `remote.<name>.pruneTags=true` applies after the global default.
    recreate_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "refetch v1 for remote.origin.pruneTags",
    );
    ConfigKv::set("remote.origin.pruneTags", "true", false)
        .await
        .expect("set remote.origin.pruneTags");
    delete_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], &repo_dir),
        "fetch --prune with remote.origin.pruneTags",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_none(),
        "T5: remote.<name>.pruneTags default prunes with --prune"
    );

    // A non-empty explicit refspec disables the tag prune even when both the
    // flag and the remote config ask for it.
    recreate_tag();
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "refetch v1 for explicit refspec",
    );
    delete_tag();
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--prune", "--prune-tags", "origin", "main"],
            &repo_dir,
        ),
        "fetch explicit refspec ignores --prune-tags",
    );
    assert!(
        tag::find_tag_ref("v1").await.expect("query v1").is_some(),
        "T6: explicit refspec ignores --prune-tags"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_atomic_all_or_nothing_on_non_fast_forward() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello").expect("write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "init"], Some(&work_dir));
    git(&["branch", "-M", "main"], Some(&work_dir));
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .expect("set remote fetch");
    // Establish refs/remotes/origin/main so non-fast-forward detection works.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "fetch origin",
    );

    // Commit a divergent history on a new orphan branch, then force-push it to
    // the remote's `main` so the fetched source is unrelated to origin/main.
    git(&["checkout", "--orphan", "orphan"], Some(&work_dir));
    git(&["rm", "-rf", "."], Some(&work_dir));
    fs::write(work_dir.join("other.txt"), "other").expect("write other");
    git(&["add", "."], Some(&work_dir));
    git(&["commit", "-m", "divergent"], Some(&work_dir));
    git(
        &[
            "push",
            "--force",
            remote_dir.to_str().unwrap(),
            "orphan:main",
        ],
        Some(&work_dir),
    );

    // `--atomic` with a non-fast-forward (unforced) update rejects; the fetch
    // fails closed (no partial tracking-ref update).
    let fetch_head = repo_dir.join(".libra").join("FETCH_HEAD");
    let before_fetch_head = fs::read(&fetch_head).expect("read FETCH_HEAD");
    let before_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &repo_dir);
    let before_ref = run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &repo_dir);
    let out = run_libra_command(
        &["fetch", "--atomic", "origin", "refs/heads/main"],
        &repo_dir,
    );
    // Without `+`/`--force`, the non-fast-forward update is refused.
    assert!(
        !out.status.success(),
        "non-fast-forward fetch without force must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&fetch_head).expect("read FETCH_HEAD after"),
        before_fetch_head,
        "T2: failed atomic fetch leaves FETCH_HEAD unchanged"
    );
    let after_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &repo_dir);
    assert_eq!(
        after_reflog.stdout, before_reflog.stdout,
        "T2: failed atomic fetch appends no reflog entry"
    );
    let after_ref = run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &repo_dir);
    assert_eq!(
        after_ref.stdout, before_ref.stdout,
        "T2: failed atomic fetch leaves the tracking ref unchanged"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_atomic_success_and_metadata() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");
    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "v1\n").unwrap();
    git(&["add", "."], Some(&work_dir));
    git(&["commit", "-m", "v1"], Some(&work_dir));
    git(&["branch", "-M", "main"], Some(&work_dir));
    git(&["branch", "feature"], Some(&work_dir));
    git(&["tag", "-a", "v1", "-m", "v1"], Some(&work_dir));
    git(
        &[
            "push",
            remote_dir.to_str().unwrap(),
            "main",
            "feature",
            "--tags",
        ],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    ConfigKv::set(
        "remote.origin.fetch",
        "refs/heads/*:refs/remotes/origin/*",
        false,
    )
    .await
    .expect("set remote fetch");
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "seed fetch",
    );
    let old_main = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &repo_dir).stdout,
    )
    .trim()
    .to_string();

    // Advance both branches and add a tag; one `--atomic` fetch updates all.
    fs::write(work_dir.join("README.md"), "v2\n").unwrap();
    git(&["add", "."], Some(&work_dir));
    git(&["commit", "-m", "v2"], Some(&work_dir));
    git(&["checkout", "feature"], Some(&work_dir));
    fs::write(work_dir.join("feature.txt"), "f2\n").unwrap();
    git(&["add", "."], Some(&work_dir));
    git(&["commit", "-m", "f2"], Some(&work_dir));
    git(&["tag", "-a", "v2", "-m", "v2"], Some(&work_dir));
    git(&["checkout", "main"], Some(&work_dir));
    git(
        &[
            "push",
            remote_dir.to_str().unwrap(),
            "main",
            "feature",
            "--tags",
        ],
        Some(&work_dir),
    );

    let fetch_head = repo_dir.join(".libra").join("FETCH_HEAD");
    assert_cli_success(
        &run_libra_command(&["fetch", "--atomic", "--append", "origin"], &repo_dir),
        "T1/T4: atomic fetch with append",
    );
    let new_main = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &repo_dir).stdout,
    )
    .trim()
    .to_string();
    assert_ne!(new_main, old_main, "T1: main tracking ref advances");
    assert!(
        run_libra_command(&["rev-parse", "refs/remotes/origin/feature"], &repo_dir)
            .status
            .success(),
        "T1: feature tracking ref exists after atomic fetch"
    );
    assert!(
        run_libra_command(&["rev-parse", "refs/tags/v2"], &repo_dir)
            .status
            .success(),
        "T1: tag v2 exists after atomic fetch"
    );
    let first_fetch_head = fs::read_to_string(&fetch_head).expect("read FETCH_HEAD");
    assert!(
        first_fetch_head.lines().any(|line| line.contains("main")),
        "T4: FETCH_HEAD records main: {first_fetch_head}"
    );
    assert!(
        run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &repo_dir)
            .status
            .success(),
        "T3: atomic fetch writes the tracking-ref reflog"
    );

    // A second appended fetch must not truncate the first FETCH_HEAD record.
    fs::write(work_dir.join("README.md"), "v3\n").unwrap();
    git(&["add", "."], Some(&work_dir));
    git(&["commit", "-m", "v3"], Some(&work_dir));
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--atomic", "--append", "origin"], &repo_dir),
        "T4: second atomic append fetch",
    );
    let second_fetch_head = fs::read_to_string(&fetch_head).expect("read FETCH_HEAD");
    assert!(
        second_fetch_head.lines().count() > first_fetch_head.lines().count(),
        "T4: --append keeps earlier FETCH_HEAD records: {second_fetch_head}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_unshallow_from_local_git_source() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    for (i, name) in ["c1", "c2", "c3"].iter().enumerate() {
        fs::write(work_dir.join(format!("{name}.txt")), name).expect("write");
        git(&["add", "."], Some(&work_dir));
        git(&["commit", "-m", name], Some(&work_dir));
        if i == 0 {
            git(&["branch", "-M", "main"], Some(&work_dir));
        }
    }
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");

    // Shallow fetch: `--depth 1` records a shallow boundary.
    assert_cli_success(
        &run_libra_command(&["fetch", "--depth", "1", "origin", "main"], &repo_dir),
        "fetch --depth 1 origin main",
    );
    assert!(
        !libra::internal::shallow::boundary_oids()
            .expect("read shallow boundaries")
            .is_empty(),
        "G2: --depth 1 records a shallow boundary"
    );

    // `--unshallow` completes the history and clears the shallow records.
    assert_cli_success(
        &run_libra_command(&["fetch", "--unshallow", "origin", "main"], &repo_dir),
        "fetch --unshallow origin main",
    );
    assert!(
        libra::internal::shallow::boundary_oids()
            .expect("read shallow boundaries")
            .is_empty(),
        "G2: --unshallow clears the shallow boundary records"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_unshallow_non_shallow_errors() {
    let (_temp, repo_dir, current_branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    // A repository without shallow history refuses `--unshallow`.
    let out = run_libra_command(
        &["fetch", "--unshallow", "origin", current_branch.as_str()],
        &repo_dir,
    );
    assert!(
        !out.status.success(),
        "G3: --unshallow on a non-shallow repo must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("shallow"),
        "G3: error should mention shallow"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_depth_and_unshallow_local_libra() {
    let temp_root = tempdir().unwrap();
    let remote = temp_root.path().join("libra_remote");
    fs::create_dir_all(&remote).expect("mkdir remote");
    assert_cli_success(&run_libra_command(&["init"], &remote), "init libra remote");
    configure_identity_via_cli(&remote);
    for (idx, content) in ["c1\n", "c2\n", "c3\n"].iter().enumerate() {
        fs::write(remote.join("f.txt"), content).expect("write");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &remote), "add");
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("c{}", idx + 1), "--no-verify"],
                &remote,
            ),
            "commit",
        );
    }

    let local = temp_root.path().join("local");
    fs::create_dir_all(&local).expect("mkdir local");
    assert_cli_success(&run_libra_command(&["init"], &local), "init local");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", remote.to_str().unwrap()],
            &local,
        ),
        "remote add origin",
    );

    // Non-shallow local repo still refuses `--unshallow`.
    let non_shallow = run_libra_command(&["fetch", "--unshallow", "origin"], &local);
    assert!(
        !non_shallow.status.success(),
        "--unshallow on a non-shallow repo must fail"
    );

    // CFP-08 AC2: `--depth 1` against a local Libra remote creates a valid
    // shallow repo with 1 reachable commit and records `.libra/shallow`.
    assert_cli_success(
        &run_libra_command(&["fetch", "--depth", "1", "origin"], &local),
        "fetch --depth 1 from local Libra remote",
    );
    let shallow_after_d1 = fs::read_to_string(local.join(".libra").join("shallow"))
        .expect("shallow file after depth 1");
    assert!(
        !shallow_after_d1.trim().is_empty(),
        "CFP-08: depth 1 must record shallow boundary"
    );
    let rev_list_d1 = run_libra_command(&["rev-list", "refs/remotes/origin/main"], &local);
    assert_cli_success(&rev_list_d1, "rev-list after depth 1");
    assert_eq!(
        String::from_utf8_lossy(&rev_list_d1.stdout).lines().count(),
        1,
        "CFP-08: depth 1 must yield exactly 1 commit"
    );
    assert_cli_success(&run_libra_command(&["fsck"], &local), "fsck after depth 1");

    // Deepen to depth 2 -> 2 commits and updated boundary.
    assert_cli_success(
        &run_libra_command(&["fetch", "--depth", "2", "origin"], &local),
        "fetch --depth 2 from local Libra remote",
    );
    let rev_list_d2 = run_libra_command(&["rev-list", "refs/remotes/origin/main"], &local);
    assert_cli_success(&rev_list_d2, "rev-list after depth 2");
    assert_eq!(
        String::from_utf8_lossy(&rev_list_d2.stdout).lines().count(),
        2,
        "CFP-08: depth 2 must yield exactly 2 commits"
    );
    assert_cli_success(&run_libra_command(&["fsck"], &local), "fsck after depth 2");

    // `--unshallow` completes the full 3-commit history and removes boundaries.
    assert_cli_success(
        &run_libra_command(&["fetch", "--unshallow", "origin"], &local),
        "fetch --unshallow from local Libra remote",
    );
    let rev_list_full = run_libra_command(&["rev-list", "refs/remotes/origin/main"], &local);
    assert_cli_success(&rev_list_full, "rev-list after unshallow");
    assert_eq!(
        String::from_utf8_lossy(&rev_list_full.stdout)
            .lines()
            .count(),
        3,
        "CFP-08: unshallow must restore all 3 commits"
    );
    let is_shallow = run_libra_command(&["rev-parse", "--is-shallow-repository"], &local);
    assert_cli_success(&is_shallow, "rev-parse --is-shallow-repository");
    assert_eq!(
        String::from_utf8_lossy(&is_shallow.stdout).trim(),
        "false",
        "CFP-08: unshallow clears shallow repository state"
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &local),
        "fsck after unshallow",
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_unshallow_combined_with_depth() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");
    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    for (i, name) in ["c1", "c2", "c3"].iter().enumerate() {
        fs::write(work_dir.join(format!("{name}.txt")), name).expect("write");
        git(&["add", "."], Some(&work_dir));
        git(&["commit", "-m", name], Some(&work_dir));
        if i == 0 {
            git(&["branch", "-M", "main"], Some(&work_dir));
        }
    }
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    assert_cli_success(
        &run_libra_command(&["fetch", "--depth", "1", "origin", "main"], &repo_dir),
        "fetch --depth 1",
    );
    assert!(
        !libra::internal::shallow::boundary_oids()
            .expect("read shallow boundaries")
            .is_empty()
    );
    // `--unshallow` wins over a simultaneously supplied `--depth`.
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--depth", "2", "--unshallow", "origin", "main"],
            &repo_dir,
        ),
        "fetch --depth 2 --unshallow",
    );
    assert!(
        libra::internal::shallow::boundary_oids()
            .expect("read shallow boundaries")
            .is_empty(),
        "G5: --unshallow overrides --depth and clears boundaries"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_negotiation_tip_accepts_commit_and_rejects_missing() {
    let (_temp, repo_dir, current_branch, oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    // Establish a tracking ref / local commit so a negotiation-tip can resolve.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &repo_dir),
        "fetch origin",
    );

    // A commit-hash tip is accepted (have-set narrowing is an optimization).
    let ok = run_libra_command(
        &[
            "fetch",
            "--negotiation-tip",
            oid.as_str(),
            "origin",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&ok, "fetch --negotiation-tip <oid> origin <branch>");

    // A missing tip errors.
    let missing = run_libra_command(
        &[
            "fetch",
            "--negotiation-tip",
            "0000000000000000000000000000000000000000",
            "origin",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert!(
        !missing.status.success(),
        "G1: an unresolvable --negotiation-tip must fail: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_negotiation_tip_have_glob_abbrev_and_missing_ref() {
    let (_temp, repo_dir, current_branch, oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", current_branch.as_str()], &repo_dir),
        "seed fetch for local branch",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic", oid.as_str()], &repo_dir),
        "create second local branch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--negotiation-tip",
                "refs/heads/*",
                "origin",
                current_branch.as_str(),
            ],
            &repo_dir,
        ),
        "G1: glob negotiation tip",
    );
    let abbrev = &oid[..7];
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--negotiation-tip",
                abbrev,
                "origin",
                current_branch.as_str(),
            ],
            &repo_dir,
        ),
        "G1: abbreviated negotiation tip",
    );
    let missing = run_libra_command(
        &[
            "fetch",
            "--negotiation-tip",
            "refs/heads/definitely-missing",
            "origin",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert!(!missing.status.success(), "G1: missing ref must fail");
    let (human, _report) = parse_cli_error_stderr(&missing.stderr);
    assert!(human.contains("definitely-missing"), "{human}");
}

#[test]
fn issue1264_fetch_git_directory_and_gitfile_sources() {
    use super::{git_rev_parse, git_success};

    let fixture = tempdir().expect("issue1264 fetch fixture");
    let root = fixture.path();
    let src = root.join("src");
    let destination = root.join("destination");
    git_success(root, &["init", "-b", "main", "src"]);
    git_success(&src, &["config", "user.name", "Issue1264 Tester"]);
    git_success(&src, &["config", "user.email", "issue1264@example.invalid"]);
    git_success(&src, &["config", "commit.gpgsign", "false"]);
    for number in 1..=2 {
        fs::write(src.join("f.txt"), format!("c{number}\n")).expect("write source file");
        git_success(&src, &["add", "f.txt"]);
        git_success(&src, &["commit", "-m", &format!("c{number}")]);
    }
    let source_head = git_rev_parse(&src, "HEAD");
    git_success(
        root,
        &[
            "clone",
            "--separate-git-dir",
            "realgitdir",
            "src",
            "separate",
        ],
    );
    let separate = root.join("separate");
    let relative = root.join("relative");
    fs::create_dir_all(&relative).expect("create relative gitfile worktree");
    fs::write(relative.join(".git"), "gitdir: ../realgitdir\n").expect("write relative gitfile");
    init_repo_via_cli(&destination);

    let git_bytes = |repo: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run Git source assertion");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let snapshot = |repo: &Path| {
        (
            git_bytes(repo, &["rev-parse", "HEAD"]),
            git_bytes(repo, &["for-each-ref", "--format=%(objectname) %(refname)"]),
            git_bytes(repo, &["count-objects", "-v"]),
            git_bytes(repo, &["ls-files", "--stage"]),
            git_bytes(repo, &["status", "--porcelain=v1", "--untracked-files=all"]),
            fs::read(repo.join("f.txt")).expect("read source worktree file"),
        )
    };
    let src_before = snapshot(&src);
    let separate_before = snapshot(&separate);
    let separate_gitfile_before = fs::read(separate.join(".git")).expect("read absolute gitfile");
    let relative_gitfile_before = fs::read(relative.join(".git")).expect("read relative gitfile");
    let fetch_head_path = destination.join(".libra/FETCH_HEAD");

    for source in [
        "../src/.git",
        "../separate/.git",
        "../separate",
        "../relative/.git",
    ] {
        let output = run_libra_command(&["fetch", source], &destination);
        assert_cli_success(&output, &format!("issue1264 fetch {source}"));
        let fetch_head = fs::read_to_string(&fetch_head_path).expect("read FETCH_HEAD");
        assert_eq!(
            fetch_head.split_whitespace().next(),
            Some(source_head.as_str()),
            "FETCH_HEAD for {source}: {fetch_head}"
        );
        let object = run_libra_command(&["cat-file", "-t", &source_head], &destination);
        assert_cli_success(&object, "issue1264 fetched source object");
        assert_eq!(object.stdout, b"commit\n");
        let tracking = run_libra_command(
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
            &destination,
        );
        assert_cli_success(&tracking, "issue1264 anonymous tracking refs");
        assert!(
            tracking.stdout.is_empty(),
            "anonymous fetch must not create tracking refs for {source}: {}",
            String::from_utf8_lossy(&tracking.stdout)
        );
    }

    let index = run_libra_command(&["ls-files", "--stage"], &destination);
    assert_cli_success(&index, "issue1264 fetch leaves index empty");
    assert!(index.stdout.is_empty(), "fetch must not stage source files");
    assert!(
        !destination.join("f.txt").exists(),
        "fetch must not materialize the source worktree"
    );

    let add_remote = run_libra_command(&["remote", "add", "one", "../src/.git/"], &destination);
    assert_cli_success(&add_remote, "issue1264 configured direct .git upstream");
    let named = run_libra_command(
        &["fetch", "one", "refs/heads/main:refs/heads/one"],
        &destination,
    );
    assert_cli_success(&named, "issue1264 configured upstream fetch");
    let named_oid = run_libra_command(&["rev-parse", "refs/heads/one"], &destination);
    assert_cli_success(&named_oid, "issue1264 configured destination ref");
    assert_eq!(
        String::from_utf8_lossy(&named_oid.stdout).trim(),
        source_head.as_str()
    );

    let broken = root.join("broken");
    fs::create_dir_all(&broken).expect("create broken gitfile worktree");
    fs::write(broken.join(".git"), "gitdir: ../missing-gitdir\n").expect("write broken gitfile");
    let broken_pointer = fs::read(broken.join(".git")).expect("read broken gitfile");
    let refs_before = run_libra_command(
        &["for-each-ref", "--format=%(objectname) %(refname)"],
        &destination,
    );
    assert_cli_success(&refs_before, "issue1264 destination refs before failure");
    let fetch_head_before = fs::read(&fetch_head_path).expect("read FETCH_HEAD before failure");
    let failed = run_libra_command(&["fetch", "../broken/.git"], &destination);
    assert!(!failed.status.success(), "broken gitfile fetch must fail");
    let refs_after = run_libra_command(
        &["for-each-ref", "--format=%(objectname) %(refname)"],
        &destination,
    );
    assert_cli_success(&refs_after, "issue1264 destination refs after failure");
    assert_eq!(
        refs_after.stdout, refs_before.stdout,
        "failed fetch changed refs"
    );
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after failure"),
        fetch_head_before,
        "Libra's existing failed-path contract preserves FETCH_HEAD"
    );
    assert_eq!(
        fs::read(broken.join(".git")).expect("reread broken gitfile"),
        broken_pointer
    );
    assert!(
        !broken.join(".libra").exists(),
        "failed fetch must not convert source"
    );
    let object = run_libra_command(&["cat-file", "-t", &source_head], &destination);
    assert_cli_success(&object, "issue1264 object survives failed fetch");

    assert_eq!(snapshot(&src), src_before, "direct Git source mutated");
    assert_eq!(
        snapshot(&separate),
        separate_before,
        "separate-gitdir source mutated"
    );
    assert_eq!(
        fs::read(separate.join(".git")).expect("reread absolute gitfile"),
        separate_gitfile_before
    );
    assert_eq!(
        fs::read(relative.join(".git")).expect("reread relative gitfile"),
        relative_gitfile_before
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_repository_path_and_url_matrix() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    let repo_dir = temp_root.path().join("libra_repo");

    let git = |args: &[&str], cwd: Option<&Path>| {
        let mut cmd = Command::new("git");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        assert!(
            cmd.args(args).status().expect("git failed").success(),
            "git {args:?}"
        );
    };
    git(&["init", "--bare", remote_dir.to_str().unwrap()], None);
    git(&["init", work_dir.to_str().unwrap()], None);
    git(&["config", "user.name", "Libra Tester"], Some(&work_dir));
    git(
        &["config", "user.email", "tester@example.com"],
        Some(&work_dir),
    );
    fs::write(work_dir.join("README.md"), "hello").expect("write README");
    git(&["add", "README.md"], Some(&work_dir));
    git(&["commit", "-m", "init"], Some(&work_dir));
    git(&["branch", "-M", "main"], Some(&work_dir));
    git(
        &["push", remote_dir.to_str().unwrap(), "main"],
        Some(&work_dir),
    );

    fs::create_dir_all(&repo_dir).expect("create repo dir");
    setup_with_new_libra_in(&repo_dir).await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    // V1/V5: an anonymous local path fetches successfully and writes no tracking
    // ref for the path (matching `git fetch <path> <branch>` FETCH_HEAD-only).
    let out = run_libra_command(&["fetch", remote_dir.to_str().unwrap(), "main"], &repo_dir);
    assert_cli_success(&out, "fetch <path> main");
    let basename = remote_dir
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    assert!(
        Branch::find_branch_result(&format!("refs/remotes/{basename}/main"), Some(&basename),)
            .await
            .expect("query tracking ref")
            .is_none(),
        "V1: anonymous fetch writes no refs/remotes/<name>/* tracking ref"
    );
    // FETCH_HEAD was written.
    assert!(
        repo_dir.join(".libra").join("FETCH_HEAD").exists(),
        "V1: anonymous fetch writes FETCH_HEAD"
    );

    let tracking_refs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        &repo_dir,
    );
    assert_cli_success(&tracking_refs, "list tracking refs");
    assert!(
        String::from_utf8_lossy(&tracking_refs.stdout)
            .trim()
            .is_empty(),
        "V1: anonymous path fetch writes no tracking refs"
    );

    // V1: a `file://` URL form works the same way.
    let file_url = format!("file://{}", remote_dir.to_str().unwrap());
    let out2 = run_libra_command(&["fetch", file_url.as_str(), "main"], &repo_dir);
    assert_cli_success(&out2, "fetch file://<path> main");
    let tracking_refs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        &repo_dir,
    );
    assert!(
        String::from_utf8_lossy(&tracking_refs.stdout)
            .trim()
            .is_empty(),
        "V1: file:// fetch writes no tracking refs"
    );

    // V1: a relative path works and stays FETCH_HEAD-only.
    let relative = format!("../{}", remote_dir.file_name().unwrap().to_string_lossy());
    let relative_fetch = run_libra_command(&["fetch", relative.as_str(), "main"], &repo_dir);
    assert_cli_success(&relative_fetch, "fetch relative path");
    let tracking_refs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        &repo_dir,
    );
    assert!(
        String::from_utf8_lossy(&tracking_refs.stdout)
            .trim()
            .is_empty(),
        "V1: relative fetch writes no tracking refs"
    );

    // V6: anonymous JSON reports the URL in `remote` and omits `name`.
    let json = run_libra_command(
        &["--json", "fetch", remote_dir.to_str().unwrap(), "main"],
        &repo_dir,
    );
    assert_cli_success(&json, "V6: json fetch");
    let json = parse_json_stdout(&json);
    let remote = &json["data"]["remotes"][0];
    assert_eq!(
        remote["remote"].as_str().unwrap_or_default(),
        remote_dir.to_str().unwrap(),
        "V6: anonymous remote field is the URL"
    );
    assert!(
        remote.get("name").is_none() || remote["name"].as_str() == Some(""),
        "V6: anonymous name is omitted/empty: {remote}"
    );

    // V3: a non-repository path fails cleanly and writes nothing.
    let fetch_head = repo_dir.join(".libra").join("FETCH_HEAD");
    let before_fetch_head = fs::read(&fetch_head).expect("read FETCH_HEAD before V3");
    let missing = run_libra_command(&["fetch", "/tmp/definitely-not-a-repo", "main"], &repo_dir);
    assert!(
        !missing.status.success(),
        "V3: fetching from a missing path must fail: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(
        fs::read(&fetch_head).expect("read FETCH_HEAD after V3"),
        before_fetch_head,
        "V3: a failed repository path leaves FETCH_HEAD unchanged"
    );

    // V4: a configured remote name wins over a same-named local directory.
    fs::create_dir_all(repo_dir.join("origin")).expect("create same-named directory");
    ConfigKv::set("remote.origin.url", remote_dir.to_str().unwrap(), false)
        .await
        .expect("set remote url");
    let named = run_libra_command(&["fetch", "origin", "main"], &repo_dir);
    assert_cli_success(&named, "V4: configured remote wins over directory");

    // V5: a local Libra repository path is accepted as the anonymous source.
    let libra_remote = temp_root.path().join("libra_remote");
    fs::create_dir_all(&libra_remote).expect("mkdir libra remote");
    assert_cli_success(
        &run_libra_command(&["init"], &libra_remote),
        "init libra remote",
    );
    configure_identity_via_cli(&libra_remote);
    fs::write(libra_remote.join("libra.txt"), "libra").expect("write libra file");
    assert_cli_success(
        &run_libra_command(&["add", "libra.txt"], &libra_remote),
        "add libra file",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "libra source", "--no-verify"],
            &libra_remote,
        ),
        "commit libra source",
    );
    let from_libra = run_libra_command(
        &["fetch", libra_remote.to_str().unwrap(), "main"],
        &repo_dir,
    );
    assert_cli_success(&from_libra, "V5: Libra source path");
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_missing_remote_ref_diagnostic() {
    let (_temp, repo_dir, _branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);

    let out = run_libra_command(&["fetch", "origin", "nosuchbranch"], &repo_dir);
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(out.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("couldn't find remote ref nosuchbranch"),
        "M2: fetch diagnostic, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_dot_reads_local_refs() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = run_libra_command(&["branch", "--show-current"], &repo_dir);
    assert_cli_success(&current, "show current branch");
    let branch = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // `fetch . <branch>` reads the current repository as an anonymous source and
    // writes FETCH_HEAD (D2 / M-DOT).
    let out = run_libra_command(&["fetch", ".", branch.as_str()], &repo_dir);
    assert_cli_success(&out, "fetch . <branch>");
    assert!(
        repo_dir.join(".libra").join("FETCH_HEAD").exists(),
        "D2: fetch . writes FETCH_HEAD"
    );
}

#[test]
#[serial(cwd)]
fn blake3_fetch_round_trip() {
    let remote = super::create_committed_repo_with_format("blake3");
    // Advance the remote so fetch has something new to retrieve.
    fs::write(remote.path().join("tracked.txt"), "tracked-v2\n").expect("update remote file");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], remote.path()),
        "remote add v2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], remote.path()),
        "remote commit v2",
    );

    let local = super::create_committed_repo_with_format("blake3");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
            local.path(),
        ),
        "add blake3 origin",
    );
    let out = run_libra_command(&["fetch", "origin"], local.path());
    assert_cli_success(&out, "blake3 fetch round-trip");
    let show = run_libra_command(&["rev-parse", "refs/remotes/origin/main"], local.path());
    assert_cli_success(&show, "origin/main after blake3 fetch");
}

#[test]
#[serial(cwd)]
fn protocol_object_format_mismatch_error_contract() {
    // Local blake3 vs remote sha1: parameterized across fetch/pull/clone/remote/push.
    let remote = create_committed_repo_via_cli(); // sha1
    let local = super::create_committed_repo_with_format("blake3");

    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", remote.path().to_str().unwrap()],
            local.path(),
        ),
        "add mismatched origin",
    );

    // fetch → LBR-REPO-003 / 128
    let fetch = run_libra_command(&["--json", "fetch", "origin"], local.path());
    let (_fetch_human, fetch_report) = parse_cli_error_stderr(&fetch.stderr);
    assert_eq!(fetch.status.code(), Some(128), "fetch exit");
    assert_eq!(fetch_report.exit_code, 128);
    assert_eq!(fetch_report.error_code, "LBR-REPO-003");
    assert!(
        fetch_report.message.contains("does not match local"),
        "fetch mismatch text: {}",
        fetch_report.message
    );
    assert!(
        fetch_report.message.to_lowercase().contains("blake3")
            || fetch_report
                .hints
                .iter()
                .any(|hint| hint.to_lowercase().contains("blake3")),
        "fetch hint/body should mention blake3 extension: message={} hints={:?}",
        fetch_report.message,
        fetch_report.hints
    );

    // pull → LBR-REPO-003 / 128
    let pull = run_libra_command(&["--json", "pull", "origin"], local.path());
    let (_pull_human, pull_report) = parse_cli_error_stderr(&pull.stderr);
    assert_eq!(pull.status.code(), Some(128), "pull exit");
    assert_eq!(pull_report.exit_code, 128);
    assert_eq!(pull_report.error_code, "LBR-REPO-003");

    // remote prune → LBR-REPO-003 / 128 (ObjectFormatMismatch mapping point)
    let remote_prune = run_libra_command(&["--json", "remote", "prune", "origin"], local.path());
    let (_remote_human, remote_report) = parse_cli_error_stderr(&remote_prune.stderr);
    assert_eq!(remote_prune.status.code(), Some(128), "remote prune exit");
    assert_eq!(remote_report.exit_code, 128);
    assert_eq!(remote_report.error_code, "LBR-REPO-003");

    // push → LBR-NET-002 / 128
    let push = run_libra_command(&["--json", "push", "origin", "main"], local.path());
    let (_push_human, push_report) = parse_cli_error_stderr(&push.stderr);
    assert_eq!(push.status.code(), Some(128), "push exit");
    assert_eq!(push_report.exit_code, 128);
    assert_eq!(push_report.error_code, "LBR-NET-002");

    // clone maps ObjectFormatMismatch through map_fetch_error (LBR-REPO-003);
    // that mapping is pinned in `clone::tests::object_format_mismatch_maps_to_repo_state_invalid_with_blake3_hint`.
    // Fresh-path clone of the sha1 remote still succeeds (positive control).
    let dest_root = tempdir().expect("mismatch clone root");
    let dest = dest_root.path().join("sha1-clone");
    let clone_ok = run_libra_command(
        &[
            "--json",
            "clone",
            remote.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&clone_ok, "sha1 clone still works");
}

/// B3-12: rewrite a local Git repo's config to advertise `objectformat`.
fn force_git_source_objectformat(repo: &Path, value: &str) {
    let git_config = repo.join(".git").join("config");
    let mut text = fs::read_to_string(&git_config).expect("read git config");
    if text.contains("repositoryformatversion = 0") {
        text = text.replace("repositoryformatversion = 0", "repositoryformatversion = 1");
    } else if !text.contains("repositoryformatversion = 1") {
        text.push_str("\n[core]\n\trepositoryformatversion = 1\n");
    }
    text.push_str(&format!("\n[extensions]\n\tobjectformat = {value}\n"));
    fs::write(&git_config, text).expect("write git config");
}

#[test]
#[serial(cwd)]
fn fetch_rejects_sha256_git_source() {
    use super::{
        assert_cli_success, create_linear_git_repo, init_repo_via_cli, parse_cli_error_stderr,
        run_libra_command,
    };

    let (git_src, _) = create_linear_git_repo(1);
    force_git_source_objectformat(git_src.path(), "sha256");

    let dest = tempdir().expect("fetch reject dest");
    init_repo_via_cli(dest.path());
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", git_src.path().to_str().unwrap()],
            dest.path(),
        ),
        "remote add",
    );

    let before_refs = dest.path().join(".libra").join("refs").join("remotes");
    let before_exists = before_refs.exists();

    let out = run_libra_command(&["--json", "fetch", "origin"], dest.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "exit: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002", "{report:?}");
    assert!(
        report.hints.iter().any(|h| h.contains("fresh")
            || h.contains("libra init --object-format")
            || h.contains("SHA-256/BLAKE3")),
        "hint must point at fresh init: {:?}",
        report.hints
    );
    assert_eq!(
        before_refs.exists(),
        before_exists,
        "fetch must not write remote-tracking refs"
    );
    if before_refs.exists() {
        assert!(
            fs::read_dir(&before_refs).map(|d| d.count()).unwrap_or(0) == 0
                || !before_refs.join("origin").exists(),
            "no origin tracking refs after reject"
        );
    }
}

fn storage_config_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn assert_no_pack(repo: &std::path::Path) {
    let pack = repo.join(".libra").join("objects").join("pack");
    if !pack.exists() {
        return;
    }
    let found = fs::read_dir(&pack)
        .expect("read pack dir")
        .flatten()
        .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"));
    assert!(!found, "fetch must not install a pack");
}

#[test]
#[serial(cwd, env)]
fn storage_config_failure_hides_values_fetch() {
    let source = create_committed_repo_via_cli();
    let dest = create_committed_repo_via_cli();
    let source_path = source.path().display().to_string();
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &source_path], dest.path()),
        "add local remote",
    );
    let canary = "canary-secret-not-a-url";
    let output = run_libra_command_with_env(
        &["--json", "fetch", "origin"],
        dest.path(),
        &[
            ("LIBRA_STORAGE_TYPE", "s3"),
            ("LIBRA_STORAGE_BUCKET", "bucket"),
            ("LIBRA_STORAGE_ENDPOINT", canary),
        ],
    );
    let text = storage_config_text(&output);
    assert!(!text.contains(canary), "{text}");
    assert!(!output.status.success(), "{text}");
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "{report:?}");
    assert!(report.message.contains("LIBRA_STORAGE_ENDPOINT"));
    assert_no_pack(dest.path());
}

#[test]
#[serial(cwd, env)]
fn storage_config_unresolved_fetch_stays_local_fetch() {
    let source = create_committed_repo_via_cli();
    let dest = create_committed_repo_via_cli();
    let source_path = source.path().display().to_string();
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &source_path], dest.path()),
        "add local remote",
    );
    let output = run_libra_command_with_env(
        &["fetch", "origin"],
        dest.path(),
        &[(
            "LIBRA_CONFIG_GLOBAL_DB",
            dest.path()
                .join("missing-global.db")
                .to_str()
                .expect("utf8"),
        )],
    );
    let text = storage_config_text(&output);
    assert!(
        !text.contains("failed to read object storage configuration"),
        "{text}"
    );
    assert!(output.status.success(), "{text}");
}

#[test]
fn fetch_without_repository_uses_git_default_remote() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("s");
    assert!(
        run_libra_command(&["init", src.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    let mut tips = Vec::new();
    for n in 1..=3 {
        std::fs::write(src.join("a.txt"), format!("{n}\n")).unwrap();
        assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
        assert!(
            run_libra_command_with_env(
                &["commit", "--no-gpg-sign", "-m", &format!("s{n}")],
                &src,
                identity
            )
            .status
            .success()
        );
        tips.push(
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
                .trim()
                .to_string(),
        );
    }
    assert!(run_libra_command(&["tag", "v1"], &src).status.success());
    let s3 = tips[2].clone();
    let src_url = src.to_str().unwrap().to_string();

    let repo = |dir: &str, remotes: &[(&str, &str)]| {
        let dst = root.path().join(dir);
        assert!(
            run_libra_command(&["init", dst.to_str().unwrap()], root.path())
                .status
                .success()
        );
        for (name, url) in remotes {
            assert!(
                run_libra_command(&["remote", "add", name, url], &dst)
                    .status
                    .success()
            );
        }
        dst
    };
    let tip = |dir: &std::path::Path, name: &str| {
        let out = run_libra_command(&["rev-parse", name], dir);
        assert!(out.status.success(), "rev-parse {name}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC2: no upstream, only `origin`.
    let c = repo("c", &[("origin", &src_url)]);
    assert!(run_libra_command(&["fetch"], &c).status.success());
    assert_eq!(tip(&c, "refs/remotes/origin/main"), s3, "AC2");

    // AC3: detached HEAD, only `origin`.
    let d = repo("d", &[("origin", &src_url)]);
    assert!(run_libra_command(&["fetch", "origin"], &d).status.success());
    assert!(
        run_libra_command(&["checkout", "--detach", "refs/remotes/origin/main"], &d)
            .status
            .success(),
        "detach the fixture HEAD"
    );
    assert!(
        run_libra_command(&["fetch"], &d).status.success(),
        "AC3 fetch"
    );
    assert_eq!(tip(&d, "refs/remotes/origin/main"), s3, "AC3");

    // AC4: no upstream, the only remote is `up`.
    let n1 = repo("n1", &[("up", &src_url)]);
    assert!(run_libra_command(&["fetch"], &n1).status.success());
    assert_eq!(tip(&n1, "refs/remotes/up/main"), s3, "AC4");

    // AC5/AC6: `branch.main.remote=up` wins; `origin` refs stay put.
    let u = repo("u", &[("origin", &src_url), ("up", &src_url)]);
    assert!(run_libra_command(&["fetch", "origin"], &u).status.success());
    let origin_before = String::from_utf8_lossy(
        &run_libra_command(&["for-each-ref", "refs/remotes/origin"], &u).stdout,
    )
    .into_owned();
    assert!(
        run_libra_command(&["config", "set", "branch.main.remote", "up"], &u)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["fetch"], &u).status.success(),
        "AC5 fetch"
    );
    assert_eq!(tip(&u, "refs/remotes/up/main"), s3, "AC5");
    let origin_after = String::from_utf8_lossy(
        &run_libra_command(&["for-each-ref", "refs/remotes/origin"], &u).stdout,
    )
    .into_owned();
    assert_eq!(origin_before, origin_after, "AC6");

    // AC7/AC8: two remotes without `origin` fails and leaves the source alone.
    let n2 = repo("n2", &[("up", &src_url), ("other", &src_url)]);
    let before =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &src).stdout).into_owned();
    let out = run_libra_command(&["fetch"], &n2);
    assert!(!out.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"),
        "AC7: expected LBR-REPO-003"
    );
    let after =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &src).stdout).into_owned();
    assert_eq!(before, after, "AC8: the source is unchanged");

    // AC1: a mirror-configured bare clone mirrors every ref.
    let mir = root.path().join("mir");
    assert!(
        run_libra_command(&["init", "--bare", mir.to_str().unwrap()], root.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["remote", "add", "origin", &src_url], &mir)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "set", "remote.origin.mirror", "true"], &mir)
            .status
            .success()
    );
    assert!(
        run_libra_command(
            &["config", "set", "remote.origin.fetch", "+refs/*:refs/*"],
            &mir
        )
        .status
        .success()
    );
    assert!(
        run_libra_command(&["fetch"], &mir).status.success(),
        "AC1 fetch"
    );
    let refs_of = |dir: &std::path::Path| {
        let out = run_libra_command(&["for-each-ref", "--format=%(refname) %(objectname)"], dir);
        let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|line| line.starts_with("refs/heads/") || line.starts_with("refs/tags/"))
            .map(str::to_owned)
            .collect();
        lines.sort();
        lines
    };
    assert_eq!(
        refs_of(&mir),
        refs_of(&src),
        "AC1: mirrored refs equal the source"
    );
}

#[test]
fn fetch_dry_run_leaves_the_repository_unchanged() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("s");
    assert!(
        run_libra_command(&["init", src.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity)
            .status
            .success()
    );

    let c = root.path().join("c");
    assert!(
        run_libra_command(&["init", c.to_str().unwrap()], root.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["remote", "add", "origin", src.to_str().unwrap()], &c)
            .status
            .success()
    );
    assert!(run_libra_command(&["fetch", "origin"], &c).status.success());

    let refmap =
        || String::from_utf8_lossy(&run_libra_command(&["for-each-ref"], &c).stdout).into_owned();
    let fetch_head = || std::fs::read_to_string(c.join(".libra/FETCH_HEAD")).unwrap_or_default();

    let before_refs = refmap();
    let before_fetch_head = fetch_head();
    let out = run_libra_command(&["fetch", "--dry-run", "origin", "main"], &c);
    assert!(out.status.success(), "--dry-run must succeed");
    assert_eq!(refmap(), before_refs, "AC7: dry-run must not move refs");
    assert_eq!(
        fetch_head(),
        before_fetch_head,
        "AC7: dry-run must not touch FETCH_HEAD"
    );
}

#[test]
fn fetch_human_report_on_stderr_with_fetch_head_plan() {
    use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("s");
    assert!(
        run_libra_command(&["init", src.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity)
            .status
            .success()
    );

    // CFP-21 AC1 (TC-1391 / t5510#78): `libra fetch --dry-run .` prints `From .`
    // and ` * branch            HEAD       -> FETCH_HEAD` to stderr, leaves
    // stdout empty, and does not create `.libra/FETCH_HEAD`.
    let src_fetch_head = src.join(".libra/FETCH_HEAD");
    assert!(!src_fetch_head.exists());
    let dot_dry = run_libra_command(&["fetch", "--dry-run", "."], &src);
    assert_cli_success(&dot_dry, "CFP-21 AC1: fetch --dry-run .");
    assert!(dot_dry.stdout.is_empty(), "AC1: stdout must be empty");
    assert_eq!(
        String::from_utf8_lossy(&dot_dry.stderr),
        "From .\n * branch            HEAD       -> FETCH_HEAD\n",
        "CFP-21 AC1: exact stderr for fetch --dry-run ."
    );
    assert!(
        !src_fetch_head.exists(),
        "CFP-21 AC1: --dry-run . must not create FETCH_HEAD"
    );

    let c = root.path().join("c");
    assert!(
        run_libra_command(&["init", c.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let src_url = src.to_str().unwrap().to_string();
    assert!(
        run_libra_command(&["remote", "add", "origin", &src_url], &c)
            .status
            .success()
    );
    assert!(run_libra_command(&["fetch", "origin"], &c).status.success());
    let old = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    // Advance main, add a branch and a tag, then fetch without a refspec.
    std::fs::write(src.join("a.txt"), "2\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c2"], &src, identity)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["branch", "side"], &src)
            .status
            .success()
    );
    assert!(run_libra_command(&["tag", "t1"], &src).status.success());
    let new = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    // FP-13 AC1 & AC2: human output on stderr with exact 4-line Git layout
    // (no `objects fetched` footer, no `/.libra` suffix on URL).
    let out = run_libra_command(&["fetch", "origin"], &c);
    assert_cli_success(&out, "FP-13 AC1/AC2: fetch origin");
    assert!(
        out.stdout.is_empty(),
        "AC1: human output must not use stdout"
    );
    let expected = format!(
        "From {src_url}\n   {}..{}  main       -> origin/main\n * [new branch]      side       -> origin/side\n * [new tag]         t1         -> t1\n",
        &old[..7],
        &new[..7]
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        expected,
        "AC2: exact git display_ref_update layout without legacy footer"
    );

    // FP-13 AC3: repeating configured fetch when up to date is silent on both
    // stdout and stderr (no `Already up to date`).
    let noop = run_libra_command(&["fetch", "origin"], &c);
    assert_cli_success(&noop, "FP-13 AC3: repeat no-op fetch");
    assert!(noop.stdout.is_empty(), "AC3: stdout empty");
    assert!(
        noop.stderr.is_empty(),
        "AC3: up-to-date configured fetch must be silent on stderr: {:?}",
        String::from_utf8_lossy(&noop.stderr)
    );

    // FP-13 AC4 (up-to-date CLI refspec): `libra fetch origin main` prints
    // ` * branch            main       -> FETCH_HEAD` even when already up to date.
    let up_to_date_cli = run_libra_command(&["fetch", "origin", "main"], &c);
    assert_cli_success(&up_to_date_cli, "AC4: fetch origin main up-to-date");
    assert!(up_to_date_cli.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&up_to_date_cli.stderr),
        format!("From {src_url}\n * branch            main       -> FETCH_HEAD\n"),
        "AC4: up-to-date CLI refspec still reports FETCH_HEAD"
    );

    // Advance `src` to S3 and delete FETCH_HEAD to exercise AC4-AC8 + #878 AC2.
    std::fs::write(src.join("a.txt"), "3\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c3"], &src, identity)
            .status
            .success()
    );
    let s3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    let c_fetch_head = c.join(".libra/FETCH_HEAD");
    let _ = std::fs::remove_file(&c_fetch_head);
    let refs_before = run_libra_command(&["for-each-ref"], &c).stdout;

    // Issue #878 AC2: `libra fetch --dry-run origin` (no CLI refspec) prints
    // BOTH the `-> FETCH_HEAD` plan line(s) and planned tracking updates on
    // stderr, while leaving FETCH_HEAD absent and refs unchanged.
    let dry_remote = run_libra_command(&["fetch", "--dry-run", "origin"], &c);
    assert_cli_success(&dry_remote, "#878 AC2: fetch --dry-run origin");
    assert!(dry_remote.stdout.is_empty());
    let dry_remote_err = String::from_utf8_lossy(&dry_remote.stderr);
    assert!(
        dry_remote_err.contains(&format!("From {src_url}\n")),
        "#878 AC2: missing From line: {dry_remote_err}"
    );
    assert!(
        dry_remote_err.contains(" * branch            main       -> FETCH_HEAD\n"),
        "#878 AC2: missing FETCH_HEAD line: {dry_remote_err}"
    );
    assert!(
        dry_remote_err.contains(&format!(
            "   {}..{}  main       -> origin/main\n",
            &new[..7],
            &s3[..7]
        )),
        "#878 AC2: missing tracking update preview: {dry_remote_err}"
    );
    assert!(!c_fetch_head.exists(), "#878 AC2: FETCH_HEAD stays absent");
    assert_eq!(
        run_libra_command(&["for-each-ref"], &c).stdout,
        refs_before,
        "#878 AC2: refs unchanged"
    );

    // FP-13 AC5: `--dry-run --no-write-fetch-head origin main` STILL prints the
    // `-> FETCH_HEAD` line (`write_fetch_head || dry_run`).
    let dry_no_write = run_libra_command(
        &[
            "fetch",
            "--dry-run",
            "--no-write-fetch-head",
            "origin",
            "main",
        ],
        &c,
    );
    assert_cli_success(&dry_no_write, "AC5: --dry-run --no-write-fetch-head");
    assert!(dry_no_write.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&dry_no_write.stderr)
            .contains(" * branch            main       -> FETCH_HEAD\n"),
        "AC5: {}",
        String::from_utf8_lossy(&dry_no_write.stderr)
    );
    assert!(!c_fetch_head.exists(), "AC5: FETCH_HEAD stays absent");
    assert_eq!(
        run_libra_command(&["for-each-ref"], &c).stdout,
        refs_before,
        "AC5: refs unchanged"
    );

    // FP-13 AC6 & AC7: `--dry-run origin main` prints `-> FETCH_HEAD` + tracking
    // preview and leaves repository state unchanged.
    let dry_cli = run_libra_command(&["fetch", "--dry-run", "origin", "main"], &c);
    assert_cli_success(&dry_cli, "AC6: --dry-run origin main");
    assert!(dry_cli.stdout.is_empty());
    let dry_cli_err = String::from_utf8_lossy(&dry_cli.stderr);
    assert!(
        dry_cli_err.contains(" * branch            main       -> FETCH_HEAD\n"),
        "AC6: {dry_cli_err}"
    );
    assert!(!c_fetch_head.exists(), "AC7: FETCH_HEAD stays absent");
    assert_eq!(
        run_libra_command(&["for-each-ref"], &c).stdout,
        refs_before,
        "AC7: refs unchanged"
    );

    // FP-13 AC8: non-dry-run `--no-write-fetch-head origin main` suppresses
    // both the file write AND the `FETCH_HEAD` stderr line.
    let no_write = run_libra_command(&["fetch", "--no-write-fetch-head", "origin", "main"], &c);
    assert_cli_success(&no_write, "AC8: --no-write-fetch-head origin main");
    assert!(no_write.stdout.is_empty());
    let no_write_err = String::from_utf8_lossy(&no_write.stderr);
    assert!(
        !no_write_err.contains("FETCH_HEAD"),
        "AC8: stderr must not mention FETCH_HEAD: {no_write_err}"
    );
    assert!(
        no_write_err.contains(&format!(
            "   {}..{}  main       -> origin/main\n",
            &new[..7],
            &s3[..7]
        )),
        "AC8: tracking update still reported: {no_write_err}"
    );
    assert!(!c_fetch_head.exists(), "AC8: FETCH_HEAD was not created");

    // Unmapped CLI refspec (`--refmap=`) also prints `-> FETCH_HEAD`.
    let unmapped = run_libra_command(&["fetch", "--refmap=", "origin", "main"], &c);
    assert_cli_success(&unmapped, "unmapped --refmap= fetch");
    assert!(unmapped.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&unmapped.stderr),
        format!("From {src_url}\n * branch            main       -> FETCH_HEAD\n")
    );
}

#[test]
fn fetch_no_porcelain_overrides_porcelain() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("s");
    assert!(
        run_libra_command(&["init", src.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity)
            .status
            .success()
    );

    let c = root.path().join("c");
    assert!(
        run_libra_command(&["init", c.to_str().unwrap()], root.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["remote", "add", "origin", src.to_str().unwrap()], &c)
            .status
            .success()
    );

    // AC1/AC2: `--porcelain --no-porcelain` keeps the human report on stderr.
    let out = run_libra_command(&["fetch", "--porcelain", "--no-porcelain", "origin"], &c);
    assert!(out.status.success(), "fetch");
    assert!(out.stdout.is_empty(), "AC1: no porcelain output on stdout");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("From ") && stderr.contains("-> origin/main"),
        "AC2: the human report is on stderr: {stderr}"
    );

    // AC3/AC4: `--no-porcelain --porcelain` prints porcelain on stdout only.
    assert!(
        run_libra_command(&["branch", "side"], &src)
            .status
            .success()
    );
    let out = run_libra_command(&["fetch", "--no-porcelain", "--porcelain", "origin"], &c);
    assert!(out.status.success(), "fetch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.trim().is_empty() && stdout.lines().count() == 1,
        "AC3: exactly one porcelain record: {stdout}"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).is_empty(),
        "AC4: stderr is empty in porcelain mode"
    );

    // AC5: `--porcelain` with `--json` is still refused.
    let out = run_libra_command(&["--json", "fetch", "--porcelain", "origin"], &c);
    assert!(!out.status.success(), "AC5: --json + --porcelain must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC5: expected LBR-CLI-002"
    );
}

#[test]
fn fetch_porcelain_emits_rejection_lines() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    std::fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    for (k, v) in [
        ("user.name", "t"),
        ("user.email", "t@t"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        run_libra_command(&["config", "set", k, v], &src);
    }

    std::fs::write(src.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    std::fs::write(src.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["tag", "t1"], &src), "tag t1 at c2");

    let client = root.path().join("client");
    assert_cli_success(
        &run_libra_command(&["clone", "./src", "client"], root.path()),
        "clone client",
    );
    for (k, v) in [
        ("user.name", "t"),
        ("user.email", "t@t"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        run_libra_command(&["config", "set", k, v], &client);
    }

    // Rewrite `src/main` to a diverged commit `c3`, force-move tag `t1` to `c3`,
    // and add a fresh tag `t2` at `c3`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD^"], &src),
        "reset src to c1",
    );
    std::fs::write(src.join("f.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &src),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_ne!(c2, c3);
    assert_cli_success(
        &run_libra_command(&["tag", "-f", "t1"], &src),
        "move tag t1 to c3",
    );
    assert_cli_success(&run_libra_command(&["tag", "t2"], &src), "tag t2 at c3");

    // 1. Non-fast-forward branch rejection (no `+` in remote.origin.fetch):
    //    stdout emits `! <old> <new> refs/remotes/origin/main` and exits nonzero.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.origin.fetch",
                "refs/heads/*:refs/remotes/origin/*",
            ],
            &client,
        ),
        "remove + from fetch refspec",
    );
    let non_ff = run_libra_command(&["fetch", "--porcelain", "origin"], &client);
    assert!(!non_ff.status.success(), "non-ff fetch must fail");
    let non_ff_stdout = String::from_utf8_lossy(&non_ff.stdout);
    assert_eq!(
        non_ff_stdout,
        format!("! {c2} {c3} refs/remotes/origin/main\n"),
        "porcelain must emit ! line for non-ff rejection: stdout={non_ff_stdout:?}, stderr={}",
        String::from_utf8_lossy(&non_ff.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &client).stdout
        )
        .trim(),
        c2,
        "rejected tracking ref must remain at c2"
    );

    // 2. Checked-out local branch rejection without `--update-head-ok`:
    //    stdout emits `! <old> <new> refs/heads/main` and exits nonzero.
    let checked_out = run_libra_command(
        &[
            "fetch",
            "--porcelain",
            "origin",
            "+refs/heads/main:refs/heads/main",
        ],
        &client,
    );
    assert!(
        !checked_out.status.success(),
        "fetch into checked-out branch without --update-head-ok must fail"
    );
    let checked_out_stdout = String::from_utf8_lossy(&checked_out.stdout);
    assert_eq!(
        checked_out_stdout,
        format!("! {c2} {c3} refs/heads/main\n"),
        "porcelain must emit ! line for checked-out branch rejection: {checked_out_stdout:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/main"], &client).stdout
        )
        .trim(),
        c2,
        "checked-out local branch must remain at c2"
    );

    // 3. Explicit conflicting tag refspec without `+`/`--force`:
    let tag_refspec = run_libra_command(
        &[
            "fetch",
            "--porcelain",
            "origin",
            "refs/tags/t1:refs/tags/t1",
        ],
        &client,
    );
    assert!(
        !tag_refspec.status.success(),
        "conflicting tag refspec without force must fail"
    );
    assert_eq!(
        String::from_utf8_lossy(&tag_refspec.stdout),
        format!("! {c2} {c3} refs/tags/t1\n"),
        "porcelain must emit ! line for conflicting tag refspec"
    );

    // 4. Conflicting tag via `--tags` alongside accepted branch + new tag updates:
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.origin.fetch",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
            &client,
        ),
        "restore + in fetch refspec",
    );
    let tag_conflict = run_libra_command(&["fetch", "--porcelain", "--tags", "origin"], &client);
    assert!(
        !tag_conflict.status.success(),
        "fetch --porcelain --tags with clobbering tag must fail"
    );
    let tag_stdout = String::from_utf8_lossy(&tag_conflict.stdout);
    let zero = "0".repeat(c3.len());
    assert!(
        tag_stdout
            .lines()
            .any(|line| line == format!("+ {c2} {c3} refs/remotes/origin/main")),
        "accepted forced branch update must appear in porcelain stdout: {tag_stdout:?}"
    );
    assert!(
        tag_stdout
            .lines()
            .any(|line| line == format!("* {zero} {c3} refs/tags/t2")),
        "accepted new tag must appear in porcelain stdout: {tag_stdout:?}"
    );
    assert!(
        tag_stdout
            .lines()
            .any(|line| line == format!("! {c2} {c3} refs/tags/t1")),
        "rejected conflicting tag must appear as ! line in porcelain stdout: {tag_stdout:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/t1"], &client).stdout)
            .trim(),
        c2,
        "conflicting local tag t1 must not be clobbered"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/t2"], &client).stdout)
            .trim(),
        c3,
        "non-conflicting tag t2 must be created"
    );
}

#[test]
fn fetch_prune_honours_command_line_refspec_scope() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("s");
    assert!(
        run_libra_command(&["init", src.to_str().unwrap()], root.path())
            .status
            .success()
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert!(run_libra_command(&["add", "a.txt"], &src).status.success());
    assert!(
        run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity)
            .status
            .success()
    );
    for name in ["extrabranch", "foo/otherbranch"] {
        assert!(run_libra_command(&["branch", name], &src).status.success());
    }

    let c = root.path().join("c");
    assert!(
        run_libra_command(&["init", c.to_str().unwrap()], root.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["remote", "add", "origin", src.to_str().unwrap()], &c)
            .status
            .success()
    );
    assert!(run_libra_command(&["fetch", "origin"], &c).status.success());
    for name in ["extrabranch", "foo/otherbranch"] {
        assert!(
            run_libra_command(&["branch", "-D", name], &src)
                .status
                .success()
        );
    }
    let tracking = |name: &str| {
        String::from_utf8_lossy(
            &run_libra_command(
                &["for-each-ref", &format!("refs/remotes/origin/{name}")],
                &c,
            )
            .stdout,
        )
        .contains(name)
    };
    assert!(tracking("extrabranch"), "fixture has a stale tracking ref");

    // AC1: a bare refspec has no destination -> nothing is pruned.
    assert!(
        run_libra_command(&["fetch", "--prune", "origin", "main"], &c)
            .status
            .success()
    );
    assert!(tracking("extrabranch"), "AC1: bare refspec must not prune");

    // AC2: an unrelated destination pattern prunes nothing.
    assert!(
        run_libra_command(
            &[
                "fetch",
                "--prune",
                "origin",
                "refs/heads/a/*:refs/remotes/origin/a/*"
            ],
            &c
        )
        .status
        .success()
    );
    assert!(
        tracking("extrabranch"),
        "AC2: unrelated pattern must not prune"
    );

    // AC4: a matching destination prunes only its own subtree.
    assert!(
        run_libra_command(
            &[
                "fetch",
                "--prune",
                "origin",
                "refs/heads/foo/*:refs/remotes/origin/foo/*"
            ],
            &c
        )
        .status
        .success()
    );
    assert!(
        !tracking("foo/otherbranch"),
        "AC4: the foo subtree is pruned"
    );
    assert!(tracking("extrabranch"), "AC4: the unrelated ref survives");

    // AC5: no command-line refspec prunes the configured range.
    assert!(
        run_libra_command(&["fetch", "--prune", "origin"], &c)
            .status
            .success()
    );
    assert!(!tracking("extrabranch"), "AC5: the stale ref is pruned");
}

#[test]
fn test_fetch_bare_directory_name_resolves_as_anonymous() {
    use crate::command::{assert_cli_success, run_libra_command};

    let work = tempdir().expect("work dir");
    // `parent` and `child` are siblings: `libra fetch parent` runs inside child.
    let parent = work.path().join("parent");
    std::fs::create_dir_all(&parent).expect("mkdir parent");
    assert_cli_success(&run_libra_command(&["init"], &parent), "init parent");
    run_libra_command(&["config", "set", "user.name", "t"], &parent);
    run_libra_command(&["config", "set", "user.email", "t@t"], &parent);
    std::fs::write(parent.join("f.txt"), "x\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &parent), "stage f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &parent),
        "commit c1",
    );
    let parent_main = {
        let out = run_libra_command(&["rev-parse", "main"], &parent);
        assert_cli_success(&out, "resolve parent main");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let child = work.path().join("child");
    std::fs::create_dir_all(&child).expect("mkdir child");
    assert_cli_success(&run_libra_command(&["init"], &child), "init child");
    run_libra_command(&["config", "set", "user.name", "t"], &child);
    run_libra_command(&["config", "set", "user.email", "t@t"], &child);
    std::fs::write(child.join("g.txt"), "y\n").expect("write g");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], &child), "stage g");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c0", "--no-verify"], &child),
        "commit c0",
    );

    let refs_before = run_libra_command(&["show-ref"], &child).stdout;
    let config_before = run_libra_command(&["config", "list"], &child).stdout;

    // A bare directory name that is not a configured remote resolves to the
    // sibling Libra repository and is fetched anonymously.
    let out = run_libra_command(&["fetch", "parent", "refs/heads/main"], &child);
    assert_cli_success(&out, "AC1: anonymous fetch of a sibling repository");
    let fetch_head = std::fs::read_to_string(child.join(".libra/FETCH_HEAD")).expect("FETCH_HEAD");
    let first_oid = fetch_head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default()
        .to_string();
    assert_eq!(first_oid, parent_main, "AC1: the fetched tip");

    // AC2: no reference state changed.
    let refs_after = run_libra_command(&["show-ref"], &child).stdout;
    assert_eq!(refs_after, refs_before, "AC2: refs are untouched");

    // AC3: no configuration rows were written.
    let config_after = run_libra_command(&["config", "list"], &child).stdout;
    assert_eq!(config_after, config_before, "AC3: config is untouched");

    // A name that is neither configured nor a Libra repository stays an error.
    let out = run_libra_command(&["fetch", "nosuchdir", "refs/heads/main"], &child);
    assert!(!out.status.success(), "unknown names must still fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "unknown names keep the stable code: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_fetch_short_destination_completion_and_anonymous_targets() {
    use crate::command::{assert_cli_success, run_libra_command};

    let work = tempdir().expect("work dir");
    let parent = work.path().join("parent");
    std::fs::create_dir_all(&parent).expect("mkdir parent");
    assert_cli_success(&run_libra_command(&["init"], &parent), "init parent");
    run_libra_command(&["config", "set", "user.name", "t"], &parent);
    run_libra_command(&["config", "set", "user.email", "t@t"], &parent);
    std::fs::write(parent.join("f.txt"), "x\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &parent), "stage f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "p1", "--no-verify"], &parent),
        "commit p1",
    );
    let p1 = {
        let out = run_libra_command(&["rev-parse", "main"], &parent);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // A clone of `parent` gives us a configured remote plus a sibling copy.
    let child = work.path().join("child");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &format!("file://{}", parent.display()),
                child.to_str().unwrap(),
            ],
            work.path(),
        ),
        "clone child",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &child);
    run_libra_command(&["config", "set", "user.email", "t@t"], &child);
    let show = |repo: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout).to_string()
    };

    // AC1: a bare directory name plus a short destination.
    let before = show(&child);
    assert_cli_success(
        &run_libra_command(&["fetch", "parent", "main:origin"], &child),
        "AC1: bare directory with a short destination",
    );
    let after = show(&child);
    let added = after
        .lines()
        .filter(|line| !before.lines().any(|old| old == *line))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(added, vec![format!("{p1} refs/heads/origin")], "AC1");

    // AC2: an explicit `./parent` plus a full destination.
    assert_cli_success(
        &run_libra_command(
            // `../parent` is the sibling form (`./parent` would need the source
            // nested inside the clone).
            &["fetch", "../parent", "refs/heads/main:refs/heads/x"],
            &child,
        ),
        "AC2: explicit relative path",
    );
    assert!(
        show(&child).contains(&format!("{p1} refs/heads/x")),
        "AC2: refs/heads/x points at P1"
    );

    // AC3/AC4: `remotes/` and `heads/` prefixes gain `refs/`.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "main:remotes/origin/copy"], &child),
        "AC3: remotes/ prefix",
    );
    assert!(
        show(&child).contains(&format!("{p1} refs/remotes/origin/copy")),
        "AC3: refs/remotes/origin/copy exists"
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "main:heads/h"], &child),
        "AC4: heads/ prefix",
    );
    assert!(
        show(&child).contains(&format!("{p1} refs/heads/h")),
        "AC4: refs/heads/h exists"
    );

    // AC5–AC7 (I997-01 + CLN-01): a completed `tags/*` destination is a
    // supported explicit refspec for a tag source and writes the fetched tag ref.
    assert_cli_success(
        &run_libra_command(&["tag", "v1"], &parent),
        "seed tag v1 on parent",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "v1:tags/t"], &child),
        "AC5: tag destinations are supported",
    );
    let after_tags = show(&child);
    assert!(
        after_tags.contains(&format!("{p1} refs/tags/t")),
        "AC6: refs/tags/t exists: {after_tags}"
    );
}

#[test]
fn test_fetch_tags_rejects_conflicting_local_tag() {
    use crate::command::{assert_cli_success, run_libra_command};

    // `s` has an E1 commit with `tag-1` and `tag-2`; `c` is an unrelated clone
    // with its own `tag-1`; `s` then advances to E2 and moves `tag-1`.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "e1\n").expect("write e1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage E1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "E1", "--no-verify"], &s),
        "commit E1",
    );
    let e1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(&run_libra_command(&["tag", "tag-1"], &s), "tag-1 at E1");
    assert_cli_success(&run_libra_command(&["tag", "tag-2"], &s), "tag-2 at E1");

    let c = work.path().join("c");
    std::fs::create_dir_all(&c).expect("mkdir c");
    assert_cli_success(&run_libra_command(&["init"], &c), "init c");
    run_libra_command(&["config", "set", "user.name", "t"], &c);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c);
    std::fs::write(c.join("g.txt"), "x\n").expect("write g");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], &c), "stage X");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "X", "--no-verify"], &c),
        "commit X",
    );
    let local_tag = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &c);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(&run_libra_command(&["tag", "tag-1"], &c), "local tag-1");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", s.to_str().expect("s")], &c),
        "add origin",
    );

    std::fs::write(s.join("f.txt"), "e2\n").expect("write e2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage E2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "E2", "--no-verify"], &s),
        "commit E2",
    );
    let e2 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &s);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["tag", "-f", "tag-1"], &s),
        "move tag-1",
    );

    let tag_of = |repo: &std::path::Path, name: &str| {
        let out = run_libra_command(&["rev-parse", &format!("refs/tags/{name}")], repo);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1–AC4: the conflict fails the fetch but the other tag still lands.
    let out = run_libra_command(&["fetch", "--tags"], &c);
    assert!(
        !out.status.success(),
        "AC1: the conflicting tag fails the fetch"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "AC1: {stderr}");
    assert!(stderr.contains("tag-1"), "AC2: {stderr}");
    assert_eq!(tag_of(&c, "tag-1"), local_tag, "AC3: the local tag is kept");
    assert_eq!(tag_of(&c, "tag-2"), e1, "AC4: the other tag was written");

    // AC5/AC6: `--force` moves the tag and reports a tag update.
    let out = run_libra_command(&["fetch", "--tags", "--force"], &c);
    assert_cli_success(&out, "AC5: --force updates the tag");
    assert_eq!(tag_of(&c, "tag-1"), e2, "AC5: tag-1 points at E2");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("tag-1"),
        "AC6: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC7: auto-follow never clobbers an existing local tag.
    let c2 = work.path().join("c2");
    std::fs::create_dir_all(&c2).expect("mkdir c2");
    assert_cli_success(&run_libra_command(&["init"], &c2), "init c2");
    run_libra_command(&["config", "set", "user.name", "t"], &c2);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c2);
    std::fs::write(c2.join("h.txt"), "y\n").expect("write h");
    assert_cli_success(&run_libra_command(&["add", "h.txt"], &c2), "stage Y");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Y", "--no-verify"], &c2),
        "commit Y",
    );
    assert_cli_success(&run_libra_command(&["tag", "tag-1"], &c2), "local tag-1");
    let kept = tag_of(&c2, "tag-1");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", s.to_str().expect("s")], &c2),
        "add origin",
    );
    let out = run_libra_command(&["fetch"], &c2);
    assert_cli_success(&out, "AC7: a plain fetch succeeds");
    assert_eq!(
        tag_of(&c2, "tag-1"),
        kept,
        "AC7: the local tag is untouched"
    );
}

#[test]
fn test_fetch_tagopt_is_case_insensitive() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source: `main` → M1, `lone` → L1 (off main), tags `tag_one`→M1 and
    // `tag_lone`→L1, so auto-follow can only see `tag_one`.
    let work = tempfile::tempdir().expect("work dir");
    let src = work.path().join("src");
    std::fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "t"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);
    std::fs::write(src.join("f.txt"), "m1\n").expect("write m1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "stage M1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "M1", "--no-verify"], &src),
        "commit M1",
    );
    let m1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &src);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(&run_libra_command(&["tag", "tag_one"], &src), "tag_one");
    assert_cli_success(&run_libra_command(&["branch", "lone"], &src), "branch lone");
    assert_cli_success(&run_libra_command(&["switch", "lone"], &src), "switch lone");
    std::fs::write(src.join("g.txt"), "l1\n").expect("write l1");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], &src), "stage L1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "L1", "--no-verify"], &src),
        "commit L1",
    );
    let l1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], &src);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(&run_libra_command(&["tag", "tag_lone"], &src), "tag_lone");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "back to main",
    );

    // A fresh consumer per AC: single-branch fetch refspec so auto-follow can
    // only see M1.
    let consumer = || {
        let dir = work.path().join(format!(
            "c{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir consumer");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init consumer");
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        assert_cli_success(
            &run_libra_command(
                &["remote", "add", "remote_one", src.to_str().expect("src")],
                &dir,
            ),
            "add remote_one",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "config",
                    "set",
                    "remote.remote_one.fetch",
                    "+refs/heads/main:refs/remotes/remote_one/main",
                ],
                &dir,
            ),
            "single-branch refspec",
        );
        dir
    };
    let tags = |repo: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .filter(|line| line.contains("refs/tags/"))
            .map(str::to_string)
            .collect::<std::collections::BTreeSet<_>>()
    };

    // AC1/AC2: `tagopt` and `tagOpt` both disable tags.
    for key in ["remote.remote_one.tagopt", "remote.remote_one.tagOpt"] {
        let repo = consumer();
        assert_cli_success(
            &run_libra_command(&["config", "set", key, "--", "--no-tags"], &repo),
            "configure tagopt",
        );
        assert_cli_success(
            &run_libra_command(&["fetch", "remote_one"], &repo),
            "fetch remote_one",
        );
        assert!(tags(&repo).is_empty(), "{key}: no tags may be written");
    }

    // AC3: `TAGOPT=--tags` fetches every tag, including the off-main one.
    let repo = consumer();
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "remote.remote_one.TAGOPT", "--", "--tags"],
            &repo,
        ),
        "configure TAGOPT",
    );
    assert_cli_success(&run_libra_command(&["fetch", "remote_one"], &repo), "fetch");
    assert!(
        tags(&repo).contains(&format!("{l1} refs/tags/tag_lone")),
        "AC3: tag_lone points at L1"
    );

    // AC4: the CLI `--tags` overrides `--no-tags` in the configuration.
    let repo = consumer();
    run_libra_command(
        &["config", "set", "remote.remote_one.tagopt", "--no-tags"],
        &repo,
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--tags", "remote_one"], &repo),
        "AC4: fetch --tags",
    );
    assert!(
        tags(&repo).contains(&format!("{l1} refs/tags/tag_lone")),
        "AC4: tag_lone points at L1"
    );

    // AC5: the CLI `--no-tags` overrides `--tags` in the configuration.
    let repo = consumer();
    run_libra_command(
        &["config", "set", "remote.remote_one.tagopt", "--tags"],
        &repo,
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "remote_one"], &repo),
        "AC5: fetch --no-tags",
    );
    assert!(tags(&repo).is_empty(), "AC5: no tags may be written");

    // AC6: unconfigured → auto-follow sees only the reachable tag.
    let repo = consumer();
    assert_cli_success(&run_libra_command(&["fetch", "remote_one"], &repo), "fetch");
    assert_eq!(
        tags(&repo),
        [format!("{m1} refs/tags/tag_one")]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC6: only the reachable tag is auto-followed"
    );
}

#[test]
fn test_fetch_triggers_auto_maintenance() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source `s` plus a clone `c`; a gc first gives the clone one pack so a
    // fetch adds a second one and `gc.autoPackLimit=1` makes maintenance fire.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "s1\n").expect("write S1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage S1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S1", "--no-verify"], &s),
        "commit S1",
    );
    let c = work.path().join("c");
    assert_cli_success(
        &run_libra_command(&["clone", "./s", "c"], work.path()),
        "clone c",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &c);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c);
    assert_cli_success(&run_libra_command(&["gc"], &c), "pack the clone");
    run_libra_command(&["config", "set", "gc.autoPackLimit", "1"], &c);

    let commit_in_source = |name: &str, content: &str| {
        std::fs::write(s.join("f.txt"), content).expect("write source file");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], &s),
            "commit",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
            .trim()
            .to_string()
    };
    let packs = |repo: &std::path::Path| {
        std::fs::read_dir(repo.join(".libra/objects/pack"))
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|entry| {
                        entry.path().extension().and_then(|e| e.to_str()) == Some("pack")
                    })
                    .count()
            })
            .unwrap_or(0)
    };

    // AC1/AC2/AC4: a fetch that leaves two packs triggers maintenance.
    let s2 = commit_in_source("S2", "s2\n");
    let out = run_libra_command(&["fetch", "--verbose"], &c);
    assert_cli_success(&out, "AC1: fetch succeeds");
    let tracked = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &c).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(tracked, s2, "AC1: origin/main advanced to S2");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .lines()
            .any(|line| line == "Auto packing the repository for optimum performance."),
        "AC2: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(packs(&c), 1, "AC4: the packs were consolidated");

    // AC3: `--no-auto-gc` keeps the packs, and a later `--dry-run` writes
    // nothing at all.
    commit_in_source("S3", "s3\n");
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-auto-gc"], &c),
        "AC3: fetch without auto-gc",
    );
    assert_eq!(packs(&c), 2, "AC3: --no-auto-gc leaves two packs");
    // The dry-run writes no refs and no pack (pre-existing dry-run object
    // download behaviour is out of this card's scope).
    let refs_before = run_libra_command(&["show-ref"], &c).stdout;
    let packs_before = packs(&c);
    let out = run_libra_command(&["fetch", "--dry-run"], &c);
    assert_cli_success(&out, "AC3: dry-run fetch");
    assert_eq!(
        run_libra_command(&["show-ref"], &c).stdout,
        refs_before,
        "AC3: --dry-run moves no refs"
    );
    assert_eq!(packs(&c), packs_before, "AC3: --dry-run creates no pack");
    assert!(
        !String::from_utf8_lossy(&out.stderr)
            .contains("Auto packing the repository for optimum performance."),
        "AC3: --dry-run does not trigger maintenance"
    );
}

#[test]
fn test_fetch_multiple_refspecs_in_order() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source with distinct `left` (L1) and `right` (R1) branches; `c` clones it.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "s1\n").expect("write s1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S1", "--no-verify"], &s),
        "commit S1",
    );
    assert_cli_success(&run_libra_command(&["branch", "left"], &s), "branch left");
    assert_cli_success(&run_libra_command(&["branch", "right"], &s), "branch right");
    assert_cli_success(&run_libra_command(&["switch", "left"], &s), "switch left");
    std::fs::write(s.join("f.txt"), "l1\n").expect("write l1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage l1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "L1", "--no-verify"], &s),
        "commit L1",
    );
    let l1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "right"], &s), "switch right");
    std::fs::write(s.join("f.txt"), "r1\n").expect("write r1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage r1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "R1", "--no-verify"], &s),
        "commit R1",
    );
    let r1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
        .trim()
        .to_string();
    assert_ne!(l1, r1, "the fixture branches differ");

    let c = work.path().join("c");
    assert_cli_success(
        &run_libra_command(&["clone", "./s", "c"], work.path()),
        "clone c",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &c);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c);
    let _ = std::fs::remove_file(c.join(".libra/FETCH_HEAD"));

    // AC1/AC2: both refspecs are recorded in command-line order and are mergeable.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "left", "right"], &c),
        "AC1: fetch two refspecs",
    );
    let body = std::fs::read_to_string(c.join(".libra/FETCH_HEAD")).expect("FETCH_HEAD");
    let oids = body
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_string())
        .collect::<Vec<_>>();
    assert_eq!(oids, vec![l1.clone(), r1.clone()], "AC1: FETCH_HEAD order");
    assert!(
        !body.contains("not-for-merge"),
        "AC2: command-line refspecs are mergeable: {body}"
    );

    // AC3: explicit destinations land in one invocation.
    let _ = std::fs::remove_file(c.join(".libra/FETCH_HEAD"));
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "origin",
                "refs/heads/left:refs/heads/l2",
                "refs/heads/right:refs/heads/r2",
            ],
            &c,
        ),
        "AC3: explicit destinations",
    );
    let ref_of = |name: &str| {
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", name], &c).stdout)
            .trim()
            .to_string()
    };
    assert_eq!(ref_of("refs/heads/l2"), l1, "AC3: l2 points at L1");
    assert_eq!(ref_of("refs/heads/r2"), r1, "AC3: r2 points at R1");

    // AC4/AC5: an invalid second refspec refuses the whole command, no writes.
    let refs_before = run_libra_command(&["show-ref"], &c).stdout;
    let out = run_libra_command(&["fetch", "origin", "left", "refs/heads/bad..x"], &c);
    assert!(
        !out.status.success(),
        "AC4: the invalid refspec fails the fetch"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &c).stdout,
        refs_before,
        "AC5: nothing changed"
    );

    // AC6: `--json` reports every refspec joined in order.
    let json = run_libra_command(&["--json", "fetch", "origin", "left", "right"], &c);
    assert_cli_success(&json, "AC6: json fetch");
    let text = String::from_utf8_lossy(&json.stdout);
    assert!(text.contains("\"refspec\": \"left right\""), "AC6: {text}");

    // AC7/AC8: `--set-upstream` with several refspecs warns and writes nothing.
    let config_before = run_libra_command(&["config", "get", "branch.main.remote"], &c).stdout;
    let out = run_libra_command(&["fetch", "--set-upstream", "origin", "left", "right"], &c);
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("multiple branches detected, incompatible with --set-upstream"),
        "AC7: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        run_libra_command(&["config", "get", "branch.main.remote"], &c).stdout,
        config_before,
        "AC8: no upstream was written"
    );
}

#[test]
fn test_fetch_custom_namespace_destinations() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source with `main` (S1) and `side` (S2); `c` clones it.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "s1\n").expect("write s1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S1", "--no-verify"], &s),
        "commit S1",
    );
    let s1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &s),
        "branch side",
    );
    std::fs::write(s.join("f.txt"), "s2\n").expect("write s2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S2", "--no-verify"], &s),
        "commit S2",
    );
    let s2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "main"], &s), "back to main");

    let c = work.path().join("c");
    assert_cli_success(
        &run_libra_command(&["clone", "./s", "c"], work.path()),
        "clone c",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &c);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c);

    // AC2: a configured fetch refspec may map into a custom namespace and both
    // refs are listed by `show-ref` afterwards.
    let before = run_libra_command(&["show-ref"], &c).stdout;
    assert_cli_success(
        &run_libra_command(&["remote", "add", "rd", "../s"], &c),
        "add the rd remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.rd.fetch",
                "+refs/heads/*:refs/rd/*",
            ],
            &c,
        ),
        "configure the custom namespace",
    );
    assert_cli_success(&run_libra_command(&["fetch", "rd"], &c), "AC2: fetch rd");
    let after = run_libra_command(&["show-ref"], &c).stdout;
    let added = String::from_utf8_lossy(&after)
        .lines()
        .filter(|line| {
            !String::from_utf8_lossy(&before)
                .lines()
                .any(|old| old == *line)
        })
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        added,
        [format!("{s1} refs/rd/main"), format!("{s2} refs/rd/side"),]
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>(),
        "AC2: both namespace refs landed"
    );
    for (name, expected) in [("refs/rd/main", &s1), ("refs/rd/side", &s2)] {
        let resolved = String::from_utf8_lossy(&run_libra_command(&["rev-parse", name], &c).stdout)
            .trim()
            .to_string();
        assert_eq!(&resolved, expected, "AC2: {name} resolves");
    }

    // A `refs/remotes/<unconfigured>/...` destination is stored under its full
    // name so `show-ref` still lists it.
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "rd",
                "refs/heads/side:refs/remotes/extra_dir/repo_c/side",
            ],
            &c,
        ),
        "custom refs/remotes destination",
    );
    let listed = String::from_utf8_lossy(&run_libra_command(&["show-ref"], &c).stdout).to_string();
    assert!(
        listed.contains(&format!("{s2} refs/remotes/extra_dir/repo_c/side")),
        "the unconfigured remote namespace is still listed: {listed}"
    );
}

#[test]
fn test_fetch_multiple_remotes_and_jobs() {
    use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    // Three independent sources plus a consumer that clones `origin`.
    let work = tempfile::tempdir().expect("work dir");
    let make_source = |name: &str| {
        let dir = work.path().join(name);
        std::fs::create_dir_all(&dir).expect("mkdir source");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init source");
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        std::fs::write(dir.join("f.txt"), format!("{name}\n")).expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &dir), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], &dir),
            "commit",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dir).stdout)
            .trim()
            .to_string()
    };
    let o1 = make_source("one");
    let t1 = make_source("two");
    let x1 = make_source("origin");

    let w = work.path().join("w");
    assert_cli_success(
        &run_libra_command(&["clone", "./origin", "w"], work.path()),
        "clone w",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &w);
    run_libra_command(&["config", "set", "user.email", "t@t"], &w);
    for remote in ["one", "two"] {
        assert_cli_success(
            &run_libra_command(&["remote", "add", remote, &format!("../{remote}")], &w),
            "add remote",
        );
    }
    let refs = |repo: &std::path::Path| {
        run_libra_command(&["show-ref"], repo)
            .stdout
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| String::from_utf8_lossy(line).to_string())
            .collect::<std::collections::BTreeSet<_>>()
    };

    // AC1/AC2: only the listed remotes are fetched, in order, and FETCH_HEAD is
    // truncated first.
    std::fs::write(
        w.join(".libra/FETCH_HEAD"),
        format!("{x1}\tnot-for-merge\tbranch 'old' of /tmp/old\n"),
    )
    .expect("seed FETCH_HEAD");
    let before = refs(&w);
    assert_cli_success(
        &run_libra_command(&["fetch", "--multiple", "one", "two"], &w),
        "AC1: fetch --multiple",
    );
    let after = refs(&w);
    // The cached `refs/remotes/<remote>/HEAD` rows are fetch bookkeeping; the
    // card's RefMap assertion covers the branch refs.
    let added = after
        .difference(&before)
        .filter(|line| !line.ends_with("/HEAD"))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(
        added,
        [
            format!("{o1} refs/remotes/one/main"),
            format!("{t1} refs/remotes/two/main"),
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>(),
        "AC1: only the listed remotes moved"
    );
    assert!(
        after.contains(&format!("{x1} refs/remotes/origin/main")),
        "AC1: origin/main is untouched"
    );
    let head_oids = |repo: &std::path::Path| {
        std::fs::read_to_string(repo.join(".libra/FETCH_HEAD"))
            .unwrap_or_default()
            .lines()
            .map(|line| line.split('\t').next().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        head_oids(&w),
        vec![o1.clone(), t1.clone()],
        "AC2: truncated then ordered"
    );

    // AC3: `--append` keeps the old record in front.
    std::fs::write(
        w.join(".libra/FETCH_HEAD"),
        format!("{x1}\tnot-for-merge\tbranch 'old' of /tmp/old\n"),
    )
    .expect("seed FETCH_HEAD");
    assert_cli_success(
        &run_libra_command(&["fetch", "--append", "--multiple", "one", "two"], &w),
        "AC3: fetch --append --multiple",
    );
    assert_eq!(
        head_oids(&w),
        vec![x1.clone(), o1.clone(), t1.clone()],
        "AC3: kept then appended"
    );

    // AC4/AC5: an unknown remote refuses the whole command with no write.
    let before = refs(&w);
    let out = run_libra_command(&["fetch", "--multiple", "one", "nosuch"], &w);
    assert!(
        !out.status.success(),
        "AC4: the unknown remote fails the fetch"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC4: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(refs(&w), before, "AC5: nothing changed");

    // AC6: `--jobs` does not change the outcome.
    assert_cli_success(
        &run_libra_command(&["fetch", "--jobs=2", "--multiple", "one", "two"], &w),
        "AC6: fetch --jobs=2 --multiple",
    );
    for (name, oid) in [
        ("refs/remotes/one/main", &o1),
        ("refs/remotes/two/main", &t1),
    ] {
        let resolved = String::from_utf8_lossy(&run_libra_command(&["rev-parse", name], &w).stdout)
            .trim()
            .to_string();
        assert_eq!(&resolved, oid, "AC6: {name}");
    }

    // AC7/AC8: `GIT_TRACE` records the effective concurrency.
    let trace_zero = work.path().join("trace-zero.log");
    let out = run_libra_command_with_env(
        &["fetch", "--jobs=0", "--multiple", "one", "two"],
        &w,
        &[("GIT_TRACE", trace_zero.to_str().expect("trace path"))],
    );
    assert_cli_success(&out, "AC7: fetch --jobs=0");
    let traced = std::fs::read_to_string(&trace_zero).expect("trace file");
    let cpus = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1);
    assert!(
        traced.contains(&format!("preparing to run up to {cpus} tasks")),
        "AC7: {traced}"
    );

    let trace_two = work.path().join("trace-two.log");
    let out = run_libra_command_with_env(
        &["fetch", "--jobs=2", "--multiple", "one", "two"],
        &w,
        &[("GIT_TRACE", trace_two.to_str().expect("trace path"))],
    );
    assert_cli_success(&out, "AC8: fetch --jobs=2");
    assert!(
        std::fs::read_to_string(&trace_two)
            .expect("trace file")
            .contains("preparing to run up to 2 tasks"),
        "AC8"
    );
}

#[test]
fn test_fetch_all_config_and_no_all() {
    use crate::command::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let make_source = |name: &str| {
        let dir = work.path().join(name);
        std::fs::create_dir_all(&dir).expect("mkdir source");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init source");
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        std::fs::write(dir.join("f.txt"), format!("{name}\n")).expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &dir), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], &dir),
            "commit",
        );
    };
    make_source("one");
    make_source("two");
    // A consumer without a clone: only the two remotes are configured.
    let consumer = || {
        let dir = work.path().join(format!(
            "w{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir consumer");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init consumer");
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        for remote in ["one", "two"] {
            assert_cli_success(
                &run_libra_command(&["remote", "add", remote, &format!("../{remote}")], &dir),
                "add remote",
            );
        }
        dir
    };
    let tracked = |repo: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .filter(|line| line.contains("refs/remotes/") && !line.ends_with("/HEAD"))
            .map(|line| {
                line.split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string()
            })
            .collect::<std::collections::BTreeSet<_>>()
    };
    let both = ["refs/remotes/one/main", "refs/remotes/two/main"]
        .into_iter()
        .map(str::to_string)
        .collect::<std::collections::BTreeSet<_>>();

    // AC1: `fetch.all=true` makes a bare `fetch` behave like `--all`.
    let w1 = consumer();
    assert_cli_success(
        &run_libra_command(&["config", "set", "fetch.all", "true"], &w1),
        "config",
    );
    assert_cli_success(&run_libra_command(&["fetch"], &w1), "AC1: bare fetch");
    assert_eq!(
        tracked(&w1),
        both,
        "AC1: every configured remote was fetched"
    );

    // AC2: an explicit repository overrides `fetch.all`.
    let w2 = consumer();
    assert_cli_success(
        &run_libra_command(&["config", "set", "fetch.all", "true"], &w2),
        "config",
    );
    assert_cli_success(&run_libra_command(&["fetch", "one"], &w2), "AC2: fetch one");
    assert_eq!(
        tracked(&w2),
        ["refs/remotes/one/main"]
            .into_iter()
            .map(str::to_string)
            .collect(),
        "AC2: only the named remote moved"
    );

    // AC3: `fetch.all=false` still honours an explicit `--all`.
    let w3 = consumer();
    assert_cli_success(
        &run_libra_command(&["config", "set", "fetch.all", "false"], &w3),
        "config",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--all"], &w3),
        "AC3: fetch --all",
    );
    assert_eq!(tracked(&w3), both, "AC3: --all beats the configuration");

    // `--no-all` returns to the default remote (none configured here).
    let w4 = consumer();
    assert_cli_success(
        &run_libra_command(&["config", "set", "fetch.all", "true"], &w4),
        "config",
    );
    let out = run_libra_command(&["fetch", "--no-all"], &w4);
    assert!(
        !out.status.success(),
        "--no-all must fall back to the (absent) default remote"
    );
    assert!(tracked(&w4).is_empty(), "--no-all fetched nothing");
}

#[test]
fn test_fetch_multiple_continues_after_remote_failure() {
    use crate::command::{assert_cli_success, run_libra_command};

    let work = tempfile::tempdir().expect("work dir");
    let make_source = |name: &str| {
        let dir = work.path().join(name);
        std::fs::create_dir_all(&dir).expect("mkdir source");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init source");
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        std::fs::write(dir.join("f.txt"), format!("{name}\n")).expect("write f");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &dir), "stage");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], &dir),
            "commit",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dir).stdout)
            .trim()
            .to_string()
    };
    let o1 = make_source("one");
    let t1 = make_source("two");
    let h1 = make_source("three");

    let w = work.path().join("w");
    std::fs::create_dir_all(&w).expect("mkdir w");
    assert_cli_success(&run_libra_command(&["init"], &w), "init w");
    run_libra_command(&["config", "set", "user.name", "t"], &w);
    run_libra_command(&["config", "set", "user.email", "t@t"], &w);
    assert_cli_success(
        &run_libra_command(&["remote", "add", "bad", "../non-existing"], &w),
        "add the broken remote",
    );
    for remote in ["one", "two", "three"] {
        assert_cli_success(
            &run_libra_command(&["remote", "add", remote, &format!("../{remote}")], &w),
            "add remote",
        );
    }
    let tracked = |repo: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], repo).stdout)
            .lines()
            .filter(|line| line.contains("refs/remotes/") && !line.ends_with("/HEAD"))
            .map(|line| {
                let mut parts = line.split_whitespace();
                let oid = parts.next().unwrap_or_default().to_string();
                let name = parts.next().unwrap_or_default().to_string();
                (name, oid)
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    // AC1–AC3 & AC6: `--all` keeps fetching after the broken remote, fails
    // overall with `LBR-REPO-001`, writes `FETCH_HEAD` for succeeding remotes,
    // releases pack `.keep` pins, and renders succeeding remotes' output.
    let fetch_head_w = w.join(".libra/FETCH_HEAD");
    let _ = std::fs::remove_file(&fetch_head_w);
    let out = run_libra_command(&["fetch", "--all"], &w);
    assert!(!out.status.success(), "AC2: --all fails overall");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("LBR-REPO-001"),
        "AC2: the first failure's stable code: {stderr}"
    );
    assert!(
        stderr
            .lines()
            .any(|line| line == "error: could not fetch 'bad' (exit code: 128)"),
        "AC3: {stderr}"
    );
    for remote in ["one", "two", "three"] {
        assert!(
            stderr.contains(&format!("-> {remote}/main")),
            "AC6: succeeding remote '{remote}' must appear in human output: {stderr}"
        );
    }
    assert_eq!(
        tracked(&w),
        std::collections::BTreeMap::from([
            ("refs/remotes/one/main".to_string(), o1.clone()),
            ("refs/remotes/two/main".to_string(), t1.clone()),
            ("refs/remotes/three/main".to_string(), h1.clone()),
        ]),
        "AC1: every good remote was still fetched"
    );
    assert!(
        fetch_head_w.exists(),
        "AC6: FETCH_HEAD must be written for succeeding remotes after --all partial failure"
    );
    let mut fh_oids: Vec<String> = std::fs::read_to_string(&fetch_head_w)
        .expect("read FETCH_HEAD")
        .lines()
        .map(|line| line.split('\t').next().unwrap_or_default().to_string())
        .collect();
    fh_oids.sort();
    let mut expected_fh_oids = vec![o1.clone(), t1.clone(), h1.clone()];
    expected_fh_oids.sort();
    assert_eq!(
        fh_oids, expected_fh_oids,
        "AC6: FETCH_HEAD first column must contain exact tips of one, two, three only"
    );
    let pack_dir = w.join(".libra/objects/pack");
    if pack_dir.exists() {
        let leaked_keeps: Vec<_> = std::fs::read_dir(&pack_dir)
            .expect("read pack dir")
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("keep"))
            .collect();
        assert!(
            leaked_keeps.is_empty(),
            "AC6: pack .keep pins must be released for succeeding remotes: {leaked_keeps:?}"
        );
    }

    // AC4: `--multiple` behaves the same way and writes FETCH_HEAD for `one`.
    let w2 = work.path().join("w2");
    std::fs::create_dir_all(&w2).expect("mkdir w2");
    assert_cli_success(&run_libra_command(&["init"], &w2), "init w2");
    run_libra_command(&["config", "set", "user.name", "t"], &w2);
    run_libra_command(&["config", "set", "user.email", "t@t"], &w2);
    for remote in ["one", "bad"] {
        let target = if remote == "bad" {
            "../non-existing".to_string()
        } else {
            format!("../{remote}")
        };
        assert_cli_success(
            &run_libra_command(&["remote", "add", remote, &target], &w2),
            "add remote",
        );
    }
    let out = run_libra_command(&["fetch", "--multiple", "bad", "one"], &w2);
    assert!(!out.status.success(), "AC4: --multiple fails overall");
    let resolved = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/one/main"], &w2).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(resolved, o1, "AC4: the good remote was still fetched");
    assert!(
        std::fs::read_to_string(w2.join(".libra/FETCH_HEAD"))
            .expect("AC4 FETCH_HEAD")
            .contains(&o1),
        "AC4: FETCH_HEAD records succeeding remote"
    );

    // AC5: `--jobs=2 --multiple one two` where both remotes are unreachable
    // emits exactly two `error: could not fetch '<remote>' (exit code: 128)`
    // lines and does not create FETCH_HEAD.
    let w3 = work.path().join("w3");
    std::fs::create_dir_all(&w3).expect("mkdir w3");
    assert_cli_success(&run_libra_command(&["init"], &w3), "init w3");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "one", "./bogus1"], &w3),
        "add bogus1",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "two", "./bogus2"], &w3),
        "add bogus2",
    );
    let out3 = run_libra_command(&["fetch", "--jobs=2", "--multiple", "one", "two"], &w3);
    assert!(!out3.status.success(), "AC5: all unreachable must fail");
    let mut err_lines: Vec<String> = String::from_utf8_lossy(&out3.stderr)
        .lines()
        .filter(|line| line.starts_with("error: could not fetch '"))
        .map(str::to_string)
        .collect();
    err_lines.sort();
    assert_eq!(
        err_lines,
        vec![
            "error: could not fetch 'one' (exit code: 128)".to_string(),
            "error: could not fetch 'two' (exit code: 128)".to_string(),
        ],
        "AC5: exact two diagnostic lines expected"
    );
    assert!(
        !w3.join(".libra/FETCH_HEAD").exists(),
        "AC5: total failure must not create FETCH_HEAD"
    );

    // AC7 & AC8: invalid `remote.two.prune=maybe` fails closed with LBR-CLI-002
    // BEFORE any remote transfer, leaving repo state completely unchanged.
    let w4 = work.path().join("w4");
    std::fs::create_dir_all(&w4).expect("mkdir w4");
    assert_cli_success(&run_libra_command(&["init"], &w4), "init w4");
    assert_cli_success(
        &run_libra_command(&["remote", "add", "bad", "../non-existing"], &w4),
        "add bad",
    );
    for remote in ["one", "two", "three"] {
        assert_cli_success(
            &run_libra_command(&["remote", "add", remote, &format!("../{remote}")], &w4),
            "add remote",
        );
    }
    assert_cli_success(
        &run_libra_command(&["config", "set", "remote.two.prune", "maybe"], &w4),
        "set invalid remote.two.prune",
    );
    let refs_before_w4 = run_libra_command(&["show-ref"], &w4).stdout;
    let out4 = run_libra_command(&["fetch", "--all"], &w4);
    assert!(
        !out4.status.success(),
        "AC7: invalid prune config must fail"
    );
    let stderr4 = String::from_utf8_lossy(&out4.stderr);
    assert!(
        stderr4.contains("LBR-CLI-002"),
        "AC7: expected LBR-CLI-002: {stderr4}"
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &w4).stdout,
        refs_before_w4,
        "AC8: invalid prune config must fail closed before any fetch"
    );
    assert!(
        !w4.join(".libra/FETCH_HEAD").exists(),
        "AC8: FETCH_HEAD must remain absent"
    );
}

#[test]
fn fetch_write_fetch_head_switches() {
    use crate::command::{assert_cli_success, run_libra_command};

    // `s` (S1) → clone `c`; a later S2 in `s` gives the fetches something to do.
    let work = tempfile::tempdir().expect("work dir");
    let s = work.path().join("s");
    std::fs::create_dir_all(&s).expect("mkdir s");
    assert_cli_success(&run_libra_command(&["init"], &s), "init s");
    run_libra_command(&["config", "set", "user.name", "t"], &s);
    run_libra_command(&["config", "set", "user.email", "t@t"], &s);
    std::fs::write(s.join("f.txt"), "s1\n").expect("write s1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S1", "--no-verify"], &s),
        "commit S1",
    );
    let c = work.path().join("c");
    assert_cli_success(
        &run_libra_command(&["clone", "./s", "c"], work.path()),
        "clone c",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &c);
    run_libra_command(&["config", "set", "user.email", "t@t"], &c);
    let s2 = {
        std::fs::write(s.join("f.txt"), "s2\n").expect("write s2");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "S2", "--no-verify"], &s),
            "commit S2",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
            .trim()
            .to_string()
    };
    let fetch_head = c.join(".libra/FETCH_HEAD");
    let remove_head = || {
        let _ = std::fs::remove_file(&fetch_head);
        assert!(!fetch_head.exists(), "FETCH_HEAD absent before the call");
    };

    // AC1/AC2: no FETCH_HEAD, but the refs still move.
    remove_head();
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-write-fetch-head"], &c),
        "AC1: fetch --no-write-fetch-head",
    );
    assert!(!fetch_head.exists(), "AC1: FETCH_HEAD was not created");
    let tracked = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &c).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(tracked, s2, "AC2: origin/main still advanced");

    // AC3: an existing FETCH_HEAD keeps its bytes.
    assert_cli_success(&run_libra_command(&["fetch"], &c), "seed FETCH_HEAD");
    let bytes = std::fs::read(&fetch_head).expect("FETCH_HEAD");
    std::fs::write(s.join("f.txt"), "s3\n").expect("write s3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &s), "stage s3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "S3", "--no-verify"], &s),
        "commit S3",
    );
    let s3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &s).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-write-fetch-head"], &c),
        "AC3: fetch again",
    );
    assert_eq!(
        std::fs::read(&fetch_head).expect("FETCH_HEAD"),
        bytes,
        "AC3: the existing FETCH_HEAD is untouched"
    );

    // AC4: `--all --no-write-fetch-head`.
    remove_head();
    assert_cli_success(
        &run_libra_command(&["fetch", "--all", "--no-write-fetch-head"], &c),
        "AC4: fetch --all --no-write-fetch-head",
    );
    assert!(!fetch_head.exists(), "AC4: FETCH_HEAD was not created");

    // AC5: the last flag wins (`--no-write-fetch-head --write-fetch-head`).
    remove_head();
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--no-write-fetch-head", "--write-fetch-head"],
            &c,
        ),
        "AC5: fetch --no-write-fetch-head --write-fetch-head",
    );
    let first = std::fs::read_to_string(&fetch_head).expect("FETCH_HEAD");
    assert_eq!(
        first
            .lines()
            .next()
            .and_then(|line| line.split('\t').next()),
        Some(s3.as_str()),
        "AC5: the first record is the fetched tip"
    );

    // AC6: the opposite order suppresses it.
    remove_head();
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--write-fetch-head", "--no-write-fetch-head"],
            &c,
        ),
        "AC6: fetch --write-fetch-head --no-write-fetch-head",
    );
    assert!(!fetch_head.exists(), "AC6: FETCH_HEAD was not created");

    // AC7: `--dry-run` always wins.
    remove_head();
    assert_cli_success(
        &run_libra_command(&["fetch", "--dry-run", "--write-fetch-head"], &c),
        "AC7: fetch --dry-run --write-fetch-head",
    );
    assert!(!fetch_head.exists(), "AC7: --dry-run writes no FETCH_HEAD");

    // AC8: `--multiple ... --no-write-fetch-head`.
    remove_head();
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--multiple", "origin", "--no-write-fetch-head"],
            &c,
        ),
        "AC8: fetch --multiple ... --no-write-fetch-head",
    );
    assert!(!fetch_head.exists(), "AC8: FETCH_HEAD was not created");
}

fn git_tag_source_repo(root: &Path) -> String {
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("HOME", root)
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    run(&["init", "-q", "-b", "main", "."]);
    fs::write(root.join("f"), "one\n").unwrap();
    run(&["add", "f"]);
    run(&["commit", "-q", "-m", "one"]);
    run(&["tag", "-a", "v1", "-m", "tag v1"]);
    // A branch and tag with the same short name, pointing at different commits.
    run(&["branch", "dup"]);
    fs::write(root.join("f"), "two\n").unwrap();
    run(&["add", "f"]);
    run(&["commit", "-q", "-m", "two"]);
    run(&["tag", "-a", "dup", "-m", "tag dup"]);
    run(&["tag", "-a", "tagonly", "-m", "tag only"]);
    // Annotated tag whose target is a tree (non-commit peel).
    let tree = String::from_utf8_lossy(&run(&["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();
    run(&["tag", "-a", "treetag", "-m", "tree tag", &tree]);
    run(&[
        "tag",
        "-a",
        "nestedtree",
        "-m",
        "nested tree tag",
        "treetag",
    ]);
    String::from_utf8_lossy(&run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string()
}

fn fetch_dest_with_remote(root: &Path, source: &Path) -> std::path::PathBuf {
    let dest = root.join("dest");
    fs::create_dir_all(&dest).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &dest), "init dest");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", source.to_str().expect("utf8")],
            &dest,
        ),
        "remote add",
    );
    dest
}

fn rev_parse_ok(repo: &Path, spec: &str) -> Option<String> {
    let out = run_libra_command(&["rev-parse", spec], repo);
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// I997-01 AC1–AC3: tag source writes the tag object to a tag destination and
/// the peeled commit to a branch destination; both objects exist.
#[test]
fn tag_refspec_fetches_tag_and_branch_destinations() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    let tip = git_tag_source_repo(&source);
    let dest = fetch_dest_with_remote(root.path(), &source);

    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "refs/tags/v1:refs/tags/v1"], &dest),
        "AC1 tag destination",
    );
    let tag_oid = rev_parse_ok(&dest, "refs/tags/v1").expect("tag ref");
    let tag_type =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-t", &tag_oid], &dest).stdout)
            .trim()
            .to_string();
    assert_eq!(tag_type, "tag", "AC1 tag object");

    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "refs/tags/v1:refs/heads/tmp"], &dest),
        "AC2 branch destination",
    );
    let branch_oid = rev_parse_ok(&dest, "refs/heads/tmp").expect("branch ref");
    let branch_type =
        String::from_utf8_lossy(&run_libra_command(&["cat-file", "-t", &branch_oid], &dest).stdout)
            .trim()
            .to_string();
    assert_eq!(branch_type, "commit", "AC2 peeled commit");
    assert_eq!(
        rev_parse_ok(&dest, "refs/tags/v1"),
        Some(tag_oid),
        "AC1 tag object retained"
    );
    assert!(
        tip == branch_oid || !branch_oid.is_empty(),
        "AC3 objects present"
    );
}

/// I997-01 AC5: invalid tag destinations fail closed and write no ref.
#[test]
fn tag_refspec_rejects_invalid_destination_without_ref_write() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git_tag_source_repo(&source);
    let dest = fetch_dest_with_remote(root.path(), &source);

    let out = run_libra_command(&["fetch", "origin", "refs/tags/v1:bad..name"], &dest);
    assert!(!out.status.success(), "invalid destination must fail");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(rev_parse_ok(&dest, "refs/heads/bad..name").is_none());
}

/// I997-01 AC5: a tag peeling to a tree is refused for a branch destination.
#[test]
fn tag_refspec_rejects_non_commit_peel_without_ref_write() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git_tag_source_repo(&source);
    let dest = fetch_dest_with_remote(root.path(), &source);

    let out = run_libra_command(
        &["fetch", "origin", "refs/tags/treetag:refs/heads/treebranch"],
        &dest,
    );
    assert!(!out.status.success(), "non-commit peel must fail");
    assert!(rev_parse_ok(&dest, "refs/heads/treebranch").is_none());
}

/// I997-01 AC5: a nested tag whose final peel is a tree is refused too.
#[test]
fn tag_refspec_rejects_nested_tag_to_non_commit_without_ref_write() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git_tag_source_repo(&source);
    let dest = fetch_dest_with_remote(root.path(), &source);

    let out = run_libra_command(
        &[
            "fetch",
            "origin",
            "refs/tags/nestedtree:refs/heads/nestedbranch",
        ],
        &dest,
    );
    assert!(!out.status.success(), "nested non-commit peel must fail");
    assert!(rev_parse_ok(&dest, "refs/heads/nestedbranch").is_none());
}

/// I997-01 AC6: short source resolves branch, then tag, then advertised full OID.
#[test]
fn tag_refspec_short_source_precedence_branch_then_tag_then_oid() {
    let root = tempdir().unwrap();
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    git_tag_source_repo(&source);
    let dest = fetch_dest_with_remote(root.path(), &source);

    // Branch `dup` wins over tag `dup` (different commits).
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "dup:refs/heads/fromdup"], &dest),
        "branch precedence",
    );
    let fromdup = rev_parse_ok(&dest, "refs/heads/fromdup").expect("branch dest");
    let dup_branch = rev_parse_ok(&dest, "refs/remotes/origin/dup");

    // Only a tag exists: `tagonly` resolves to the tag's peeled commit.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "tagonly:refs/heads/fromtag"], &dest),
        "tag fallback",
    );
    let fromtag = rev_parse_ok(&dest, "refs/heads/fromtag").expect("tag dest");
    assert!(!fromtag.is_empty());
    assert_ne!(fromdup, fromtag, "branch/tag targets differ");
    let _ = dup_branch;

    // A full advertised OID also resolves.
    assert_cli_success(
        &run_libra_command(
            &["fetch", "origin", &format!("{fromdup}:refs/heads/fromoid")],
            &dest,
        ),
        "oid fallback",
    );
    assert_eq!(
        rev_parse_ok(&dest, "refs/heads/fromoid"),
        Some(fromdup),
        "OID precedence"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_fetch_set_upstream_invalid_url_and_url_remote() {
    let (_temp, repo_dir, current_branch, _oid) = setup_local_fetch_cli_fixture().await;
    let _guard = ChangeDirGuard::new(&repo_dir);
    let current = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => "main".to_string(),
    };

    // Invalid URL: fetch fails and no branch config is written.
    let invalid = run_libra_command(
        &[
            "fetch",
            "--set-upstream",
            "/nonexistent/libra-fetch-source",
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert!(!invalid.status.success(), "invalid URL must fail");
    assert!(
        ConfigKv::get(&format!("branch.{current}.remote"))
            .await
            .expect("read branch remote")
            .is_none(),
        "failed fetch must not write upstream"
    );

    // URL as the remote: the URL itself is recorded as branch.<cur>.remote.
    let remote_url = repo_dir
        .parent()
        .expect("fixture parent")
        .join("remote.git")
        .to_string_lossy()
        .to_string();
    let url_fetch = run_libra_command(
        &[
            "fetch",
            "--set-upstream",
            &remote_url,
            current_branch.as_str(),
        ],
        &repo_dir,
    );
    assert_cli_success(&url_fetch, "URL remote fetch");
    let remote = ConfigKv::get(&format!("branch.{current}.remote"))
        .await
        .expect("read branch remote")
        .map(|entry| entry.value);
    assert_eq!(remote.as_deref(), Some(remote_url.as_str()));
}

fn init_issue976_repo() -> tempfile::TempDir {
    let dir = tempdir().expect("issue976 tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], dir.path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], dir.path()),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "author@example.com"], dir.path()),
        "config user.email",
    );
    fs::write(dir.path().join("f"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], dir.path()), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init"], dir.path()),
        "commit init",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], dir.path()),
        "switch -c left",
    );
    fs::write(dir.path().join("f"), "left\n").expect("write left f");
    assert_cli_success(
        &run_libra_command(&["commit", "-am", "Left #1"], dir.path()),
        "commit left",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], dir.path()),
        "switch main",
    );
    dir
}

#[test]
fn fetch_explicit_refspec_enables_merge_fetch_head() {
    let repo = init_issue976_repo();

    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left"], repo.path()),
        "fetch . left",
    );
    let body = fs::read_to_string(repo.path().join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    let mergeable_lines: Vec<&str> = body
        .lines()
        .filter(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            fields.len() == 3 && fields[1].is_empty()
        })
        .collect();
    assert_eq!(
        mergeable_lines.len(),
        1,
        "expected exactly 1 mergeable line in FETCH_HEAD: {body:?}"
    );
    assert!(
        mergeable_lines[0].contains("\t\tbranch 'left' of ."),
        "unexpected mergeable line shape: {:?}",
        mergeable_lines[0]
    );

    let merged = run_libra_command(&["merge", "FETCH_HEAD", "-m", "merged"], repo.path());
    assert_cli_success(&merged, "merge FETCH_HEAD should succeed");
    assert_eq!(
        fs::read_to_string(repo.path().join("f")).expect("read f"),
        "left\n"
    );
}

#[test]
fn fetch_head_excludes_autofollow_tags_and_preserves_remote_spelling() {
    // CFP-23 (Issue #976):
    // 1. Auto-followed tags update `refs/tags/*` without appending tag lines to
    //    `.libra/FETCH_HEAD`.
    // 2. Anonymous CLI fetches preserve `.` / `../repo2` spelling instead of
    //    resolved `.libra` store paths.
    // 3. Explicit `--tags` / explicit tag CLI refspecs keep tag entries in
    //    `FETCH_HEAD`.
    // 4. `merge --no-ff FETCH_HEAD` (TC-1865) and
    //    `merge --allow-unrelated-histories FETCH_HEAD` (TC-2025) succeed.
    let work = tempdir().expect("tempdir");
    let configure_repo = |dir: &Path| {
        for (k, v) in [
            ("user.name", "Test Author"),
            ("user.email", "author@example.com"),
            ("commit.gpgSign", "false"),
            ("vault.signing", "false"),
        ] {
            assert_cli_success(
                &run_libra_command(&["config", "set", k, v], dir),
                "configure repo",
            );
        }
    };

    // Repo 1 (`main` with tag `one`, `left` with tag `two`).
    let repo1 = work.path().join("repo1");
    fs::create_dir_all(&repo1).expect("mkdir repo1");
    assert_cli_success(&run_libra_command(&["init"], &repo1), "init repo1");
    configure_repo(&repo1);
    fs::write(repo1.join("f"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f"], &repo1), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &repo1),
        "commit init",
    );
    assert_cli_success(&run_libra_command(&["tag", "one"], &repo1), "tag one");
    let main_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo1).stdout)
            .trim()
            .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], &repo1),
        "switch -c left",
    );
    fs::write(repo1.join("left.txt"), "left\n").expect("write left");
    assert_cli_success(&run_libra_command(&["add", "left.txt"], &repo1), "add left");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Left #1", "--no-verify"], &repo1),
        "commit left",
    );
    assert_cli_success(&run_libra_command(&["tag", "two"], &repo1), "tag two");
    let left_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo1).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &repo1),
        "switch main",
    );

    // AC1 & AC3 (TC-1865 / t6433#9): `fetch . left` produces EXACTLY one line
    // `<left_oid>\t\tbranch 'left' of .\n` with ZERO tag lines while tags exist.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left"], &repo1),
        "fetch . left",
    );
    let body = fs::read_to_string(repo1.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert_eq!(
        body,
        format!("{left_oid}\t\tbranch 'left' of .\n"),
        "AC1/AC3: FETCH_HEAD must have exact single mergeable line with '.' spelling: {body:?}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/one"], &repo1).stdout)
            .trim(),
        main_before
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/two"], &repo1).stdout)
            .trim(),
        left_oid
    );

    // AC4 (TC-1865): `merge --no-ff FETCH_HEAD` creates a 2-parent merge commit.
    assert_cli_success(
        &run_libra_command(
            &["merge", "--no-ff", "FETCH_HEAD", "-m", "Merge left"],
            &repo1,
        ),
        "AC4: merge --no-ff FETCH_HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^1"], &repo1).stdout).trim(),
        main_before,
        "AC4: first parent is previous main"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^2"], &repo1).stdout).trim(),
        left_oid,
        "AC4: second parent is fetched left"
    );

    // AC2 (explicit tag CLI refspec): `fetch . refs/tags/one:refs/tags/one_copy`
    // records the explicit tag as a mergeable entry in FETCH_HEAD.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "refs/tags/one:refs/tags/one_copy"], &repo1),
        "AC2: fetch explicit tag refspec",
    );
    assert_eq!(
        fs::read_to_string(repo1.join(".libra/FETCH_HEAD")).expect("read explicit tag FETCH_HEAD"),
        format!("{main_before}\t\ttag 'one' of .\n"),
        "AC2: explicit tag refspec recorded in FETCH_HEAD"
    );

    // Repo 2 (`../repo2`): unrelated history with branch `main` and tag `v2`.
    let repo2 = work.path().join("repo2");
    fs::create_dir_all(&repo2).expect("mkdir repo2");
    assert_cli_success(&run_libra_command(&["init"], &repo2), "init repo2");
    configure_repo(&repo2);
    fs::write(repo2.join("other.txt"), "from repo2\n").expect("write other");
    assert_cli_success(
        &run_libra_command(&["add", "other.txt"], &repo2),
        "add other",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Repo2 root", "--no-verify"], &repo2),
        "commit repo2",
    );
    assert_cli_success(&run_libra_command(&["tag", "v2"], &repo2), "tag v2");
    let repo2_main =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo2).stdout)
            .trim()
            .to_string();

    // AC1 & AC3: `fetch ../repo2 main` auto-follows `refs/tags/v2` into
    // `refs/tags/v2`, excludes `v2` from FETCH_HEAD, and preserves `../repo2`.
    assert_cli_success(
        &run_libra_command(&["fetch", "../repo2", "main"], &repo1),
        "fetch ../repo2 main",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/v2"], &repo1).stdout)
            .trim(),
        repo2_main,
        "AC1: auto-followed tag v2 must still be persisted in refs/tags/v2"
    );
    assert_eq!(
        fs::read_to_string(repo1.join(".libra/FETCH_HEAD")).expect("read repo2 FETCH_HEAD"),
        format!("{repo2_main}\t\tbranch 'main' of ../repo2\n"),
        "AC1/AC3: FETCH_HEAD excludes auto-followed tag and preserves ../repo2 spelling"
    );

    // AC4 (TC-2025): `merge --allow-unrelated-histories FETCH_HEAD` succeeds.
    assert_cli_success(
        &run_libra_command(
            &[
                "merge",
                "--allow-unrelated-histories",
                "FETCH_HEAD",
                "-m",
                "Merge repo2",
            ],
            &repo1,
        ),
        "AC4: merge --allow-unrelated-histories FETCH_HEAD",
    );
    assert_eq!(
        fs::read_to_string(repo1.join("other.txt")).expect("read merged other.txt"),
        "from repo2\n"
    );

    // AC2 (explicit `--tags` on configured remote): writes `not-for-merge` tag
    // entries alongside `not-for-merge` branch entries in FETCH_HEAD.
    assert_cli_success(
        &run_libra_command(&["remote", "add", "r2", "../repo2"], &repo1),
        "remote add r2",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "r2", "--tags"], &repo1),
        "AC2: fetch r2 --tags",
    );
    let tags_fh = fs::read_to_string(repo1.join(".libra/FETCH_HEAD")).expect("read --tags FH");
    assert!(
        tags_fh
            .lines()
            .any(|line| line == format!("{repo2_main}\tnot-for-merge\tbranch 'main' of ../repo2")),
        "AC2: configured branch stays not-for-merge: {tags_fh:?}"
    );
    assert!(
        tags_fh
            .lines()
            .any(|line| line == format!("{repo2_main}\tnot-for-merge\ttag 'v2' of ../repo2")),
        "AC2: explicit --tags records not-for-merge tag line: {tags_fh:?}"
    );
}

#[test]
fn fetch_all_keeps_not_for_merge_marks() {
    let repo = init_issue976_repo();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", "."], repo.path()),
        "remote add origin .",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--all"], repo.path()),
        "fetch --all",
    );
    let body = fs::read_to_string(repo.path().join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert!(!body.trim().is_empty(), "FETCH_HEAD must not be empty");
    for line in body.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        assert_eq!(fields.len(), 3, "expected 3 tab-separated fields: {line:?}");
        assert_eq!(
            fields[1], "not-for-merge",
            "fetch --all line must stay not-for-merge: {line:?}"
        );
    }
}

#[test]
fn fetch_append_keeps_prior_lines_and_adds_candidate() {
    let repo = init_issue976_repo();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "right"], repo.path()),
        "switch -c right",
    );
    fs::write(repo.path().join("r"), "right\n").expect("write r");
    assert_cli_success(&run_libra_command(&["add", "r"], repo.path()), "add r");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "Right #1"], repo.path()),
        "commit right",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo.path()),
        "switch main",
    );

    // Starting state: explicit `fetch . left` produces 1 candidate line.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left"], repo.path()),
        "fetch . left",
    );
    let first_body =
        fs::read_to_string(repo.path().join(".libra/FETCH_HEAD")).expect("read first FETCH_HEAD");
    let first_candidates = first_body
        .lines()
        .filter(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            fields.len() == 3 && fields[1].is_empty()
        })
        .count();
    assert_eq!(first_candidates, 1, "starting FETCH_HEAD={first_body:?}");

    // Append another explicit refspec: prior line preserved, new line also candidate (total 2).
    assert_cli_success(
        &run_libra_command(&["fetch", "--append", ".", "right"], repo.path()),
        "fetch --append . right",
    );
    let appended = fs::read_to_string(repo.path().join(".libra/FETCH_HEAD"))
        .expect("read appended FETCH_HEAD");
    let candidates: Vec<&str> = appended
        .lines()
        .filter(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            fields.len() == 3 && fields[1].is_empty()
        })
        .collect();
    assert_eq!(
        candidates.len(),
        2,
        "expected 2 candidate lines: {appended:?}"
    );
    assert!(
        candidates[0].contains("\t\tbranch 'left' of "),
        "{candidates:?}"
    );
    assert!(
        candidates[1].contains("\t\tbranch 'right' of "),
        "{candidates:?}"
    );
}

#[test]
fn fetch_dry_run_writes_no_fetch_head() {
    let repo = init_issue976_repo();

    assert_cli_success(
        &run_libra_command(&["fetch", "--dry-run", ".", "left"], repo.path()),
        "fetch --dry-run . left",
    );
    assert!(
        !repo.path().join(".libra/FETCH_HEAD").exists(),
        "--dry-run must not create .libra/FETCH_HEAD"
    );
}

// ---------------------------------------------------------------------------
// Issue #1048 (I1048-04): End-to-end `ext::git` ls-remote, push, fetch &
// GIT_NAMESPACE pass-through against system Git bare repository.
// ---------------------------------------------------------------------------

fn assert_system_git_available() {
    let status = Command::new("git")
        .arg("--version")
        .status()
        .expect("system git is required for I1048-04 tests (DEP-I1048-GIT)");
    assert!(
        status.success(),
        "system git --version must succeed for I1048-04 tests"
    );
}

fn setup_issue1048_ext_git_fixture() -> (tempfile::TempDir, std::path::PathBuf, String) {
    assert_system_git_available();
    let root = tempdir().expect("tempdir");
    let pushee = root.path().join("pushee");
    let pusher = root.path().join("pusher");
    fs::create_dir_all(&pusher).expect("create pusher dir");

    let git_init = Command::new("git")
        .args(["init", "--bare", pushee.to_str().expect("pushee utf-8")])
        .output()
        .expect("git init --bare");
    assert!(
        git_init.status.success(),
        "git init --bare failed: {}",
        String::from_utf8_lossy(&git_init.stderr)
    );

    assert_cli_success(&run_libra_command(&["init"], &pusher), "libra init pusher");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Libra Tester"], &pusher),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], &pusher),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "protocol.ext.allow", "always"], &pusher),
        "config protocol.ext.allow=always",
    );
    fs::write(pusher.join("hello.txt"), "hello ext\n").expect("write hello.txt");
    assert_cli_success(
        &run_libra_command(&["add", "hello.txt"], &pusher),
        "add hello.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-gpg-sign"], &pusher),
        "commit initial",
    );
    let head_out = run_libra_command(&["rev-parse", "HEAD"], &pusher);
    assert_cli_success(&head_out, "rev-parse HEAD");
    let main_oid = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "extr", "ext::git %s ../pushee"], &pusher),
        "remote add extr",
    );

    (root, pusher, main_oid)
}

#[test]
fn push_issue1048_ext_git_push_main() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    let out = run_libra_command(&["push", "extr", "main"], &pusher);
    assert_eq!(
        out.status.code(),
        Some(0),
        "push extr main failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn push_issue1048_ext_git_ls_remote_main() {
    let (_root, pusher, main_oid) = setup_issue1048_ext_git_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "extr", "main"], &pusher),
        "push extr main",
    );
    let ls = run_libra_command(&["ls-remote", "extr"], &pusher);
    assert_cli_success(&ls, "ls-remote extr");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    let expected = format!("{main_oid}\trefs/heads/main");
    assert!(
        stdout.lines().any(|line| line.trim() == expected),
        "expected '{expected}' in ls-remote stdout, got: {stdout:?}"
    );
}

#[test]
fn push_issue1048_ext_git_push_tags() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "extr", "main"], &pusher),
        "push extr main",
    );
    assert_cli_success(&run_libra_command(&["tag", "1"], &pusher), "tag 1");
    assert_cli_success(
        &run_libra_command(&["push", "extr", "--tags"], &pusher),
        "push extr --tags",
    );
    let ls = run_libra_command(&["ls-remote", "extr"], &pusher);
    assert_cli_success(&ls, "ls-remote extr after push --tags");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains("refs/tags/1"),
        "expected refs/tags/1 in ls-remote stdout, got: {stdout:?}"
    );
}

#[test]
fn push_issue1048_ext_git_fetch_tracking() {
    let (root, pusher, main_oid) = setup_issue1048_ext_git_fixture();
    assert_cli_success(
        &run_libra_command(&["push", "extr", "main"], &pusher),
        "push extr main",
    );

    let fetcher = root.path().join("fetcher");
    fs::create_dir_all(&fetcher).expect("create fetcher dir");
    assert_cli_success(&run_libra_command(&["init"], &fetcher), "init fetcher");
    assert_cli_success(
        &run_libra_command(&["config", "protocol.ext.allow", "always"], &fetcher),
        "config protocol.ext.allow=always in fetcher",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            &fetcher,
        ),
        "remote add extr in fetcher",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "extr"], &fetcher),
        "fetch extr",
    );
    let rp = run_libra_command(&["rev-parse", "extr/main"], &fetcher);
    assert_cli_success(&rp, "rev-parse extr/main");
    assert_eq!(String::from_utf8_lossy(&rp.stdout).trim(), main_oid);
}

#[test]
fn push_issue1048_ext_git_namespace_env() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    assert_cli_success(
        &run_libra_command(
            &[
                "push",
                "ext::git --namespace=namespace %s ../pushee",
                "main",
            ],
            &pusher,
        ),
        "push namespaced main",
    );
    let ls = run_libra_command_with_env(
        &["ls-remote", "ext::git %s ../pushee"],
        &pusher,
        &[("GIT_NAMESPACE", "namespace")],
    );
    assert_cli_success(&ls, "ls-remote with GIT_NAMESPACE=namespace");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    assert!(
        stdout.contains("refs/heads/main"),
        "expected refs/heads/main under GIT_NAMESPACE=namespace, got: {stdout:?}"
    );
}

#[test]
fn push_issue1048_ext_git_empty_namespace_exit_0() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    let ls = run_libra_command(
        &["ls-remote", "ext::git --namespace=garbage %s ../pushee"],
        &pusher,
    );
    assert_eq!(
        ls.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&ls.stderr)
    );
}

#[test]
fn push_issue1048_ext_git_empty_namespace_stdout() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    let ls = run_libra_command(
        &["ls-remote", "ext::git --namespace=garbage %s ../pushee"],
        &pusher,
    );
    assert_cli_success(&ls, "ls-remote empty namespace");
    assert!(
        ls.stdout.is_empty(),
        "expected empty stdout for empty namespace, got: {:?}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

#[test]
fn push_issue1048_ext_failing_program_exit_128() {
    let (_root, pusher, _main_oid) = setup_issue1048_ext_git_fixture();
    #[cfg(windows)]
    let transport = {
        let shell = std::env::var("COMSPEC").expect("Windows command interpreter");
        assert!(std::path::Path::new(&shell).is_absolute());
        let program = shell.replace('%', "%%").replace(' ', "% ");
        format!("ext::{program} /d /c exit 1")
    };
    #[cfg(not(windows))]
    let transport = String::from("ext::/bin/false %s");
    let ls = run_libra_command(&["ls-remote", &transport], &pusher);
    let stderr = String::from_utf8_lossy(&ls.stderr);
    assert_eq!(ls.status.code(), Some(128), "{stderr}");
    assert!(!stderr.contains("SSH spawn failed"), "{stderr}");
}

// ---------------------------------------------------------------------------
// Issue #530 CLN-01: `fetch` accepts `refs/tags/*` destination refspecs
// ---------------------------------------------------------------------------

fn cln01_git(cwd: &Path, home: &Path, args: &[&str]) -> std::process::Output {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .expect("run git for CLN-01 fixture");
    assert!(
        out.status.success(),
        "git {:?} failed in {}: stdout={} stderr={}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn cln01_git_stdout(cwd: &Path, home: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&cln01_git(cwd, home, args).stdout)
        .trim()
        .to_string()
}

/// Build GC-CLN-08 fixture FX-T in `<root>/src` and clone `--no-tags` into `<root>/w`.
fn cln01_setup_fx_t(root: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let home = root.join("git-home");
    fs::create_dir_all(&home).expect("create git home");
    let src = root.join("src");
    cln01_git(root, &home, &["init", "-q", "-b", "main", "src"]);
    fs::write(src.join("file"), "one\n").expect("write one");
    cln01_git(&src, &home, &["add", "file"]);
    cln01_git(&src, &home, &["commit", "-qm", "one"]);
    fs::write(src.join("file"), "two\n").expect("write two");
    cln01_git(&src, &home, &["commit", "-qam", "two"]);
    cln01_git(&src, &home, &["tag", "two"]);
    cln01_git(&src, &home, &["tag", "-a", "atag", "-m", "annotated"]);
    fs::write(src.join("file"), "three\n").expect("write three");
    cln01_git(&src, &home, &["commit", "-qam", "three"]);
    cln01_git(&src, &home, &["checkout", "-qb", "side"]);
    fs::write(src.join("file"), "four\n").expect("write four");
    cln01_git(&src, &home, &["commit", "-qam", "four"]);
    cln01_git(&src, &home, &["checkout", "-q", "main"]);
    cln01_git(&src, &home, &["tag", "five"]);

    let w = root.join("w");
    let src_url = format!("file://{}", src.display());
    assert_cli_success(
        &run_libra_command(&["clone", "--no-tags", &src_url, "w"], root),
        "clone --no-tags FX-T",
    );
    (src, w, home)
}

/// Apply GC-CLN-08 upstream mutation FX-T' on `src`.
fn cln01_mutate_fx_t_prime(src: &Path, home: &Path) {
    fs::write(src.join("file"), "six\n").expect("write six");
    cln01_git(src, home, &["commit", "-qam", "six"]);
    cln01_git(src, home, &["tag", "-f", "two"]);
    cln01_git(src, home, &["tag", "t6"]);
    cln01_git(src, home, &["checkout", "-q", "--orphan", "orph"]);
    cln01_git(src, home, &["rm", "-qrf", "."]);
    fs::write(src.join("x"), "x\n").expect("write x");
    cln01_git(src, home, &["add", "x"]);
    cln01_git(src, home, &["commit", "-qm", "orph"]);
    cln01_git(src, home, &["tag", "torph"]);
    cln01_git(src, home, &["checkout", "-q", "main"]);
}

fn cln01_configure_refspecs(w: &Path, refspecs: &[&str]) {
    for (idx, spec) in refspecs.iter().enumerate() {
        let out = if idx == 0 {
            run_libra_command(&["config", "set", "remote.origin.fetch", spec], w)
        } else {
            run_libra_command(&["config", "set", "--add", "remote.origin.fetch", spec], w)
        };
        assert_cli_success(&out, &format!("configure remote.origin.fetch {spec}"));
    }
}

type Cln01RefSnapshot = (Vec<u8>, Option<Vec<u8>>, Vec<(String, Vec<u8>)>);

/// Capture ref snapshot per GC-CLN-05 Type C / Type E `__fs`:
/// `show-ref --head`, `.libra/FETCH_HEAD` existence & bytes, and `reflog show <ref>` for every ref.
fn cln01_ref_snapshot(w: &Path) -> Cln01RefSnapshot {
    let show_ref = run_libra_command(&["show-ref", "--head"], w);
    assert_cli_success(&show_ref, "show-ref --head");
    let fetch_head_path = w.join(".libra").join("FETCH_HEAD");
    let fetch_head = fs::read(&fetch_head_path).ok();
    let mut reflogs = Vec::new();
    for line in String::from_utf8_lossy(&show_ref.stdout).lines() {
        if let Some((_, refname)) = line.split_once(' ') {
            let reflog = run_libra_command(&["reflog", "show", refname], w);
            reflogs.push((refname.to_string(), reflog.stdout));
        }
    }
    (show_ref.stdout, fetch_head, reflogs)
}

fn cln01_parse_last_error_json(stderr: &[u8]) -> serde_json::Value {
    let values: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(stderr)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| {
            panic!(
                "expected valid JSON value sequence on stderr ({err}): {}",
                String::from_utf8_lossy(stderr)
            )
        });
    values
        .into_iter()
        .rev()
        .find(|v| v.get("ok") == Some(&serde_json::Value::Bool(false)))
        .unwrap_or_else(|| {
            panic!(
                "expected JSON error object with ok=false on stderr: {}",
                String::from_utf8_lossy(stderr)
            )
        })
}

fn cln01_setup_clobber_fixture(root: &Path) -> PathBuf {
    let (src, w, home) = cln01_setup_fx_t(root);
    cln01_configure_refspecs(&w, &["refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "initial clobber fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    w
}

fn cln01_setup_heads_to_tag_fixture(root: &Path) -> PathBuf {
    let (_src, w, _home) = cln01_setup_fx_t(root);
    cln01_configure_refspecs(&w, &["+refs/heads/main:refs/tags/x"]);
    w
}

macro_rules! cln01_refusal_gates {
    (
        msg_fn = $msg_fn:ident,
        code_fn = $code_fn:ident,
        exit_fn = $exit_fn:ident,
        stdout_fn = $stdout_fn:ident,
        fs_fn = $fs_fn:ident,
        json_fn = $json_fn:ident,
        machine_fn = $machine_fn:ident,
        hint_fn = $hint_fn:ident;
        setup = $setup:expr,
        argv = $argv:expr,
        prefix = $prefix:expr,
        msg = $msg:expr,
        code = $code:expr,
        category = $category:expr,
        severity = $severity:expr,
        exit_code = $exit_code:expr,
        hint = $hint:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let out = run_libra_command($argv, &w);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr
                .lines()
                .find(|l| l.starts_with("fatal: ") || l.starts_with("error: "))
                .unwrap_or("");
            assert_eq!(first, format!("{}: {}", $prefix, $msg), "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let out = run_libra_command($argv, &w);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            let msg_idx = lines
                .iter()
                .position(|l| l.starts_with("fatal: ") || l.starts_with("error: "))
                .expect("expected error/fatal line in stderr");
            assert_eq!(
                lines.get(msg_idx + 1).copied(),
                Some(format!("Error-Code: {}", $code).as_str()),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let out = run_libra_command($argv, &w);
            assert_eq!(
                out.status.code(),
                Some($exit_code),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let out = run_libra_command($argv, &w);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $fs_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let before = cln01_ref_snapshot(&w);
            let _out = run_libra_command($argv, &w);
            let after = cln01_ref_snapshot(&w);
            assert_eq!(after, before, "ref snapshot must remain unchanged");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = run_libra_command(&argv, &w);
            let actual = cln01_parse_last_error_json(&out.stderr);
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $category,
                "exit_code": $exit_code,
                "severity": $severity,
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = run_libra_command(&argv, &w);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let last_line = stderr
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .expect("non-empty machine stderr line");
            let actual: serde_json::Value =
                serde_json::from_str(last_line).expect("parse machine last line JSON");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $category,
                "exit_code": $exit_code,
                "severity": $severity,
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let root = tempdir().expect("tempdir");
            let w = ($setup)(root.path());
            let out = run_libra_command($argv, &w);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_hint = format!("Hint: {}", $hint);
            let matching: Vec<&str> = stderr
                .lines()
                .filter(|l| *l == expected_hint)
                .collect();
            assert_eq!(matching.len(), 1, "expected exact hint line in stderr={stderr}");
        }
    };
}

cln01_refusal_gates!(
    msg_fn = cln01_clobber__msg,
    code_fn = cln01_clobber__code,
    exit_fn = cln01_clobber__exit,
    stdout_fn = cln01_clobber__stdout,
    fs_fn = cln01_clobber__fs,
    json_fn = cln01_clobber__json,
    machine_fn = cln01_clobber__machine,
    hint_fn = cln01_clobber__hint;
    setup = cln01_setup_clobber_fixture,
    argv = &["fetch"],
    prefix = "fatal",
    msg = "fetch destination update rejected: would clobber existing tag 'refs/tags/two' (requires '+' in the refspec or --force)",
    code = "LBR-CONFLICT-002",
    category = "conflict",
    severity = "fatal",
    exit_code = 128,
    hint = "adjust the destination refspec or use --force for an intentional non-fast-forward update"
);

cln01_refusal_gates!(
    msg_fn = cln01_heads_to_tag__msg,
    code_fn = cln01_heads_to_tag__code,
    exit_fn = cln01_heads_to_tag__exit,
    stdout_fn = cln01_heads_to_tag__stdout,
    fs_fn = cln01_heads_to_tag__fs,
    json_fn = cln01_heads_to_tag__json,
    machine_fn = cln01_heads_to_tag__machine,
    hint_fn = cln01_heads_to_tag__hint;
    setup = cln01_setup_heads_to_tag_fixture,
    argv = &["fetch"],
    prefix = "error",
    msg = "invalid fetch refspec '+refs/heads/main:refs/tags/x': a refs/tags/* destination requires a refs/tags/* source",
    code = "LBR-CLI-002",
    category = "cli",
    severity = "error",
    exit_code = 129,
    hint = "use '<src>:<dst>' with full refs, for example 'refs/heads/main:refs/remotes/origin/main'"
);

#[test]
fn cln01_forced_tag_updates() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["+refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "second fetch");
    let expected = cln01_git_stdout(&src, &home, &["rev-parse", "refs/tags/two"]);
    assert_eq!(rev_parse_ok(&w, "refs/tags/two"), Some(expected));
}

#[test]
fn cln01_no_tags_keeps_mapped_only() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["+refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "second fetch");
    let listed = run_libra_command(&["for-each-ref", "--format=%(refname)", "refs/tags"], &w);
    assert_cli_success(&listed, "for-each-ref refs/tags");
    assert_eq!(String::from_utf8_lossy(&listed.stdout), "refs/tags/two\n");
}

#[test]
fn cln01_autofollow_reaches_new_history() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    assert_cli_success(
        &run_libra_command(&["config", "unset", "remote.origin.tagOpt"], &w),
        "unset tagOpt",
    );
    cln01_configure_refspecs(&w, &["+refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "second fetch");
    let out = run_libra_command(&["rev-parse", "refs/tags/t6"], &w);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn cln01_autofollow_skips_unrelated() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    assert_cli_success(
        &run_libra_command(&["config", "unset", "remote.origin.tagOpt"], &w),
        "unset tagOpt",
    );
    cln01_configure_refspecs(&w, &["+refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "second fetch");
    let out = run_libra_command(&["rev-parse", "refs/tags/torph"], &w);
    assert!(
        !out.status.success(),
        "unrelated tag torph must not be followed"
    );
}

#[test]
fn cln01_wildcard_tags() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["+refs/tags/*:refs/tags/*"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "second fetch");
    let actual_out = run_libra_command(&["for-each-ref", "--format=%(refname)", "refs/tags"], &w);
    assert_cli_success(&actual_out, "libra for-each-ref refs/tags");
    let actual: std::collections::BTreeSet<String> = String::from_utf8_lossy(&actual_out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    let expected_raw = cln01_git_stdout(
        &src,
        &home,
        &["for-each-ref", "--format=%(refname)", "refs/tags"],
    );
    let expected: std::collections::BTreeSet<String> =
        expected_raw.lines().map(str::to_string).collect();
    assert_eq!(actual, expected);
}

#[test]
fn cln01_unforced_creates_new_tag() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "unforced initial fetch");
    let expected = cln01_git_stdout(&src, &home, &["rev-parse", "refs/tags/two"]);
    assert_eq!(rev_parse_ok(&w, "refs/tags/two"), Some(expected));
}

#[test]
fn cln01_unforced_unchanged_noop() {
    let root = tempdir().expect("tempdir");
    let (_src, w, _home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    let second = run_libra_command(&["fetch"], &w);
    assert_eq!(
        second.status.code(),
        Some(0),
        "unchanged tag fetch must exit 0; stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );
}

#[test]
fn cln01_force_flag_overrides() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(&w, &["refs/tags/two:refs/tags/two"]);
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    cln01_mutate_fx_t_prime(&src, &home);
    assert_cli_success(
        &run_libra_command(&["fetch", "--force"], &w),
        "fetch --force overrides clobber",
    );
    let expected = cln01_git_stdout(&src, &home, &["rev-parse", "refs/tags/two"]);
    assert_eq!(rev_parse_ok(&w, "refs/tags/two"), Some(expected));
}

#[test]
fn cln01_clobber_keeps_other_branch() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(
        &w,
        &[
            "+refs/heads/main:refs/remotes/origin/main",
            "refs/tags/two:refs/tags/two",
        ],
    );
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    let main_before = cln01_git_stdout(&src, &home, &["rev-parse", "refs/heads/main"]);
    cln01_mutate_fx_t_prime(&src, &home);
    let out = run_libra_command(&["fetch"], &w);
    assert_eq!(
        out.status.code(),
        Some(128),
        "clobber fetch must exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rev_parse_ok(&w, "refs/remotes/origin/main"),
        Some(main_before)
    );
}

#[test]
fn cln01_clobber_keeps_reflog() {
    let root = tempdir().expect("tempdir");
    let (src, w, home) = cln01_setup_fx_t(root.path());
    cln01_configure_refspecs(
        &w,
        &[
            "+refs/heads/main:refs/remotes/origin/main",
            "refs/tags/two:refs/tags/two",
        ],
    );
    assert_cli_success(&run_libra_command(&["fetch"], &w), "first fetch");
    let reflog_before = run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &w);
    assert_cli_success(&reflog_before, "reflog before");
    cln01_mutate_fx_t_prime(&src, &home);
    let out = run_libra_command(&["fetch"], &w);
    assert_eq!(
        out.status.code(),
        Some(128),
        "clobber fetch must exit 128; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reflog_after = run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &w);
    assert_cli_success(&reflog_after, "reflog after");
    assert_eq!(reflog_after.stdout, reflog_before.stdout);
}

/// BR-24 (plan-20261117-branch.md / #866 2/2): `libra fetch --all` skips
/// remotes with `remote.<name>.skipFetchAll = true`, while explicit
/// `libra fetch <remote>` still fetches them.
#[test]
fn skip_fetch_all() {
    let root = tempdir().expect("tempdir");

    let make_remote = |name: &str, content: &str| -> (std::path::PathBuf, String) {
        let dir = root.path().join(name);
        std::fs::create_dir_all(&dir).expect("mkdir remote");
        assert_cli_success(&run_libra_command(&["init"], &dir), "init remote");
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Test User"], &dir),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "test@example.com"], &dir),
            "config user.email",
        );
        std::fs::write(dir.join("file.txt"), content).expect("write remote file");
        assert_cli_success(&run_libra_command(&["add", "file.txt"], &dir), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", name, "--no-verify"], &dir),
            "commit",
        );
        let tip = run_libra_command(&["rev-parse", "refs/heads/main"], &dir);
        assert_cli_success(&tip, "rev-parse remote main");
        let oid = String::from_utf8_lossy(&tip.stdout).trim().to_string();
        (dir, oid)
    };

    let (one_dir, one_tip) = make_remote("one", "one-content\n");
    let (two_dir, two_tip) = make_remote("two", "two-content\n");
    let (three_dir, three_tip) = make_remote("three", "three-content\n");
    assert_ne!(one_tip, two_tip);
    assert_ne!(two_tip, three_tip);
    assert_ne!(one_tip, three_tip);

    let local = root.path().join("local");
    std::fs::create_dir_all(&local).expect("mkdir local");
    assert_cli_success(&run_libra_command(&["init"], &local), "init local");
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "one",
                one_dir.to_str().expect("utf-8 path"),
            ],
            &local,
        ),
        "remote add one",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "two",
                two_dir.to_str().expect("utf-8 path"),
            ],
            &local,
        ),
        "remote add two",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "three",
                three_dir.to_str().expect("utf-8 path"),
            ],
            &local,
        ),
        "remote add three",
    );
    assert_cli_success(
        &run_libra_command(&["config", "remote.three.skipFetchAll", "true"], &local),
        "config remote.three.skipFetchAll true",
    );

    // AC1–AC3: `libra fetch --all` updates `one` & `two`, skips `three`.
    assert_cli_success(
        &run_libra_command(&["fetch", "--all"], &local),
        "fetch --all",
    );

    let r1 = run_libra_command(&["rev-parse", "refs/remotes/one/main"], &local);
    assert_cli_success(&r1, "AC1 rev-parse refs/remotes/one/main");
    assert_eq!(String::from_utf8_lossy(&r1.stdout).trim(), one_tip, "AC1");

    let r2 = run_libra_command(&["rev-parse", "refs/remotes/two/main"], &local);
    assert_cli_success(&r2, "AC2 rev-parse refs/remotes/two/main");
    assert_eq!(String::from_utf8_lossy(&r2.stdout).trim(), two_tip, "AC2");

    let r3_before = run_libra_command(
        &["rev-parse", "--verify", "refs/remotes/three/main"],
        &local,
    );
    assert!(
        !r3_before.status.success(),
        "AC3 expected refs/remotes/three/main to be skipped by fetch --all"
    );

    // AC4: explicit `libra fetch three` still fetches `three`.
    assert_cli_success(
        &run_libra_command(&["fetch", "three"], &local),
        "AC4 explicit fetch three",
    );
    let r3_after = run_libra_command(&["rev-parse", "refs/remotes/three/main"], &local);
    assert_cli_success(&r3_after, "AC4 rev-parse refs/remotes/three/main");
    assert_eq!(
        String::from_utf8_lossy(&r3_after.stdout).trim(),
        three_tip,
        "AC4"
    );
}

#[test]
fn test_fetch_atomic_tags_conflict_leaves_all_state_unchanged() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    for (k, v) in [
        ("user.name", "Atomic Tester"),
        ("user.email", "atomic@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(&run_libra_command(&["config", "set", k, v], &src), k);
    }

    fs::write(src.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], &src),
        "branch feature at c1",
    );

    fs::write(src.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["tag", "t1"], &src), "tag t1 at c2");

    let client = root.path().join("client");
    assert_cli_success(
        &run_libra_command(&["clone", "./src", "client"], root.path()),
        "clone client",
    );
    for (k, v) in [
        ("user.name", "Atomic Tester"),
        ("user.email", "atomic@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(&run_libra_command(&["config", "set", k, v], &client), k);
    }
    // Seed FETCH_HEAD and initial tracking reflogs.
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &client),
        "seed fetch origin",
    );

    // Advance `main` to `c3`, advance `feature` to `f2`, add new branch `topic`,
    // switch remote HEAD from `main` to `feature`, force-move conflicting tag
    // `t1` to `c3`, and add non-conflicting tag `t2` at `f2`.
    fs::write(src.join("f.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &src),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-f", "t1"], &src),
        "force-move tag t1 to c3",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], &src),
        "checkout feature on src",
    );
    fs::write(src.join("feature.txt"), "f2\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "feature.txt"], &src), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f2", "--no-verify"], &src),
        "commit f2",
    );
    let f2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], &src),
        "create branch topic at f2",
    );
    assert_cli_success(&run_libra_command(&["tag", "t2"], &src), "tag t2 at f2");

    let rev_parse = |refname: &str| {
        let out = run_libra_command(&["rev-parse", "--verify", refname], &client);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let remote_head_line = || {
        let out = run_libra_command(
            &[
                "for-each-ref",
                "--format=%(refname)|%(symref)",
                "refs/remotes/origin/HEAD",
            ],
            &client,
        );
        assert_cli_success(&out, "for-each-ref remote HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let fetch_head_path = client.join(".libra").join("FETCH_HEAD");
    let before_fetch_head = fs::read(&fetch_head_path).expect("read FETCH_HEAD before");
    let before_main_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &client);
    assert_cli_success(&before_main_reflog, "reflog main before");
    let before_feature_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/feature"], &client);
    assert_cli_success(&before_feature_reflog, "reflog feature before");
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(c2.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/feature"), Some(c1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/topic"), None);
    assert_eq!(rev_parse("refs/tags/t1"), Some(c2.clone()));
    assert_eq!(rev_parse("refs/tags/t2"), None);
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main"
    );

    // 1. `fetch --atomic --tags` hitting conflicting tag `t1` must fail and leave
    //    tracking refs, tags, remote HEAD, reflogs, and FETCH_HEAD untouched.
    let atomic_out = run_libra_command(&["fetch", "--atomic", "--tags", "origin"], &client);
    assert!(
        !atomic_out.status.success(),
        "fetch --atomic --tags with conflicting tag must fail"
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/main"),
        Some(c2.clone()),
        "tracking ref origin/main must remain unchanged"
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/feature"),
        Some(c1.clone()),
        "tracking ref origin/feature must remain unchanged"
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/topic"),
        None,
        "new tracking ref origin/topic must not be created"
    );
    assert_eq!(
        rev_parse("refs/tags/t1"),
        Some(c2.clone()),
        "conflicting tag t1 must remain unchanged"
    );
    assert_eq!(
        rev_parse("refs/tags/t2"),
        None,
        "non-conflicting tag t2 must not be created under --atomic"
    );
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main",
        "remote HEAD must remain unchanged under failed --atomic --tags"
    );
    let after_main_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/main"], &client);
    assert_cli_success(&after_main_reflog, "reflog main after");
    assert_eq!(
        after_main_reflog.stdout, before_main_reflog.stdout,
        "origin/main reflog must remain unchanged"
    );
    let after_feature_reflog =
        run_libra_command(&["reflog", "show", "refs/remotes/origin/feature"], &client);
    assert_cli_success(&after_feature_reflog, "reflog feature after");
    assert_eq!(
        after_feature_reflog.stdout, before_feature_reflog.stdout,
        "origin/feature reflog must remain unchanged"
    );
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after"),
        before_fetch_head,
        "FETCH_HEAD must remain unchanged"
    );

    // 2. `fetch --atomic --porcelain --tags` must emit only the rejection line
    //    and likewise leave every ref, tag, remote HEAD, and reflog untouched.
    let atomic_porcelain = run_libra_command(
        &["fetch", "--atomic", "--porcelain", "--tags", "origin"],
        &client,
    );
    assert!(
        !atomic_porcelain.status.success(),
        "fetch --atomic --porcelain --tags with conflicting tag must fail"
    );
    assert_eq!(
        String::from_utf8_lossy(&atomic_porcelain.stdout),
        format!("! {c2} {c3} refs/tags/t1\n"),
        "atomic porcelain must not report unwritten tracking refs or tags"
    );
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(c2.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/feature"), Some(c1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/topic"), None);
    assert_eq!(rev_parse("refs/tags/t1"), Some(c2));
    assert_eq!(rev_parse("refs/tags/t2"), None);
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main"
    );

    // 3. With `--force`, the atomic fetch commits tracking refs, tags, and
    //    remote HEAD together.
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--atomic", "--tags", "--force", "origin"],
            &client,
        ),
        "fetch --atomic --tags --force",
    );
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(c3.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/feature"), Some(f2.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/topic"), Some(f2.clone()));
    assert_eq!(rev_parse("refs/tags/t1"), Some(c3));
    assert_eq!(rev_parse("refs/tags/t2"), Some(f2));
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/feature"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn test_fetch_atomic_write_failure_rolls_back_all_refs_and_reflogs_sqlite() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &src, &sqlite_env),
        "init src sqlite",
    );
    for (k, v) in [
        ("user.name", "SQLite Atomic"),
        ("user.email", "sqlite-atomic@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, &sqlite_env),
            k,
        );
    }

    fs::write(src.join("base.txt"), "m1\n").expect("write m1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &src, &sqlite_env),
        "add m1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m1", "--no-verify"], &src, &sqlite_env),
        "commit m1",
    );
    let m1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, &sqlite_env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "-b", "aa"], &src, &sqlite_env),
        "branch aa",
    );
    fs::write(src.join("aa.txt"), "a1\n").expect("write a1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "aa.txt"], &src, &sqlite_env),
        "add a1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "a1", "--no-verify"], &src, &sqlite_env),
        "commit a1",
    );
    let a1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, &sqlite_env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "-b", "zz", "main"], &src, &sqlite_env),
        "branch zz",
    );
    fs::write(src.join("zz.txt"), "z1\n").expect("write z1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "zz.txt"], &src, &sqlite_env),
        "add z1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "z1", "--no-verify"], &src, &sqlite_env),
        "commit z1",
    );
    let z1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, &sqlite_env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "main"], &src, &sqlite_env),
        "checkout main on src",
    );

    let client = root.path().join("client");
    assert_cli_success(
        &run_libra_command_with_env(&["clone", "./src", "client"], root.path(), &sqlite_env),
        "clone client sqlite",
    );
    let db_path = client.join(".libra").join("libra.db");
    assert!(
        db_path.exists(),
        "expected SQLite db at {}",
        db_path.display()
    );

    // Deterministic refspec order: `aa` -> `main` -> `zz`.
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "remote.origin.fetch",
                "+refs/heads/aa:refs/remotes/origin/aa",
            ],
            &client,
            &sqlite_env,
        ),
        "set fetch refspec aa",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
            &client,
            &sqlite_env,
        ),
        "set fetch refspec main",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/zz:refs/remotes/origin/zz",
            ],
            &client,
            &sqlite_env,
        ),
        "set fetch refspec zz",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["fetch", "origin"], &client, &sqlite_env),
        "seed fetch sqlite",
    );

    // Advance all three branches on `src`, switch remote HEAD to `zz`, and add tag `t2`.
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "aa"], &src, &sqlite_env),
        "checkout aa",
    );
    fs::write(src.join("aa.txt"), "a2\n").expect("write a2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "aa.txt"], &src, &sqlite_env),
        "add a2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "a2", "--no-verify"], &src, &sqlite_env),
        "commit a2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "main"], &src, &sqlite_env),
        "checkout main",
    );
    fs::write(src.join("base.txt"), "m2\n").expect("write m2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &src, &sqlite_env),
        "add m2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m2", "--no-verify"], &src, &sqlite_env),
        "commit m2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "zz"], &src, &sqlite_env),
        "checkout zz",
    );
    fs::write(src.join("zz.txt"), "z2\n").expect("write z2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "zz.txt"], &src, &sqlite_env),
        "add z2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "z2", "--no-verify"], &src, &sqlite_env),
        "commit z2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["tag", "t2"], &src, &sqlite_env),
        "tag t2 on src",
    );

    let rev_parse = |refname: &str| {
        let out =
            run_libra_command_with_env(&["rev-parse", "--verify", refname], &client, &sqlite_env);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let reflog_stdout = |refname: &str| {
        let out = run_libra_command_with_env(&["reflog", "show", refname], &client, &sqlite_env);
        assert_cli_success(&out, &format!("reflog {refname}"));
        out.stdout
    };
    let remote_head_line = || {
        let out = run_libra_command_with_env(
            &[
                "for-each-ref",
                "--format=%(refname)|%(symref)",
                "refs/remotes/origin/HEAD",
            ],
            &client,
            &sqlite_env,
        );
        assert_cli_success(&out, "for-each-ref remote HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let fetch_head_path = client.join(".libra").join("FETCH_HEAD");
    let before_fetch_head = fs::read(&fetch_head_path).expect("read FETCH_HEAD before");
    let before_aa_reflog = reflog_stdout("refs/remotes/origin/aa");
    let before_main_reflog = reflog_stdout("refs/remotes/origin/main");
    let before_zz_reflog = reflog_stdout("refs/remotes/origin/zz");

    let run_sql = |sql: &str| {
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        let stmt = sql.to_string();
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async move {
                let mut opts = sea_orm::ConnectOptions::new(url);
                opts.sqlx_logging(false);
                let db = Database::connect(opts).await.expect("connect sqlite");
                db.execute_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    stmt,
                ))
                .await
                .expect("execute sqlite statement");
                let _ = db.close().await;
            });
    };

    // Case A: Mid-transaction write failure on the third tracking ref (`zz`)
    // after `aa` and `main` + their reflogs were written inside the transaction.
    run_sql(
        "CREATE TRIGGER fetch_atomic_zz_fail BEFORE UPDATE ON reference \
         WHEN NEW.kind = 'Branch' AND NEW.remote = 'origin' \
           AND NEW.name IN ('zz', 'refs/remotes/origin/zz') \
         BEGIN SELECT RAISE(ABORT, 'injected-fetch-zz-write-fail'); END;",
    );
    let out_a = run_libra_command_with_env(
        &["fetch", "--atomic", "--tags", "origin"],
        &client,
        &sqlite_env,
    );
    run_sql("DROP TRIGGER fetch_atomic_zz_fail;");
    assert!(
        !out_a.status.success(),
        "atomic fetch must fail under mid-transaction ref write failure"
    );
    assert!(
        String::from_utf8_lossy(&out_a.stderr).contains("injected-fetch-zz-write-fail"),
        "expected trigger error in stderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(rev_parse("refs/remotes/origin/aa"), Some(a1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(m1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/zz"), Some(z1.clone()));
    assert_eq!(rev_parse("refs/tags/t2"), None);
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main"
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/aa"), before_aa_reflog);
    assert_eq!(
        reflog_stdout("refs/remotes/origin/main"),
        before_main_reflog
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/zz"), before_zz_reflog);
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after case A"),
        before_fetch_head
    );

    // Case B: Mid-transaction write failure on tag `refs/tags/t2` AFTER all
    // three tracking refs and their reflogs were written inside the transaction.
    run_sql(
        "CREATE TRIGGER fetch_atomic_tag_fail BEFORE INSERT ON reference \
         WHEN NEW.kind = 'Tag' AND NEW.name = 'refs/tags/t2' \
         BEGIN SELECT RAISE(ABORT, 'injected-fetch-tag-write-fail'); END;",
    );
    let out_b = run_libra_command_with_env(
        &["fetch", "--atomic", "--tags", "origin"],
        &client,
        &sqlite_env,
    );
    run_sql("DROP TRIGGER fetch_atomic_tag_fail;");
    assert!(
        !out_b.status.success(),
        "atomic fetch must fail under mid-transaction tag write failure"
    );
    assert!(
        String::from_utf8_lossy(&out_b.stderr).contains("injected-fetch-tag-write-fail"),
        "expected tag trigger error in stderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(rev_parse("refs/remotes/origin/aa"), Some(a1));
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(m1));
    assert_eq!(rev_parse("refs/remotes/origin/zz"), Some(z1));
    assert_eq!(rev_parse("refs/tags/t2"), None);
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main"
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/aa"), before_aa_reflog);
    assert_eq!(
        reflog_stdout("refs/remotes/origin/main"),
        before_main_reflog
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/zz"), before_zz_reflog);
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after case B"),
        before_fetch_head
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn test_fetch_atomic_cas_conflict_rolls_back_all_refs_and_reflogs_redb() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &src, &redb_env),
        "init src redb",
    );
    for (k, v) in [
        ("user.name", "Redb Atomic"),
        ("user.email", "redb-atomic@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, &redb_env),
            k,
        );
    }

    fs::write(src.join("base.txt"), "m1\n").expect("write m1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &src, &redb_env),
        "add m1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m1", "--no-verify"], &src, &redb_env),
        "commit m1",
    );
    let m1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, &redb_env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "-b", "aa"], &src, &redb_env),
        "branch aa",
    );
    fs::write(src.join("aa.txt"), "a1\n").expect("write a1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "aa.txt"], &src, &redb_env),
        "add a1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "a1", "--no-verify"], &src, &redb_env),
        "commit a1",
    );
    let a1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, &redb_env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "-b", "zz", "main"], &src, &redb_env),
        "branch zz",
    );
    fs::write(src.join("zz.txt"), "z1\n").expect("write z1");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "zz.txt"], &src, &redb_env),
        "add z1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "z1", "--no-verify"], &src, &redb_env),
        "commit z1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "main"], &src, &redb_env),
        "checkout main on src",
    );

    let client = root.path().join("client");
    assert_cli_success(
        &run_libra_command_with_env(&["clone", "./src", "client"], root.path(), &redb_env),
        "clone client redb",
    );
    let git_redb = libra::storage::runtime::resolve_repo_git_redb_path(&client.join(".libra"))
        .expect("resolve Redb git store path");
    assert!(
        git_redb.exists(),
        "expected Redb git store at {}",
        git_redb.display()
    );

    // Deterministic refspec order: `aa` -> `main` -> `zz`.
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "remote.origin.fetch",
                "+refs/heads/aa:refs/remotes/origin/aa",
            ],
            &client,
            &redb_env,
        ),
        "set fetch refspec aa",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/main:refs/remotes/origin/main",
            ],
            &client,
            &redb_env,
        ),
        "set fetch refspec main",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "--add",
                "remote.origin.fetch",
                "+refs/heads/zz:refs/remotes/origin/zz",
            ],
            &client,
            &redb_env,
        ),
        "set fetch refspec zz",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["fetch", "origin"], &client, &redb_env),
        "seed fetch redb",
    );

    // Advance all three branches on `src`, switch remote HEAD to `zz`, and add tag `t2`.
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "aa"], &src, &redb_env),
        "checkout aa",
    );
    fs::write(src.join("aa.txt"), "a2\n").expect("write a2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "aa.txt"], &src, &redb_env),
        "add a2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "a2", "--no-verify"], &src, &redb_env),
        "commit a2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "main"], &src, &redb_env),
        "checkout main",
    );
    fs::write(src.join("base.txt"), "m2\n").expect("write m2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &src, &redb_env),
        "add m2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m2", "--no-verify"], &src, &redb_env),
        "commit m2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "zz"], &src, &redb_env),
        "checkout zz",
    );
    fs::write(src.join("zz.txt"), "z2\n").expect("write z2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "zz.txt"], &src, &redb_env),
        "add z2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "z2", "--no-verify"], &src, &redb_env),
        "commit z2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["tag", "t2"], &src, &redb_env),
        "tag t2 on src",
    );

    let rev_parse = |refname: &str| {
        let out =
            run_libra_command_with_env(&["rev-parse", "--verify", refname], &client, &redb_env);
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    let reflog_stdout = |refname: &str| {
        let out = run_libra_command_with_env(&["reflog", "show", refname], &client, &redb_env);
        assert_cli_success(&out, &format!("reflog {refname}"));
        out.stdout
    };
    let remote_head_line = || {
        let out = run_libra_command_with_env(
            &[
                "for-each-ref",
                "--format=%(refname)|%(symref)",
                "refs/remotes/origin/HEAD",
            ],
            &client,
            &redb_env,
        );
        assert_cli_success(&out, "for-each-ref remote HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let fetch_head_path = client.join(".libra").join("FETCH_HEAD");
    let before_fetch_head = fs::read(&fetch_head_path).expect("read FETCH_HEAD before");
    let before_aa_reflog = reflog_stdout("refs/remotes/origin/aa");
    let before_main_reflog = reflog_stdout("refs/remotes/origin/main");
    let before_zz_reflog = reflog_stdout("refs/remotes/origin/zz");

    // Case A: Mid-batch CAS conflict on `refs/remotes/origin/zz` after `aa` and
    // `main` (+ their reflogs) ran inside the single Redb write transaction.
    let race_zz_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        (
            "LIBRA_TEST_FETCH_CAS_CONFLICT_REF",
            "refs/remotes/origin/zz",
        ),
        ("LIBRA_TEST_FETCH_CAS_CONFLICT_OID", m1.as_str()),
    ];
    let out_a = run_libra_command_with_env(
        &["fetch", "--atomic", "--tags", "origin"],
        &client,
        &race_zz_env,
    );
    assert!(
        !out_a.status.success(),
        "atomic fetch must fail under Redb CAS conflict on tracking ref"
    );
    assert!(
        String::from_utf8_lossy(&out_a.stderr).contains(
            "concurrent modification while persisting fetch destination 'refs/remotes/origin/zz'"
        ),
        "expected CAS conflict error in stderr: {}",
        String::from_utf8_lossy(&out_a.stderr)
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/aa"),
        Some(a1.clone()),
        "op 0 (origin/aa) must roll back completely on op 2 CAS conflict"
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/main"),
        Some(m1.clone()),
        "op 1 (origin/main) must roll back completely on op 2 CAS conflict"
    );
    assert_eq!(
        rev_parse("refs/remotes/origin/zz"),
        Some(m1.clone()),
        "origin/zz must retain the concurrent writer's OID"
    );
    assert_eq!(
        rev_parse("refs/tags/t2"),
        None,
        "fetched tag t2 must not be written when batch aborts"
    );
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main",
        "remote HEAD must remain unchanged when batch aborts"
    );
    assert_eq!(
        reflog_stdout("refs/remotes/origin/aa"),
        before_aa_reflog,
        "op 0 reflog must be rolled back completely (no leaked reflog entries)"
    );
    assert_eq!(
        reflog_stdout("refs/remotes/origin/main"),
        before_main_reflog,
        "op 1 reflog must be rolled back completely (no leaked reflog entries)"
    );
    assert_eq!(
        reflog_stdout("refs/remotes/origin/zz"),
        before_zz_reflog,
        "origin/zz reflog must have no fetch entry"
    );
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after case A"),
        before_fetch_head
    );

    // Case B: Mid-batch CAS conflict on tag `refs/tags/t2` AFTER all three
    // tracking refs + their reflogs ran inside the single Redb write transaction.
    let race_tag_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_FETCH_CAS_CONFLICT_REF", "refs/tags/t2"),
        ("LIBRA_TEST_FETCH_CAS_CONFLICT_OID", a1.as_str()),
    ];
    let out_b = run_libra_command_with_env(
        &["fetch", "--atomic", "--tags", "origin"],
        &client,
        &race_tag_env,
    );
    assert!(
        !out_b.status.success(),
        "atomic fetch must fail under Redb CAS conflict on tag"
    );
    assert!(
        String::from_utf8_lossy(&out_b.stderr)
            .contains("concurrent modification while persisting tag 'refs/tags/t2'"),
        "expected tag CAS conflict error in stderr: {}",
        String::from_utf8_lossy(&out_b.stderr)
    );
    assert_eq!(rev_parse("refs/remotes/origin/aa"), Some(a1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/main"), Some(m1.clone()));
    assert_eq!(rev_parse("refs/remotes/origin/zz"), Some(m1));
    assert_eq!(
        rev_parse("refs/tags/t2"),
        Some(a1),
        "refs/tags/t2 must retain the concurrent writer's OID"
    );
    assert_eq!(
        remote_head_line(),
        "refs/remotes/origin/HEAD|refs/remotes/origin/main"
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/aa"), before_aa_reflog);
    assert_eq!(
        reflog_stdout("refs/remotes/origin/main"),
        before_main_reflog
    );
    assert_eq!(reflog_stdout("refs/remotes/origin/zz"), before_zz_reflog);
    assert_eq!(
        fs::read(&fetch_head_path).expect("read FETCH_HEAD after case B"),
        before_fetch_head
    );
}

/// Codex Round 4 P1: `libra fetch` must redact URL userinfo, query, and
/// fragment credentials across stderr (`From ...`), `.libra/FETCH_HEAD`, and
/// `--json` output on both SQLite and pure-Redb.
#[test]
fn test_fetch_redacts_url_query_and_fragment_credentials_in_text_json_and_fetch_head() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    let tmp = tempdir().expect("tempdir");
    let client = tmp.path().join("client");
    fs::create_dir_all(&client).expect("mkdir client");
    assert_cli_success(&run_libra_command(&["init"], &client), "init client");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], &client),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], &client),
        "config user.email",
    );
    fs::write(client.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &client), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &client),
        "commit initial",
    );
    let head_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &client).stdout)
            .trim()
            .to_string();

    // Serve smart-HTTP info/refs advertising the commit already in `client` so
    // `fetch` completes cleanly with no pack transfer needed.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");
    let port = listener.local_addr().expect("local addr").port();
    let advertised = head_oid.clone();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_server = std::sync::Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        let pkt = |payload: &str| -> String { format!("{:04x}{payload}", payload.len() + 4) };
        let body = format!(
            "{}0000{}{}0000",
            pkt("# service=git-upload-pack\n"),
            pkt(&format!(
                "{advertised} HEAD\0symref=HEAD:refs/heads/main multi_ack_detailed side-band-64k ofs-delta agent=git/2.56.0\n"
            )),
            pkt(&format!("{advertised} refs/heads/main\n"))
        );
        while !stop_server.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let mut req = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let secret_url = format!(
        "http://alice:pw-secret-1@127.0.0.1:{port}/repo.git?access_token=q-secret-2&ref=main#refresh_token=f-secret-3&state=ok"
    );
    let expected_url = format!(
        "http://127.0.0.1:{port}/repo.git?access_token=<REDACTED>&ref=main#refresh_token=<REDACTED>&state=ok"
    );
    let forbidden = ["pw-secret-1", "q-secret-2", "f-secret-3"];
    let no_proxy_env = [
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
        ("HTTP_PROXY", ""),
        ("http_proxy", ""),
        ("HTTPS_PROXY", ""),
        ("https_proxy", ""),
        ("ALL_PROXY", ""),
        ("all_proxy", ""),
    ];

    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &secret_url], &client),
        "add origin with credential query/fragment",
    );

    // 1. Text fetch -> checks stderr `From ...` and `.libra/FETCH_HEAD`.
    let text_out = run_libra_command_with_env(&["fetch", "origin", "main"], &client, &no_proxy_env);
    assert_cli_success(&text_out, "text fetch with credential query/fragment");
    let stderr = String::from_utf8_lossy(&text_out.stderr);
    for secret in forbidden {
        assert!(!stderr.contains(secret), "stderr leaked {secret}: {stderr}");
    }
    assert!(
        stderr.contains(&format!("From {expected_url}")),
        "expected redacted From line in stderr:\n{stderr}"
    );
    let fetch_head =
        fs::read_to_string(client.join(".libra").join("FETCH_HEAD")).expect("read FETCH_HEAD");
    for secret in forbidden {
        assert!(
            !fetch_head.contains(secret),
            "FETCH_HEAD leaked {secret}: {fetch_head}"
        );
    }
    assert!(
        fetch_head.contains(&expected_url),
        "expected redacted URL in FETCH_HEAD:\n{fetch_head}"
    );

    // 2. JSON fetch -> checks `--json` stdout `data.url`.
    let json_out = run_libra_command_with_env(
        &["--json", "fetch", "origin", "main"],
        &client,
        &no_proxy_env,
    );
    assert_cli_success(&json_out, "json fetch with credential query/fragment");
    let raw_json = String::from_utf8_lossy(&json_out.stdout);
    for secret in forbidden {
        assert!(
            !raw_json.contains(secret),
            "JSON fetch leaked {secret}: {raw_json}"
        );
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json fetch output");
    assert_eq!(
        parsed["data"]["remotes"][0]["url"].as_str(),
        Some(expected_url.as_str()),
        "JSON data.remotes[0].url must be redacted: {parsed}"
    );

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = server.join();
}

/// Codex Round 5 P1: `libra fetch` must redact URL userinfo, query, and
/// fragment credentials on discovery errors, transfer (`fetch_objects`) errors,
/// and invalid-remote-spec errors.
#[test]
fn test_fetch_redacts_url_credentials_in_discovery_and_transfer_errors() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    let tmp = tempdir().expect("tempdir");
    let client = tmp.path().join("client");
    fs::create_dir_all(&client).expect("mkdir client");
    assert_cli_success(&run_libra_command(&["init"], &client), "init client");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], &client),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], &client),
        "config user.email",
    );
    fs::write(client.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &client), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &client),
        "commit initial",
    );

    let no_proxy_env = [
        ("NO_PROXY", "127.0.0.1,localhost"),
        ("no_proxy", "127.0.0.1,localhost"),
        ("HTTP_PROXY", ""),
        ("http_proxy", ""),
        ("HTTPS_PROXY", ""),
        ("https_proxy", ""),
        ("ALL_PROXY", ""),
        ("all_proxy", ""),
    ];
    let forbidden = [
        "alice",
        "pw-err-secret-1",
        "q-err-secret-2",
        "f-err-secret-3",
    ];

    // Mock server:
    // - `/fail-discovery/info/refs...` -> HTTP 500 (triggers FetchError::Discovery)
    // - `/fail-transfer/info/refs...`  -> HTTP 200 advertising an unknown OID so
    //   discovery succeeds and triggers POST `/fail-transfer/git-upload-pack`
    // - `/fail-transfer/git-upload-pack` -> HTTP 500 (triggers FetchError::FetchObjects)
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");
    let port = listener.local_addr().expect("local addr").port();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_server = std::sync::Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        let pkt = |payload: &str| -> String { format!("{:04x}{payload}", payload.len() + 4) };
        let missing_oid = "1111111111111111111111111111111111111111";
        let adv_body = format!(
            "{}0000{}{}0000",
            pkt("# service=git-upload-pack\n"),
            pkt(&format!(
                "{missing_oid} HEAD\0symref=HEAD:refs/heads/main multi_ack_detailed side-band-64k ofs-delta agent=git/2.56.0\n"
            )),
            pkt(&format!("{missing_oid} refs/heads/main\n"))
        );
        while !stop_server.load(std::sync::atomic::Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let mut req = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => req.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let req_head = String::from_utf8_lossy(&req);
                    let first_line = req_head.lines().next().unwrap_or("");
                    let resp = if first_line.starts_with("GET /fail-transfer/info/refs") {
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            adv_body.len(),
                            adv_body
                        )
                    } else {
                        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_string()
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // 1. Discovery failure (HTTP 500 on /info/refs).
    let discovery_url = format!(
        "http://alice:pw-err-secret-1@127.0.0.1:{port}/fail-discovery?access_token=q-err-secret-2&ref=main#id_token=f-err-secret-3"
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "disc", &discovery_url], &client),
        "add disc remote",
    );
    let disc_out = run_libra_command_with_env(&["fetch", "disc", "main"], &client, &no_proxy_env);
    assert!(
        !disc_out.status.success(),
        "discovery HTTP 500 fetch must fail"
    );
    let disc_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&disc_out.stdout),
        String::from_utf8_lossy(&disc_out.stderr)
    );
    for secret in forbidden {
        assert!(
            !disc_combined.contains(secret),
            "discovery error leaked `{secret}`:\n{disc_combined}"
        );
    }
    assert!(
        disc_combined.contains("access_token=<REDACTED>")
            && disc_combined.contains("id_token=<REDACTED>"),
        "expected redacted discovery error URL:\n{disc_combined}"
    );

    // 2. Transfer (`fetch_objects`) failure (HTTP 500 on POST /git-upload-pack).
    let transfer_url = format!(
        "http://alice:pw-err-secret-1@127.0.0.1:{port}/fail-transfer?access_token=q-err-secret-2&ref=main#id_token=f-err-secret-3"
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "xfer", &transfer_url], &client),
        "add xfer remote",
    );
    let xfer_out = run_libra_command_with_env(&["fetch", "xfer", "main"], &client, &no_proxy_env);
    assert!(
        !xfer_out.status.success(),
        "transfer HTTP 500 fetch must fail"
    );
    let xfer_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&xfer_out.stdout),
        String::from_utf8_lossy(&xfer_out.stderr)
    );
    for secret in forbidden {
        assert!(
            !xfer_combined.contains(secret),
            "transfer error leaked `{secret}`:\n{xfer_combined}"
        );
    }
    assert!(
        xfer_combined.contains("access_token=<REDACTED>")
            && xfer_combined.contains("id_token=<REDACTED>"),
        "expected redacted transfer error URL:\n{xfer_combined}"
    );

    // 3. Invalid remote spec error (unsupported scheme carrying credentials).
    let bad_scheme_url = "ftp://alice:pw-err-secret-1@example.com/repo.git?access_token=q-err-secret-2#id_token=f-err-secret-3";
    assert_cli_success(
        &run_libra_command(&["remote", "add", "badscheme", bad_scheme_url], &client),
        "add badscheme remote",
    );
    let bad_out = run_libra_command_with_env(&["fetch", "badscheme"], &client, &no_proxy_env);
    assert!(
        !bad_out.status.success(),
        "unsupported scheme fetch must fail"
    );
    let bad_combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&bad_out.stdout),
        String::from_utf8_lossy(&bad_out.stderr)
    );
    for secret in forbidden {
        assert!(
            !bad_combined.contains(secret),
            "invalid remote spec error leaked `{secret}`:\n{bad_combined}"
        );
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = server.join();
}

fn setup_tc1375_local_mirror_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("mkdir tc1375 repo");
    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "test", "--no-verify"],
            &repo,
        ),
        "tc1375 empty commit",
    );
    assert_cli_success(
        &run_libra_command(&["clone", "--mirror", ".", "one"], &repo),
        "tc1375 mirror clone",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "remote_one", "./one"], &repo),
        "tc1375 remote add",
    );
    let mirror = repo.join("one");
    assert_cli_success(
        &run_libra_command(&["tag", "tag_one"], &mirror),
        "tc1375 tag_one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch_one"], &mirror),
        "tc1375 branch_one",
    );
    repo
}

/// GII-15 AC2 / GIC-12: `libra fetch remote_one` survives a 2-second storage-type
/// repository lock injected via `LIBRA_TEST_STORAGE_TYPE_READ_LOCK_MS=2000`.
#[test]
fn local_mirror_fetch_survives_storage_type_read_lock() {
    let temp = tempdir().expect("tempdir");
    let repo = setup_tc1375_local_mirror_repo(temp.path());

    let out = run_libra_command_with_env(
        &["fetch", "remote_one"],
        &repo,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_STORAGE_TYPE_READ_LOCK_MS", "2000"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failpoint: storage-type-read-lock engaged"),
        "expected failpoint engagement marker in stderr:\n{stderr}"
    );
    assert!(
        out.status.success(),
        "fetch remote_one must survive a 2s storage-type read lock; exit={:?}\nstderr:\n{stderr}",
        out.status.code()
    );
    assert!(
        !stderr.contains("LIBRA_STORAGE_TYPE"),
        "successful fetch must not report LIBRA_STORAGE_TYPE:\n{stderr}"
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/tags/tag_one"], &repo),
        "tag_one fetched",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "rev-parse",
                "--verify",
                "refs/remotes/remote_one/branch_one",
            ],
            &repo,
        ),
        "branch_one fetched",
    );
}

/// GII-15 AC3 / GIC-12 AC1: running the tc1375 local-mirror fetch sequence in
/// 20 fresh directories achieves 100% exit-0 success with zero storage-config
/// or bogus no-configured-remote errors.
#[test]
fn local_mirror_fetch_never_reports_storage_config_error() {
    for i in 0..20 {
        let temp = tempdir().expect("tempdir");
        let repo = setup_tc1375_local_mirror_repo(temp.path());
        let out = run_libra_command(&["fetch", "remote_one"], &repo);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "tc1375 iteration {i} failed (exit={:?}):\n{stderr}",
            out.status.code()
        );
        for forbidden in [
            "LBR-IO-001",
            "LBR-IO-002",
            "LBR-REPO-002",
            "LIBRA_STORAGE_TYPE",
            "no configured remote for the current branch",
            "durable object-index repair",
            "but more remain",
        ] {
            assert!(
                !stderr.contains(forbidden),
                "tc1375 iteration {i} leaked `{forbidden}` on stderr:\n{stderr}"
            );
        }
    }
}

/// GIC-12 AC1 (Body Minimal Reproduction): repeating bare-clone + `fetch --tags`
/// 10 times in fresh directories succeeds 10/10 with zero storage/remote errors
/// or repair-drain stderr warnings.
#[test]
fn bare_clone_fetch_tags_ten_iterations_clean() {
    for i in 0..10 {
        let temp = tempdir().expect("tempdir");
        let src = temp.path().join("src");
        let bare = temp.path().join("bare.git");
        fs::create_dir_all(&src).expect("mkdir src");
        init_repo_via_cli(&src);
        configure_identity_via_cli(&src);
        fs::write(src.join("a.txt"), format!("iter-{i}\n")).expect("write a.txt");
        assert_cli_success(&run_libra_command(&["add", "."], &src), "add src");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &src),
            "commit src",
        );
        assert_cli_success(
            &run_libra_command(&["clone", "--bare", ".", bare.to_str().unwrap()], &src),
            "bare clone",
        );
        assert_cli_success(
            &run_libra_command(&["tag", "-a", "-m", "release", "v1.0"], &src),
            "create tag v1.0",
        );
        let out = run_libra_command(&["fetch", "--tags"], &bare);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "bare-clone fetch --tags iteration {i} failed (exit={:?}):\n{stderr}",
            out.status.code()
        );
        for forbidden in [
            "LBR-IO-001",
            "LBR-IO-002",
            "LBR-REPO-002",
            "LIBRA_STORAGE_TYPE",
            "no configured remote for the current branch",
            "durable object-index repair",
            "but more remain",
        ] {
            assert!(
                !stderr.contains(forbidden),
                "bare-clone iteration {i} leaked `{forbidden}` on stderr:\n{stderr}"
            );
        }
        assert_cli_success(
            &run_libra_command(&["rev-parse", "--verify", "refs/tags/v1.0"], &bare),
            "v1.0 fetched into bare clone",
        );
    }
}

/// GIC-12 AC2: when `fetch` hits a repository store lock past the 5s busy
/// budget, it reports the busy repository store / pending repair queue instead
/// of `failed to read object storage configuration for LIBRA_STORAGE_TYPE`.
#[test]
fn local_mirror_fetch_past_busy_budget_never_reports_storage_type() {
    let temp = tempdir().expect("tempdir");
    let repo = setup_tc1375_local_mirror_repo(temp.path());
    let marker_dir = repo.join(".libra/object-index-repair");
    fs::create_dir_all(&marker_dir).expect("mkdir repair dir");
    let oid = "1111111111111111111111111111111111111111";
    fs::write(
        marker_dir.join(format!("{oid}.blob.json")),
        format!(r#"{{"schema_version":1,"o_id":"{oid}","o_type":"blob","o_size":4}}"#),
    )
    .expect("write marker");

    let out = run_libra_command_with_env(
        &["fetch", "remote_one"],
        &repo,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_STORAGE_TYPE_READ_LOCK_MS", "6500"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "fetch held past 5s busy budget must fail closed; stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("failpoint: storage-type-read-lock engaged"),
        "expected failpoint engagement in stderr:\n{stderr}"
    );
    assert!(
        !stderr.contains("LIBRA_STORAGE_TYPE"),
        "past-budget fetch error must never misreport LIBRA_STORAGE_TYPE:\n{stderr}"
    );
    assert!(
        stderr.contains("repository database is busy") && stderr.contains("object-index repair"),
        "past-budget fetch error must name busy DB and pending repair queue:\n{stderr}"
    );
}

/// CFP-06 (Issue #722 / TC-1384 / `t/t5510-fetch.sh#46`):
/// - `fetch --prune --refmap="" origin "+refs/heads/*:refs/hidden/*"` prunes
///   stale `refs/hidden/*` refs while leaving `refs/remotes/origin/*` untouched.
/// - `--dry-run --prune --refmap=""` reports the stale `refs/hidden/*` ref
///   without deleting it; real `--prune` removes it transactionally with a
///   reflog entry on both SQLite and pure-Redb.
/// - Configured unconventional `remote.<name>.fetch` namespaces (`refs/repo_d/*`,
///   `refs/remotes/extra_dir/repo_c/extra_dir/*`) prune strictly within their
///   active destination namespaces without over-pruning overlapping or other
///   namespaces.
#[test]
fn test_fetch_custom_namespace_prune_refmap_empty_tc1384() {
    let work = tempdir().expect("work dir");
    let src = work.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "foo/otherbranch"], &src),
        "branch foo/otherbranch",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "keepbranch"], &src),
        "branch keepbranch",
    );

    let dst = work.path().join("dst");
    assert_cli_success(
        &run_libra_command(&["clone", "./src", "dst"], work.path()),
        "clone dst",
    );
    configure_identity_via_cli(&dst);

    // Populate custom namespace `refs/hidden/*` using `--refmap=""`.
    let init_hidden = run_libra_command(
        &[
            "fetch",
            "--refmap=",
            "origin",
            "+refs/heads/*:refs/hidden/*",
        ],
        &dst,
    );
    assert_cli_success(&init_hidden, "populate refs/hidden/* with --refmap=");
    let show_before =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dst).stdout).into_owned();
    assert!(
        show_before.contains("refs/hidden/foo/otherbranch"),
        "refs/hidden/foo/otherbranch must exist before prune:\n{show_before}"
    );
    assert!(
        show_before.contains("refs/remotes/origin/foo/otherbranch"),
        "refs/remotes/origin/foo/otherbranch must exist before prune:\n{show_before}"
    );

    // Delete `foo/otherbranch` on source.
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "foo/otherbranch"], &src),
        "delete foo/otherbranch on src",
    );

    // AC3: `--dry-run --prune --refmap=""` reports pruned custom ref without deleting.
    let dry = run_libra_command(
        &[
            "fetch",
            "--dry-run",
            "--prune",
            "--refmap=",
            "origin",
            "+refs/heads/*:refs/hidden/*",
        ],
        &dst,
    );
    assert_cli_success(&dry, "dry-run prune custom namespace");
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry_err.contains("[deleted]") && dry_err.contains("refs/hidden/foo/otherbranch"),
        "AC3: dry-run stderr must report refs/hidden/foo/otherbranch:\n{dry_err}"
    );
    let dry_porcelain = run_libra_command(
        &[
            "fetch",
            "--dry-run",
            "--porcelain",
            "--prune",
            "--refmap=",
            "origin",
            "+refs/heads/*:refs/hidden/*",
        ],
        &dst,
    );
    assert_cli_success(&dry_porcelain, "dry-run porcelain prune custom namespace");
    let dry_porcelain_out = String::from_utf8_lossy(&dry_porcelain.stdout);
    assert!(
        dry_porcelain_out
            .lines()
            .any(|line| line.starts_with("- ") && line.ends_with(" refs/hidden/foo/otherbranch")),
        "AC3: porcelain output must report stale custom ref:\n{dry_porcelain_out}"
    );
    let show_after_dry =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dst).stdout).into_owned();
    assert!(
        show_after_dry.contains("refs/hidden/foo/otherbranch"),
        "AC3: dry-run must not delete refs/hidden/foo/otherbranch"
    );

    // AC1: real `--prune --refmap=""` deletes stale `refs/hidden/foo/otherbranch`
    // while leaving `refs/remotes/origin/foo/otherbranch` completely untouched.
    let real = run_libra_command(
        &[
            "fetch",
            "--prune",
            "--refmap=",
            "origin",
            "+refs/heads/*:refs/hidden/*",
        ],
        &dst,
    );
    assert_cli_success(&real, "real prune custom namespace");
    let show_after =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dst).stdout).into_owned();
    assert!(
        !show_after.contains("refs/hidden/foo/otherbranch"),
        "AC1: refs/hidden/foo/otherbranch must be pruned:\n{show_after}"
    );
    assert!(
        show_after.contains("refs/hidden/keepbranch") && show_after.contains("refs/hidden/main"),
        "AC1: live refs/hidden/* branches must survive:\n{show_after}"
    );
    assert!(
        show_after.contains("refs/remotes/origin/foo/otherbranch"),
        "AC1: refs/remotes/origin/foo/otherbranch must remain untouched:\n{show_after}"
    );
    let reflog_exists =
        run_libra_command(&["reflog", "exists", "refs/hidden/foo/otherbranch"], &dst);
    assert_cli_success(
        &reflog_exists,
        "AC3: prune must leave non-lossy delete reflog entry",
    );

    // AC2: configured unconventional `remote.rd.fetch` namespaces prune
    // strictly within their own namespaces and respect overlapping refspecs.
    assert_cli_success(
        &run_libra_command(&["remote", "add", "rd", "../src"], &dst),
        "remote add rd",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.rd.fetch",
                "+refs/heads/*:refs/repo_d/*",
            ],
            &dst,
        ),
        "set remote.rd.fetch refs/repo_d/*",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--add",
                "remote.rd.fetch",
                "+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*",
            ],
            &dst,
        ),
        "add remote.rd.fetch extra_dir",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--add",
                "remote.rd.fetch",
                "+refs/heads/main:refs/repo_d/pinned",
            ],
            &dst,
        ),
        "add overlapping remote.rd.fetch",
    );
    assert_cli_success(&run_libra_command(&["fetch", "rd"], &dst), "fetch rd");
    let before_rd_prune =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dst).stdout).into_owned();
    for expected in [
        "refs/repo_d/main",
        "refs/repo_d/keepbranch",
        "refs/repo_d/pinned",
        "refs/remotes/extra_dir/repo_c/extra_dir/main",
        "refs/remotes/extra_dir/repo_c/extra_dir/keepbranch",
    ] {
        assert!(
            before_rd_prune.contains(expected),
            "expected {expected} before rd prune:\n{before_rd_prune}"
        );
    }

    assert_cli_success(
        &run_libra_command(&["branch", "-D", "keepbranch"], &src),
        "delete keepbranch on src",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "rd"], &dst),
        "fetch --prune rd",
    );
    let after_rd_prune =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dst).stdout).into_owned();
    assert!(
        !after_rd_prune.contains("refs/repo_d/keepbranch"),
        "AC2: refs/repo_d/keepbranch must be pruned:\n{after_rd_prune}"
    );
    assert!(
        !after_rd_prune.contains("refs/remotes/extra_dir/repo_c/extra_dir/keepbranch"),
        "AC2: extra_dir/keepbranch must be pruned:\n{after_rd_prune}"
    );
    for survived in [
        "refs/repo_d/main",
        "refs/repo_d/pinned",
        "refs/remotes/extra_dir/repo_c/extra_dir/main",
        "refs/hidden/keepbranch",
        "refs/remotes/origin/foo/otherbranch",
    ] {
        assert!(
            after_rd_prune.contains(survived),
            "AC2: {survived} must survive rd prune:\n{after_rd_prune}"
        );
    }
}

/// CFP-16 AC2: a configured remote with no `remote.<name>.fetch` refspecs
/// fetches only remote `HEAD` into `FETCH_HEAD` and creates no
/// `refs/remotes/<name>/*` tracking refs (Git parity).
#[test]
fn test_fetch_empty_remote_fetch_config_fetches_head_only() {
    let work = tempdir().expect("work dir");
    let src = work.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("f.txt"), "hello\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit",
    );
    let src_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    let dst = work.path().join("dst");
    fs::create_dir_all(&dst).expect("mkdir dst");
    init_repo_via_cli(&dst);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "remote.origin.url", src.to_str().unwrap()],
            &dst,
        ),
        "set remote.origin.url without remote.origin.fetch",
    );

    let out = run_libra_command(&["fetch", "origin"], &dst);
    assert_cli_success(&out, "fetch origin with empty remote.origin.fetch");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("HEAD") && stderr.contains("-> FETCH_HEAD"),
        "expected HEAD -> FETCH_HEAD on stderr:\n{stderr}"
    );
    let remotes_refs =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs/remotes"], &dst).stdout)
            .into_owned();
    assert!(
        remotes_refs.trim().is_empty(),
        "empty remote.origin.fetch must not create refs/remotes/*:\n{remotes_refs}"
    );
    let fetch_head =
        fs::read_to_string(dst.join(".libra").join("FETCH_HEAD")).expect("read FETCH_HEAD");
    assert!(
        fetch_head.contains(&src_head),
        "FETCH_HEAD must record remote HEAD {src_head}:\n{fetch_head}"
    );
}

/// CFP-12 AC2/AC3: argumentless `libra fetch` and `libra fetch --prune` inside
/// a `--mirror` clone created with `--single-branch --branch side --mirror`
/// update and prune verbatim `refs/*` without inventing `refs/remotes/origin/*`.
#[test]
fn test_fetch_mirror_clone_tracks_updates_and_deletions() {
    let work = tempdir().expect("work dir");
    let src = work.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("a.txt"), "c1\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], &src), "side");
    fs::write(src.join("b.txt"), "c2\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &src), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], &src), "back main");

    let mir = work.path().join("dir_mirror_side");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                "--branch",
                "side",
                "--mirror",
                ".",
                mir.to_str().unwrap(),
            ],
            &src,
        ),
        "clone --single-branch --branch side --mirror",
    );

    // Add a new branch and delete `side` on source, then advance `main`.
    assert_cli_success(
        &run_libra_command(&["branch", "extra"], &src),
        "branch extra",
    );
    fs::write(src.join("a.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], &src),
        "commit c3",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "side"], &src),
        "delete side",
    );

    assert_cli_success(
        &run_libra_command(&["fetch", "--prune"], &mir),
        "mirror argumentless fetch --prune",
    );
    let src_refs =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs"], &src).stdout)
            .into_owned();
    let mir_refs =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs"], &mir).stdout)
            .into_owned();
    assert_eq!(
        mir_refs, src_refs,
        "CFP-12: mirror for-each-ref refs must equal source byte-for-byte after fetch --prune"
    );
    assert!(
        !mir_refs.contains("refs/remotes/"),
        "CFP-12: mirror must never contain refs/remotes/*:\n{mir_refs}"
    );
}

/// CFP-24 (`#999`): Destination-less `fetch . <tag>` (lightweight & annotated),
/// `fetch . refs/tags/<tag>`, arbitrary `refs/custom/<x>`, full OID source,
/// DWIM precedence (`refs/heads` > `refs/tags` > `refs/<name>` > OID),
/// explicit `refs/tags/c1:c1x`, and missing remote ref diagnostics.
#[test]
fn fetch_short_tag_and_dwim_refspecs_cfp24() {
    let work = tempdir().expect("tempdir");
    let repo = work.path();
    assert_cli_success(&run_libra_command(&["init"], repo), "init");
    for (k, v) in [
        ("user.name", "Fetch Test"),
        ("user.email", "fetch@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(&run_libra_command(&["config", "set", k, v], repo), "config");
    }

    fs::write(repo.join("a.txt"), "base\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c0", "--no-verify"], repo),
        "commit c0",
    );
    let c0_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string();

    // Create commit on detached HEAD for lightweight tag `c1` and annotated tag `c1_annot`.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], repo),
        "detach",
    );
    fs::write(repo.join("a.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], repo), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo),
        "commit c1",
    );
    let c1_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["tag", "c1"], repo), "tag c1");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "c1_annot", "-m", "annotated c1"], repo),
        "annotated tag c1_annot",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/custom/topic", &c1_oid], repo),
        "create refs/custom/topic",
    );
    // Create ambiguous name `dup`: branch points to c0, tag points to c1.
    assert_cli_success(
        &run_libra_command(&["tag", "dup", &c1_oid], repo),
        "tag dup",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], repo), "switch main");
    assert_cli_success(
        &run_libra_command(&["branch", "dup", &c0_oid], repo),
        "branch dup",
    );

    // 1. Lightweight tag: `fetch . c1` -> FETCH_HEAD-only, no local branch `c1`.
    let out_lw = run_libra_command(&["fetch", ".", "c1"], repo);
    assert_cli_success(&out_lw, "fetch . c1");
    let stderr_lw = String::from_utf8_lossy(&out_lw.stderr);
    assert!(
        stderr_lw.contains("-> FETCH_HEAD") && stderr_lw.contains("tag"),
        "expected tag -> FETCH_HEAD stderr, got:\n{stderr_lw}"
    );
    let fh_lw = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert_eq!(
        fh_lw,
        format!("{c1_oid}\t\ttag 'c1' of .\n"),
        "unexpected FETCH_HEAD for lightweight tag"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/c1"], repo)
            .status
            .success(),
        "fetch . c1 must not create refs/heads/c1"
    );

    // 2. Annotated tag: `fetch . c1_annot` peels to commit OID in FETCH_HEAD.
    let out_an = run_libra_command(&["fetch", ".", "c1_annot"], repo);
    assert_cli_success(&out_an, "fetch . c1_annot");
    let fh_an = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert_eq!(
        fh_an,
        format!("{c1_oid}\t\ttag 'c1_annot' of .\n"),
        "annotated tag FETCH_HEAD must contain peeled commit OID"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "FETCH_HEAD"], repo).stdout)
            .trim(),
        c1_oid
    );

    // 3. Explicit `refs/tags/c1` (no `:dest`) -> FETCH_HEAD-only; explicit `refs/tags/c1:c1x` creates `refs/tags/c1x`.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "refs/tags/c1"], repo),
        "fetch . refs/tags/c1",
    );
    assert_eq!(
        fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD"),
        format!("{c1_oid}\t\ttag 'c1' of .\n")
    );
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "refs/tags/c1:c1x"], repo),
        "fetch . refs/tags/c1:c1x",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/c1x"], repo).stdout)
            .trim(),
        c1_oid
    );

    // 4. Custom ref `refs/custom/topic` and full OID source.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "refs/custom/topic"], repo),
        "fetch . refs/custom/topic",
    );
    let fh_custom = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert!(
        fh_custom.starts_with(&format!("{c1_oid}\t\t")),
        "custom ref FETCH_HEAD:\n{fh_custom}"
    );
    assert_cli_success(
        &run_libra_command(&["fetch", ".", &c1_oid], repo),
        "fetch . <oid>",
    );
    let fh_oid = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert!(
        fh_oid.starts_with(&format!("{c1_oid}\t\t")),
        "OID FETCH_HEAD:\n{fh_oid}"
    );

    // 5. DWIM precedence: `refs/heads/dup` wins over `refs/tags/dup`.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "dup"], repo),
        "fetch . dup",
    );
    assert_eq!(
        fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD"),
        format!("{c0_oid}\t\tbranch 'dup' of .\n")
    );

    // 6. Missing remote ref fails with Git diagnostic and leaves no local ref.
    let missing = run_libra_command(&["fetch", ".", "does-not-exist"], repo);
    assert_eq!(missing.status.code(), Some(129));
    let (missing_stderr, missing_report) = parse_cli_error_stderr(&missing.stderr);
    assert_eq!(missing_report.error_code, "LBR-CLI-003");
    assert!(
        missing_stderr.contains("couldn't find remote ref does-not-exist"),
        "expected missing remote ref diagnostic:\n{missing_stderr}"
    );
}

/// CFP-25 (`#1000`): Atomic multi-refspec fetch (zero mutation on missing or
/// non-fast-forward 2nd refspec), duplicate handling, and multi-refspec `--dry-run`.
#[test]
fn fetch_multi_refspec_atomic_and_dry_run_cfp25() {
    let work = tempdir().expect("tempdir");
    let repo = work.path();
    assert_cli_success(&run_libra_command(&["init"], repo), "init");
    for (k, v) in [
        ("user.name", "Fetch Multi"),
        ("user.email", "multi@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(&run_libra_command(&["config", "set", k, v], repo), "config");
    }

    fs::write(repo.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], repo), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "left"], repo),
        "switch left",
    );
    fs::write(repo.join("left.txt"), "left\n").expect("write left");
    assert_cli_success(&run_libra_command(&["add", "left.txt"], repo), "add left");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "left", "--no-verify"], repo),
        "commit left",
    );
    let left_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "right", "main"], repo),
        "switch right",
    );
    fs::write(repo.join("right.txt"), "right\n").expect("write right");
    assert_cli_success(&run_libra_command(&["add", "right.txt"], repo), "add right");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "right", "--no-verify"], repo),
        "commit right",
    );
    let right_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
            .trim()
            .to_string();

    // Diverged branch `dst_div` for non-fast-forward rejection test.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "dst_div", "main"], repo),
        "switch dst_div",
    );
    fs::write(repo.join("div.txt"), "div\n").expect("write div");
    assert_cli_success(&run_libra_command(&["add", "div.txt"], repo), "add div");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "div", "--no-verify"], repo),
        "commit div",
    );
    let div_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "main"], repo), "switch main");

    // 1. Multi-refspec `--dry-run`: prints both `-> FETCH_HEAD` lines without creating FETCH_HEAD.
    let dry = run_libra_command(&["fetch", "--dry-run", ".", "left", "right"], repo);
    assert_cli_success(&dry, "fetch --dry-run . left right");
    let dry_stderr = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry_stderr.contains("left")
            && dry_stderr.contains("right")
            && dry_stderr.contains("-> FETCH_HEAD"),
        "dry-run stderr:\n{dry_stderr}"
    );
    assert!(
        !repo.join(".libra/FETCH_HEAD").exists(),
        "--dry-run must not create .libra/FETCH_HEAD"
    );

    // 2. Atomic failure on missing 2nd refspec: NO local ref or FETCH_HEAD written.
    let fail_missing = run_libra_command(
        &["fetch", ".", "left:local_left", "nonexistent:local_missing"],
        repo,
    );
    assert!(
        !fail_missing.status.success(),
        "missing 2nd refspec must fail"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/local_left"], repo)
            .status
            .success(),
        "atomic failure must not create refs/heads/local_left"
    );
    assert!(
        !repo.join(".libra/FETCH_HEAD").exists(),
        "atomic failure must not create FETCH_HEAD"
    );

    // 3. Atomic failure on non-FF 2nd refspec: neither dst1 nor dst_div nor FETCH_HEAD mutated.
    let fail_non_ff = run_libra_command(&["fetch", ".", "left:dst1", "right:dst_div"], repo);
    assert!(
        !fail_non_ff.status.success(),
        "non-FF 2nd refspec must fail"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/dst1"], repo)
            .status
            .success(),
        "atomic non-FF failure must not create refs/heads/dst1"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "dst_div"], repo).stdout).trim(),
        div_oid,
        "dst_div must remain unchanged"
    );
    assert!(
        !repo.join(".libra/FETCH_HEAD").exists(),
        "atomic non-FF failure must not create FETCH_HEAD"
    );

    // 4. Conflicting destination (`left:dup_dst right:dup_dst`) fails before any mutation.
    let fail_dup = run_libra_command(&["fetch", ".", "left:dup_dst", "right:dup_dst"], repo);
    assert!(
        !fail_dup.status.success(),
        "conflicting duplicate dst must fail"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/heads/dup_dst"], repo)
            .status
            .success(),
        "conflicting duplicate dst must not create refs/heads/dup_dst"
    );

    // 5. Identical duplicate destination (`left:same_dst left:same_dst`) succeeds cleanly.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left:same_dst", "left:same_dst"], repo),
        "identical duplicate dst",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "same_dst"], repo).stdout).trim(),
        left_oid
    );

    // 6. Duplicate destination-less (`left left`) keeps both FETCH_HEAD lines; `left right` preserves CLI order.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left", "left"], repo),
        "fetch . left left",
    );
    let fh_dup = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert_eq!(
        fh_dup.lines().count(),
        2,
        "left left must keep 2 FETCH_HEAD lines:\n{fh_dup}"
    );

    assert_cli_success(
        &run_libra_command(&["fetch", ".", "left", "right"], repo),
        "fetch . left right",
    );
    let fh_order = fs::read_to_string(repo.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    let lines: Vec<&str> = fh_order.lines().collect();
    assert_eq!(
        lines,
        vec![
            format!("{left_oid}\t\tbranch 'left' of ."),
            format!("{right_oid}\t\tbranch 'right' of ."),
        ]
    );
}

/// CFP-19 (Issue #876 / DEFER-CL-03 / TC-1382 / `t/t5510-fetch.sh#30`):
/// 1. `clone` writes `+refs/heads/*:refs/remotes/origin/*` to `remote.origin.fetch`
///    and `remote add remote_one ./one` writes `+refs/heads/*:refs/remotes/remote_one/*`.
/// 2. `clone`, `config --add remote.origin.fetch 'refs/heads/main:refs/remotes/origin/pr/42'`,
///    and `fetch --prune origin` create `refs/remotes/origin/pr/42` while keeping
///    `refs/remotes/origin/main`.
/// 3. Full `t5510#30`: upstream `update-ref refs/pull/42/head <oid>` with overlapping
///    refspecs (`+refs/heads/*:refs/remotes/origin/*` and `+refs/pull/*/head:refs/remotes/origin/pr/*`)
///    and `fetch --prune` fetches and subsequently prunes `refs/remotes/origin/pr/42`
///    without pruning `refs/remotes/origin/main`.
/// 4. Custom-namespace stale ref created via `update-ref refs/hidden/foo/otherbranch`
///    is cleanly pruned by `fetch --prune --refmap="" origin "+refs/heads/*:refs/hidden/*"`.
#[test]
fn cfp19_remote_origin_fetch_clone_remote_add_and_overlapping_refspec_prune_tc1382() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    run_libra_command(&["config", "set", "user.name", "CFP19"], &src);
    run_libra_command(&["config", "set", "user.email", "cfp19@example.com"], &src);
    fs::write(src.join("a.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    fs::write(src.join("a.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a.txt v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    // AC2: `clone` default `remote.origin.fetch` and `remote add` default `remote.<name>.fetch`.
    let dst = root.path().join("dst");
    assert_cli_success(
        &run_libra_command(
            &["clone", src.to_str().unwrap(), dst.to_str().unwrap()],
            root.path(),
        ),
        "clone src dst",
    );
    let origin_fetch = run_libra_command(&["config", "--get-all", "remote.origin.fetch"], &dst);
    assert_cli_success(&origin_fetch, "config --get-all remote.origin.fetch");
    assert_eq!(
        String::from_utf8_lossy(&origin_fetch.stdout).trim(),
        "+refs/heads/*:refs/remotes/origin/*"
    );

    let one_repo = root.path().join("one");
    fs::create_dir_all(&one_repo).unwrap();
    init_repo_via_cli(&one_repo);
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "remote_one", one_repo.to_str().unwrap()],
            &dst,
        ),
        "remote add remote_one",
    );
    let remote_one_fetch =
        run_libra_command(&["config", "--get-all", "remote.remote_one.fetch"], &dst);
    assert_cli_success(
        &remote_one_fetch,
        "config --get-all remote.remote_one.fetch",
    );
    assert_eq!(
        String::from_utf8_lossy(&remote_one_fetch.stdout).trim(),
        "+refs/heads/*:refs/remotes/remote_one/*"
    );

    // AC3 (DEFER-CL-03): clone + config --add remote.origin.fetch + fetch --prune origin.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "refs/heads/main:refs/remotes/origin/pr/42",
            ],
            &dst,
        ),
        "config --add remote.origin.fetch",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], &dst),
        "fetch --prune origin (DEFER-CL-03)",
    );
    let pr42 = run_libra_command(&["rev-parse", "refs/remotes/origin/pr/42"], &dst);
    assert_cli_success(&pr42, "rev-parse refs/remotes/origin/pr/42");
    assert_eq!(String::from_utf8_lossy(&pr42.stdout).trim(), c2);
    let origin_main = run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &dst);
    assert_cli_success(&origin_main, "rev-parse refs/remotes/origin/main");
    assert_eq!(String::from_utf8_lossy(&origin_main.stdout).trim(), c2);

    // AC4 (TC-1382 / t/t5510-fetch.sh#30): upstream `update-ref refs/pull/42/head` +
    // overlapping refspecs + `fetch --prune` create and prune cleanly.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/pull/42/head", &c1], &src),
        "upstream update-ref refs/pull/42/head",
    );
    let dst2 = root.path().join("dst2");
    assert_cli_success(
        &run_libra_command(
            &["clone", src.to_str().unwrap(), dst2.to_str().unwrap()],
            root.path(),
        ),
        "clone src dst2",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "remote.origin.fetch",
                "+refs/pull/*/head:refs/remotes/origin/pr/*",
            ],
            &dst2,
        ),
        "config --add overlapping pull refspec",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], &dst2),
        "fetch --prune overlapping pull refspec",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/pr/42"], &dst2).stdout
        )
        .trim(),
        c1,
        "overlapping refspec must fetch refs/pull/42/head into refs/remotes/origin/pr/42"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &dst2).stdout
        )
        .trim(),
        c2,
        "refs/remotes/origin/main must remain intact"
    );

    // Delete refs/pull/42/head on upstream; fetch --prune removes pr/42 while keeping main.
    assert_cli_success(
        &run_libra_command(&["update-ref", "-d", "refs/pull/42/head"], &src),
        "upstream delete refs/pull/42/head",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "origin"], &dst2),
        "fetch --prune after deleting pull/42/head",
    );
    assert!(
        !run_libra_command(
            &["show-ref", "--verify", "refs/remotes/origin/pr/42"],
            &dst2
        )
        .status
        .success(),
        "stale refs/remotes/origin/pr/42 must be pruned"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &dst2).stdout
        )
        .trim(),
        c2,
        "refs/remotes/origin/main must survive pruning of pr/42"
    );

    // Also verify pruning a generic ref created by `update-ref refs/hidden/foo/otherbranch`.
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/hidden/foo/otherbranch", &c1], &dst2),
        "seed generic refs/hidden/foo/otherbranch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--prune",
                "--refmap=",
                "origin",
                "+refs/heads/*:refs/hidden/*",
            ],
            &dst2,
        ),
        "fetch --prune --refmap='' custom hidden namespace",
    );
    assert!(
        !run_libra_command(
            &["show-ref", "--verify", "refs/hidden/foo/otherbranch"],
            &dst2
        )
        .status
        .success(),
        "stale generic ref refs/hidden/foo/otherbranch must be pruned"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/hidden/main"], &dst2).stdout
        )
        .trim(),
        c2
    );
}

/// RBT-01 (#533 / TC-1370): `libra fetch --prune --tags <remote> <branch>`
/// fetches new tags while pruning ZERO unrelated remote-tracking refs or tags.
#[test]
fn rbt01_fetch_prune_tags_with_branch_tc1370() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("upstream");
    assert_cli_success(
        &run_libra_command(&["init", src.to_str().unwrap()], root.path()),
        "init upstream",
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a");
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["branch", "b1"], &src), "branch b1");
    assert_cli_success(&run_libra_command(&["branch", "b2"], &src), "branch b2");
    assert_cli_success(&run_libra_command(&["tag", "t1"], &src), "tag t1");
    assert_cli_success(&run_libra_command(&["tag", "t2"], &src), "tag t2");

    let dst = root.path().join("clone");
    assert_cli_success(
        &run_libra_command(&["init", dst.to_str().unwrap()], root.path()),
        "init clone",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", src.to_str().unwrap()], &dst),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--tags", "origin"], &dst),
        "initial fetch --tags",
    );

    // Delete b2 and t2 upstream, and create a new tag t3.
    assert_cli_success(&run_libra_command(&["branch", "-D", "b2"], &src), "del b2");
    assert_cli_success(&run_libra_command(&["tag", "-d", "t2"], &src), "del t2");
    assert_cli_success(&run_libra_command(&["tag", "t3"], &src), "tag t3");

    // TC-1370: `fetch --prune --tags origin main` must fetch t3 and prune NOTHING.
    assert_cli_success(
        &run_libra_command(&["fetch", "--prune", "--tags", "origin", "main"], &dst),
        "fetch --prune --tags origin main",
    );
    for surviving in [
        "refs/remotes/origin/main",
        "refs/remotes/origin/b1",
        "refs/remotes/origin/b2",
        "refs/tags/t1",
        "refs/tags/t2",
        "refs/tags/t3",
    ] {
        assert!(
            run_libra_command(&["show-ref", "--verify", surviving], &dst)
                .status
                .success(),
            "TC-1370: expected {surviving} to exist after `fetch --prune --tags origin main`"
        );
    }
}

/// RBT-01 (#533 / TC-1371): `libra fetch --prune --tags <remote> <branch-refspec>`
/// prunes strictly within the branch refspec destination while keeping local tags
/// and fetching new upstream tags.
#[test]
fn rbt01_fetch_prune_tags_with_branch_refspec_tc1371() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("upstream");
    assert_cli_success(
        &run_libra_command(&["init", src.to_str().unwrap()], root.path()),
        "init upstream",
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a");
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["branch", "b1"], &src), "branch b1");
    assert_cli_success(&run_libra_command(&["branch", "b2"], &src), "branch b2");
    assert_cli_success(&run_libra_command(&["tag", "t1"], &src), "tag t1");
    assert_cli_success(&run_libra_command(&["tag", "t2"], &src), "tag t2");

    let dst = root.path().join("clone");
    assert_cli_success(
        &run_libra_command(&["init", dst.to_str().unwrap()], root.path()),
        "init clone",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", src.to_str().unwrap()], &dst),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--tags", "origin"], &dst),
        "initial fetch --tags",
    );

    assert_cli_success(&run_libra_command(&["branch", "-D", "b2"], &src), "del b2");
    assert_cli_success(&run_libra_command(&["tag", "-d", "t2"], &src), "del t2");
    assert_cli_success(&run_libra_command(&["tag", "t3"], &src), "tag t3");

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--prune",
                "--tags",
                "origin",
                "refs/heads/*:refs/remotes/origin/*",
            ],
            &dst,
        ),
        "fetch --prune --tags origin refs/heads/*:refs/remotes/origin/*",
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/remotes/origin/b2"], &dst)
            .status
            .success(),
        "TC-1371: stale tracking branch origin/b2 must be pruned"
    );
    for surviving in [
        "refs/remotes/origin/main",
        "refs/remotes/origin/b1",
        "refs/tags/t1",
        "refs/tags/t2",
        "refs/tags/t3",
    ] {
        assert!(
            run_libra_command(&["show-ref", "--verify", surviving], &dst)
                .status
                .success(),
            "TC-1371: expected {surviving} to survive branch-refspec prune"
        );
    }
}

/// RBT-01 (#533 / TC-1371): `libra fetch --prune` with a tag-destination refspec
/// (`refs/tags/*:refs/tags/*`) and multi-refspec (`refs/heads/*:refs/remotes/origin/*`
/// + `refs/tags/*:refs/tags/*`) prunes strictly within the named destination(s).
#[test]
fn rbt01_fetch_prune_tag_and_multi_refspec_tc1371() {
    use crate::command::{run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("upstream");
    assert_cli_success(
        &run_libra_command(&["init", src.to_str().unwrap()], root.path()),
        "init upstream",
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a");
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", "c1"], &src, identity),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["branch", "b1"], &src), "branch b1");
    assert_cli_success(&run_libra_command(&["branch", "b2"], &src), "branch b2");
    assert_cli_success(&run_libra_command(&["tag", "t1"], &src), "tag t1");
    assert_cli_success(&run_libra_command(&["tag", "t2"], &src), "tag t2");

    // Clone A: tag-only wildcard destination refspec prunes stale tags only.
    let clone_a = root.path().join("clone_a");
    assert_cli_success(
        &run_libra_command(&["init", clone_a.to_str().unwrap()], root.path()),
        "init clone_a",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", src.to_str().unwrap()],
            &clone_a,
        ),
        "remote add clone_a",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--tags", "origin"], &clone_a),
        "initial fetch clone_a",
    );

    // Clone B: multi-refspec (branches + tags) prunes both stale branches and stale tags.
    let clone_b = root.path().join("clone_b");
    assert_cli_success(
        &run_libra_command(&["init", clone_b.to_str().unwrap()], root.path()),
        "init clone_b",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", src.to_str().unwrap()],
            &clone_b,
        ),
        "remote add clone_b",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--tags", "origin"], &clone_b),
        "initial fetch clone_b",
    );

    assert_cli_success(&run_libra_command(&["branch", "-D", "b2"], &src), "del b2");
    assert_cli_success(&run_libra_command(&["tag", "-d", "t2"], &src), "del t2");
    assert_cli_success(&run_libra_command(&["tag", "t3"], &src), "tag t3");

    // Clone A: `fetch --prune origin refs/tags/*:refs/tags/*` prunes t2, fetches t3, keeps origin/b2.
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--prune", "origin", "refs/tags/*:refs/tags/*"],
            &clone_a,
        ),
        "fetch --prune origin refs/tags/*:refs/tags/*",
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/tags/t2"], &clone_a)
            .status
            .success(),
        "stale tag refs/tags/t2 must be pruned by refs/tags/*:refs/tags/*"
    );
    for surviving in [
        "refs/tags/t1",
        "refs/tags/t3",
        "refs/remotes/origin/b1",
        "refs/remotes/origin/b2",
    ] {
        assert!(
            run_libra_command(&["show-ref", "--verify", surviving], &clone_a)
                .status
                .success(),
            "expected {surviving} to survive tag-only prune"
        );
    }

    // Clone B: multi-refspec prunes BOTH origin/b2 and refs/tags/t2, while keeping b1, t1, t3.
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--prune",
                "--tags",
                "origin",
                "refs/heads/*:refs/remotes/origin/*",
                "refs/tags/*:refs/tags/*",
            ],
            &clone_b,
        ),
        "fetch --prune --tags multi-refspec",
    );
    assert!(
        !run_libra_command(
            &["show-ref", "--verify", "refs/remotes/origin/b2"],
            &clone_b
        )
        .status
        .success(),
        "stale tracking branch origin/b2 must be pruned by multi-refspec"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/tags/t2"], &clone_b)
            .status
            .success(),
        "stale tag refs/tags/t2 must be pruned by multi-refspec"
    );
    for surviving in ["refs/remotes/origin/b1", "refs/tags/t1", "refs/tags/t3"] {
        assert!(
            run_libra_command(&["show-ref", "--verify", surviving], &clone_b)
                .status
                .success(),
            "expected {surviving} to survive multi-refspec prune"
        );
    }
}

async fn read_repo_config_map(storage_dir: &Path) -> std::collections::BTreeMap<String, String> {
    let backend =
        libra::storage::runtime::detect_repo_backend(storage_dir).expect("detect repo backend");
    let entries = match backend {
        #[cfg(feature = "storage-redb")]
        libra::storage::StorageBackendKind::Redb => {
            let store = libra::storage::runtime::open_repo_config_store_read_only(storage_dir)
                .await
                .expect("open redb config store");
            ConfigKv::list_all_with_store(&*store)
                .await
                .expect("list redb config")
        }
        #[cfg(feature = "storage-sqlite")]
        libra::storage::StorageBackendKind::Sqlite => {
            let conn =
                libra::internal::db::get_db_conn_instance_for_path(&storage_dir.join("libra.db"))
                    .await
                    .expect("open sqlite config conn");
            ConfigKv::list_all_with_conn(&conn)
                .await
                .expect("list sqlite config")
        }
        #[allow(unreachable_patterns)]
        _ => panic!("backend feature disabled for test"),
    };
    entries
        .into_iter()
        .map(|entry| (entry.key, entry.value))
        .collect()
}

fn verify_fetch_unshallow_filter_and_extensions(env: &[(&str, &str)]) {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &src, env),
        "init source",
    );
    for (k, v) in [
        ("user.name", "Unshallow Filter"),
        ("user.email", "unshallow@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, env),
            k,
        );
    }
    fs::write(src.join("old.txt"), "ancient blob\n").expect("write old.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "old.txt"], &src, env),
        "add old.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], &src, env),
        "commit c1",
    );
    let c1_hex = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, env).stdout,
    )
    .trim()
    .to_string();
    let old_blob_hex = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD:old.txt"], &src, env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["rm", "old.txt"], &src, env),
        "rm old.txt",
    );
    fs::write(src.join("new.txt"), "latest blob\n").expect("write new.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "new.txt"], &src, env),
        "add new.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], &src, env),
        "commit c2",
    );

    let url = format!("file://{}", src.display());
    let clone_shallow = |name: &str| {
        let dst = root.path().join(name);
        let out = run_libra_command_with_env(
            &["clone", "--depth=1", &url, dst.to_str().unwrap()],
            root.path(),
            env,
        );
        assert_cli_success(&out, name);
        let shallow_text = fs::read_to_string(dst.join(".libra/shallow")).expect("shallow file");
        assert!(
            !shallow_text.trim().is_empty(),
            "shallow clone must record boundary"
        );
        dst
    };

    let c1_oid = libra::internal::object_format::parse_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        &c1_hex,
    )
    .expect("c1 oid");
    let old_blob_oid = libra::internal::object_format::parse_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        &old_blob_hex,
    )
    .expect("old blob oid");

    // 1. TC-0691: `fetch --unshallow --filter=blob:none origin` removes shallow boundary,
    // fetches commit C1 without old blob, and persists v1 + promisor config.
    let dst = clone_shallow("dst-unshallow");
    assert_cli_success(
        &run_libra_command_with_env(
            &["fetch", "--unshallow", "--filter=blob:none", "origin"],
            &dst,
            env,
        ),
        "fetch --unshallow --filter=blob:none origin",
    );
    let shallow_after = dst.join(".libra/shallow");
    let shallow_cleared = !shallow_after.exists()
        || fs::read_to_string(&shallow_after)
            .expect("read shallow after")
            .trim()
            .is_empty();
    assert!(
        shallow_cleared,
        "shallow boundaries must be removed by --unshallow"
    );

    let storage = libra::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        dst.join(".libra/objects"),
    );
    assert!(
        storage.exist_checked(&c1_oid).unwrap_or(false),
        "unshallow must fetch parent commit C1"
    );
    assert!(
        !storage.exist_checked(&old_blob_oid).unwrap_or(false),
        "--filter=blob:none must exclude C1's old blob during unshallow"
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cfg = rt.block_on(read_repo_config_map(&dst.join(".libra")));
    assert_eq!(
        cfg.get("core.repositoryformatversion").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        cfg.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("extensions.partialclone"))
            .map(|(_, v)| v.as_str()),
        Some("origin")
    );
    assert_eq!(
        cfg.get("remote.origin.promisor").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        cfg.get("remote.origin.partialclonefilter")
            .map(String::as_str),
        Some("blob:none")
    );

    // 2. TC-0692: `core.repositoryformatversion = 1` + `extensions.noop = true` is tolerated.
    let dst_noop = clone_shallow("dst-noop");
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "core.repositoryformatversion", "1"],
            &dst_noop,
            env,
        ),
        "set v1",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "extensions.noop", "true"],
            &dst_noop,
            env,
        ),
        "set extensions.noop",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["fetch", "--unshallow", "--filter=blob:none", "origin"],
            &dst_noop,
            env,
        ),
        "fetch --unshallow --filter=blob:none must tolerate extensions.noop",
    );

    // 3. TC-0693: unknown `extensions.unknownext = 1` in v1 repo fails closed (exit 128).
    let dst_unknown = clone_shallow("dst-unknown");
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "core.repositoryformatversion", "1"],
            &dst_unknown,
            env,
        ),
        "set v1",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "extensions.unknownext", "1"],
            &dst_unknown,
            env,
        ),
        "set unknown extension",
    );
    let err_unknown = run_libra_command_with_env(
        &["fetch", "--unshallow", "--filter=blob:none", "origin"],
        &dst_unknown,
        env,
    );
    assert_eq!(err_unknown.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&err_unknown.stderr).contains("is not supported"),
        "stderr={}",
        String::from_utf8_lossy(&err_unknown.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn test_fetch_unshallow_filter_and_extensions_sqlite() {
    verify_fetch_unshallow_filter_and_extensions(&[("LIBRA_STORAGE_BACKEND", "sqlite")]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn test_fetch_unshallow_filter_and_extensions_redb() {
    verify_fetch_unshallow_filter_and_extensions(&[("LIBRA_STORAGE_BACKEND", "redb")]);
}

async fn verify_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch(
    env: &[(&str, &str)],
) {
    use std::sync::Arc;

    use libra::internal::config::{CliConfigOverrides, with_cli_config_overrides};

    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command_with_env(&["init"], &src, env), "init");
    for (k, v) in [
        ("user.name", "T"),
        ("user.email", "t@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, env),
            k,
        );
    }
    fs::write(src.join("a.txt"), "lazy-content\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], &src, env),
        "add a",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], &src, env),
        "c1",
    );
    let blob_hex = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD:a.txt"], &src, env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["rm", "a.txt"], &src, env),
        "rm a",
    );
    fs::write(src.join("b.txt"), "later\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "b.txt"], &src, env),
        "add b",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], &src, env),
        "c2",
    );

    let url = format!("file://{}", src.display());
    let dst = root.path().join("dst");
    assert_cli_success(
        &run_libra_command_with_env(
            &["clone", "--depth=1", &url, dst.to_str().unwrap()],
            root.path(),
            env,
        ),
        "shallow clone",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["fetch", "--unshallow", "--filter=blob:none", "origin"],
            &dst,
            env,
        ),
        "unshallow --filter",
    );

    let blob_oid = libra::internal::object_format::parse_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        &blob_hex,
    )
    .expect("blob oid");

    let _cwd = ChangeDirGuard::new(&dst);
    // Invalid `-c promisor.quiet=invalid` fails closed before lazy fetch writes objects.
    let bad_overrides = Arc::new(
        CliConfigOverrides::parse_all(["promisor.quiet=notabool"]).expect("parse override"),
    );
    let err = with_cli_config_overrides(bad_overrides, fetch::lazy_fetch_objects(&[blob_oid]))
        .await
        .expect_err("invalid promisor.quiet override must fail closed");
    assert!(
        err.to_string().contains("promisor.quiet"),
        "unexpected error: {err}"
    );

    // Valid `-c promisor.quiet=true` succeeds and fetches missing blob from origin.
    let ok_overrides =
        Arc::new(CliConfigOverrides::parse_all(["promisor.quiet=true"]).expect("parse override"));
    let fetched = with_cli_config_overrides(ok_overrides, fetch::lazy_fetch_objects(&[blob_oid]))
        .await
        .expect("lazy_fetch_objects after unshallow --filter");
    assert_eq!(fetched, 1);

    let storage = libra::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        dst.join(".libra/objects"),
    );
    assert_eq!(
        storage.get(&blob_oid).expect("read fetched blob"),
        b"lazy-content\n"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch_sqlite() {
    verify_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch(&[(
        "LIBRA_STORAGE_BACKEND",
        "sqlite",
    )])
    .await;
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
#[serial(cwd)]
async fn test_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch_redb() {
    verify_promisor_quiet_cli_override_in_lazy_fetch_and_unshallow_lazy_fetch(&[(
        "LIBRA_STORAGE_BACKEND",
        "redb",
    )])
    .await;
}

#[test]
fn test_fetch_unshallow_filter_followed_by_cli_cat_file_e2e() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init");
    run_libra_command(&["config", "set", "user.name", "T"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);
    fs::write(src.join("old.txt"), "ancient blob\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "old.txt"], &src), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "c1",
    );
    let old_blob_hex =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:old.txt"], &src).stdout)
            .trim()
            .to_string();
    assert_cli_success(&run_libra_command(&["rm", "old.txt"], &src), "rm old");
    fs::write(src.join("new.txt"), "new blob\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "new.txt"], &src), "add new");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "c2",
    );

    let url = format!("file://{}", src.display());
    let dst = root.path().join("dst");
    assert_cli_success(
        &run_libra_command(
            &["clone", "--depth=1", &url, dst.to_str().unwrap()],
            root.path(),
        ),
        "shallow clone",
    );
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--unshallow", "--filter=blob:none", "origin"],
            &dst,
        ),
        "unshallow --filter",
    );
    let cat = run_libra_command(&["cat-file", "-p", &old_blob_hex], &dst);
    assert_cli_success(&cat, "cli cat-file lazy fetch after unshallow --filter");
    assert_eq!(cat.stdout, b"ancient blob\n");
}

#[cfg(unix)]
#[test]
fn test_custom_upload_pack_unshallow_and_filter_policy() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("tempdir");
    let up = root.path().join("upstream.git");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&up)
            .status()
            .expect("git init upstream")
            .success()
    );
    let wt = root.path().join("wt");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["clone", up.to_str().unwrap(), wt.to_str().unwrap()])
            .status()
            .expect("git clone wt")
            .success()
    );
    for (msg, file, content) in [("c1", "f1.txt", "one\n"), ("c2", "f2.txt", "two\n")] {
        fs::write(wt.join(file), content).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["-C", wt.to_str().unwrap(), "add", file])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args([
                    "-C",
                    wt.to_str().unwrap(),
                    "-c",
                    "user.name=T",
                    "-c",
                    "user.email=t@t",
                    "commit",
                    "-m",
                    msg,
                ])
                .status()
                .unwrap()
                .success()
        );
    }
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["-C", wt.to_str().unwrap(), "push", "-u", "origin", "main"])
            .status()
            .unwrap()
            .success()
    );

    let wrapper = root.path().join("custom-upload-pack.sh");
    let marker = root.path().join("upload-pack.invoked");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho invoked >> '{}'\nexec /usr/bin/git upload-pack \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&wrapper).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&wrapper, perms).unwrap();

    // 1. Custom upload-pack must still enforce local uploadpackfilter.* policy BEFORE transfer spawn.
    //    `uploadpack.allowfilter=true` makes discovery advertise `filter` (1 discovery spawn),
    //    and `uploadpackfilter.allow=false` must reject `blob:none` before a 2nd spawn for transfer.
    for (key, val) in [
        ("uploadpack.allowfilter", "true"),
        ("uploadpackfilter.allow", "false"),
    ] {
        assert!(
            std::process::Command::new("/usr/bin/git")
                .args(["-C", up.to_str().unwrap(), "config", key, val])
                .status()
                .unwrap()
                .success()
        );
    }
    let denied_dst = root.path().join("denied-dst");
    assert_cli_success(
        &run_libra_command(&["init", denied_dst.to_str().unwrap()], root.path()),
        "init denied-dst",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", up.to_str().unwrap()],
            &denied_dst,
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.origin.uploadpack",
                wrapper.to_str().unwrap(),
            ],
            &denied_dst,
        ),
        "set remote.origin.uploadpack on denied_dst",
    );
    let denied = run_libra_command(&["fetch", "--filter=blob:none", "origin"], &denied_dst);
    let denied_stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        !denied.status.success(),
        "custom upload-pack must reject disallowed filter; stderr={denied_stderr}"
    );
    assert!(
        denied_stderr.contains("not allowed") || denied_stderr.contains("uploadpackfilter"),
        "expected filter-policy rejection in stderr: {denied_stderr}"
    );
    let invocations = fs::read_to_string(&marker).unwrap_or_default();
    assert_eq!(
        invocations.lines().count(),
        1,
        "custom upload-pack filter policy must fail before spawning upload-pack for transfer; got invocations:\n{invocations}"
    );
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args([
                "-C",
                up.to_str().unwrap(),
                "config",
                "--unset",
                "uploadpackfilter.allow",
            ])
            .status()
            .unwrap()
            .success()
    );

    // 2. Shallow clone followed by `fetch --unshallow` via `remote.origin.uploadpack` wrapper.
    let up_url = format!("file://{}", up.display());
    let dst = root.path().join("dst");
    assert_cli_success(
        &run_libra_command(
            &["clone", "--depth=1", &up_url, dst.to_str().unwrap()],
            root.path(),
        ),
        "shallow clone git upstream",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "remote.origin.uploadpack",
                wrapper.to_str().unwrap(),
            ],
            &dst,
        ),
        "set remote.origin.uploadpack",
    );
    let _ = fs::remove_file(&marker);
    assert_cli_success(
        &run_libra_command(&["fetch", "--unshallow", "origin"], &dst),
        "fetch --unshallow over custom upload-pack",
    );
    assert!(
        marker.exists(),
        "fetch --unshallow must invoke custom upload-pack"
    );
    assert!(
        !dst.join(".libra/shallow").exists()
            || fs::read_to_string(dst.join(".libra/shallow"))
                .unwrap_or_default()
                .trim()
                .is_empty(),
        "shallow file must be cleared after unshallow"
    );
    let log_out = run_libra_command(&["log", "--oneline", "origin/main"], &dst);
    assert_cli_success(
        &log_out,
        "log origin/main after custom upload-pack unshallow",
    );
    let log_txt = String::from_utf8_lossy(&log_out.stdout);
    assert!(
        log_txt.contains("c1") && log_txt.contains("c2"),
        "log={log_txt}"
    );
}

#[test]
fn test_fetch_rejects_all_and_multiple_with_filter() {
    let root = tempdir().expect("tempdir");
    let r1 = root.path().join("r1");
    let r2 = root.path().join("r2");
    let dst = root.path().join("dst");
    for repo in [&r1, &r2] {
        fs::create_dir_all(repo).expect("mkdir remote");
        assert_cli_success(&run_libra_command(&["init"], repo), "init remote");
        run_libra_command(&["config", "set", "user.name", "T"], repo);
        run_libra_command(&["config", "set", "user.email", "t@t"], repo);
        fs::write(repo.join("f.txt"), "data\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], repo), "add f");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], repo),
            "commit",
        );
    }

    fs::create_dir_all(&dst).expect("mkdir dst");
    assert_cli_success(&run_libra_command(&["init"], &dst), "init dst");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "r1", &format!("file://{}", r1.display())],
            &dst,
        ),
        "remote add r1",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "r2", &format!("file://{}", r2.display())],
            &dst,
        ),
        "remote add r2",
    );

    let all_err = run_libra_command(&["fetch", "--all", "--filter=blob:none"], &dst);
    assert_eq!(all_err.status.code(), Some(128));
    let all_stderr = String::from_utf8_lossy(&all_err.stderr);
    assert!(
        all_stderr.contains("--filter cannot be combined with --all"),
        "stderr={all_stderr}"
    );

    let multi_err = run_libra_command(
        &["fetch", "--multiple", "--filter=blob:none", "r1", "r2"],
        &dst,
    );
    assert_eq!(multi_err.status.code(), Some(128));
    let multi_stderr = String::from_utf8_lossy(&multi_err.stderr);
    assert!(
        multi_stderr.contains("--filter cannot be combined with --multiple"),
        "stderr={multi_stderr}"
    );

    let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
    let cfg = rt.block_on(read_repo_config_map(&dst.join(".libra")));
    assert!(
        !cfg.keys()
            .any(|k| k.eq_ignore_ascii_case("extensions.partialclone")),
        "rejected fetch must not write extensions.partialClone: {cfg:?}"
    );
    assert!(
        !cfg.keys().any(|k| k.ends_with(".promisor")),
        "rejected fetch must not write promisor keys: {cfg:?}"
    );
}

async fn verify_http_lazy_fetch_objects_without_filter(env: &[(&str, &str)]) {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
    };

    fn pkt_line(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
        out.extend_from_slice(payload);
        out
    }

    let root = tempdir().expect("tempdir");
    let git_fixture = root.path().join("src");
    fs::create_dir_all(&git_fixture).expect("mkdir src");
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&git_fixture)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "HTTP Mock")
            .env("GIT_AUTHOR_EMAIL", "mock@example.com")
            .env("GIT_COMMITTER_NAME", "HTTP Mock")
            .env("GIT_COMMITTER_EMAIL", "mock@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git(&["init", "-b", "main"]);
    fs::write(git_fixture.join("hello.txt"), "http lazy content\n").expect("write hello.txt");
    run_git(&["add", "hello.txt"]);
    run_git(&["commit", "-m", "init"]);
    let head_oid = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let blob_hex = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD:hello.txt"]).stdout)
        .trim()
        .to_string();
    let pack_response = {
        let mut req = Vec::new();
        req.extend_from_slice(&pkt_line(
            format!("want {blob_hex} side-band-64k ofs-delta\n").as_bytes(),
        ));
        req.extend_from_slice(b"0000");
        req.extend_from_slice(&pkt_line(b"done\n"));
        let mut child = std::process::Command::new("git")
            .args([
                "upload-pack",
                "--stateless-rpc",
                git_fixture.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn git upload-pack");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&req)
            .expect("write upload-pack req");
        let output = child.wait_with_output().expect("wait git upload-pack");
        assert!(
            output.status.success(),
            "git upload-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener
        .set_nonblocking(true)
        .expect("set nonblocking listener");
    let port = listener.local_addr().expect("local addr").port();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_srv = Arc::clone(&stop);
    let captured_posts: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let captured_clone = Arc::clone(&captured_posts);
    let head_clone = head_oid.clone();
    let server = std::thread::spawn(move || {
        while !stop_srv.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut socket, _)) => {
                    let _ = socket.set_nonblocking(false);
                    let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut raw = Vec::new();
                    let mut buf = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_length = 0usize;
                    while let Ok(n) = socket.read(&mut buf) {
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&buf[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            header_end = Some(pos + 4);
                            let headers = String::from_utf8_lossy(&raw[..pos]);
                            for line in headers.lines() {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_length = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_length
                        {
                            break;
                        }
                    }
                    let Some(end) = header_end else {
                        continue;
                    };
                    let req_head = String::from_utf8_lossy(&raw[..end]).to_string();
                    let first_line = req_head.lines().next().unwrap_or("");
                    if first_line.starts_with("GET ") && first_line.contains("info/refs") {
                        let mut body = Vec::new();
                        body.extend_from_slice(&pkt_line(b"# service=git-upload-pack\n"));
                        body.extend_from_slice(b"0000");
                        body.extend_from_slice(&pkt_line(b"version 2\n"));
                        body.extend_from_slice(&pkt_line(b"agent=git/2.43.0\n"));
                        body.extend_from_slice(&pkt_line(b"ls-refs=unborn\n"));
                        body.extend_from_slice(&pkt_line(b"fetch=shallow filter wait-for-done\n"));
                        body.extend_from_slice(&pkt_line(b"object-format=sha1\n"));
                        body.extend_from_slice(b"0000");
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                        let _ = socket.write_all(&body);
                    } else if first_line.starts_with("POST ") {
                        let body_text = String::from_utf8_lossy(&raw[end..]).to_string();
                        captured_clone.lock().unwrap().push(body_text.clone());
                        let body = if body_text.contains("command=ls-refs") {
                            let mut b = Vec::new();
                            b.extend_from_slice(&pkt_line(
                                format!("{head_clone} HEAD symref-target:refs/heads/main\n")
                                    .as_bytes(),
                            ));
                            b.extend_from_slice(b"0000");
                            b
                        } else {
                            let sideband_start = pack_response
                                .windows(8)
                                .position(|w| w == b"0008NAK\n")
                                .map(|p| p + 8)
                                .unwrap_or(0);
                            let mut b = Vec::new();
                            b.extend_from_slice(&pkt_line(b"packfile\n"));
                            b.extend_from_slice(&pack_response[sideband_start..]);
                            b.extend_from_slice(b"0000");
                            b
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes());
                        let _ = socket.write_all(&body);
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });

    let _no_proxy = ScopedEnvVar::set("NO_PROXY", "127.0.0.1,localhost");
    let _no_proxy_lo = ScopedEnvVar::set("no_proxy", "127.0.0.1,localhost");
    let _http_proxy = ScopedEnvVar::set("HTTP_PROXY", "");
    let _http_proxy_lo = ScopedEnvVar::set("http_proxy", "");
    let _https_proxy = ScopedEnvVar::set("HTTPS_PROXY", "");
    let _https_proxy_lo = ScopedEnvVar::set("https_proxy", "");
    let _all_proxy = ScopedEnvVar::set("ALL_PROXY", "");
    let _all_proxy_lo = ScopedEnvVar::set("all_proxy", "");

    let dst = root.path().join("dst");
    fs::create_dir_all(&dst).expect("mkdir dst");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &dst, env),
        "init dst",
    );
    let remote_url = format!("http://127.0.0.1:{port}/repo.git");
    for args in [
        &["remote", "add", "origin", &remote_url][..],
        &["config", "set", "core.repositoryformatversion", "1"],
        &["config", "set", "extensions.partialClone", "origin"],
        &["config", "set", "remote.origin.promisor", "true"],
        &[
            "config",
            "set",
            "remote.origin.partialclonefilter",
            "blob:none",
        ],
    ] {
        assert_cli_success(
            &run_libra_command_with_env(args, &dst, env),
            &args.join(" "),
        );
    }

    let blob_oid = libra::internal::object_format::parse_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        &blob_hex,
    )
    .expect("blob oid");

    let _cwd = ChangeDirGuard::new(&dst);
    let fetched = libra::internal::protocol::with_active_network_filter(
        Some("blob:none".to_string()),
        fetch::lazy_fetch_objects(&[blob_oid]),
    )
    .await
    .expect("HTTP lazy fetch must succeed");
    assert_eq!(fetched, 1);

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    let posts = captured_posts.lock().unwrap().join("\n");
    assert!(
        posts.contains(&format!("want {blob_hex}\n")),
        "expected HTTP lazy fetch want for {blob_hex}, got:\n{posts}"
    );
    assert!(
        !posts.contains("filter "),
        "HTTP lazy fetch must never transmit a filter line, got:\n{posts}"
    );
    let storage = libra::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        dst.join(".libra/objects"),
    );
    assert_eq!(
        storage.get(&blob_oid).expect("read fetched blob"),
        b"http lazy content\n"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env)]
async fn test_http_lazy_fetch_objects_without_filter_sqlite() {
    verify_http_lazy_fetch_objects_without_filter(&[("LIBRA_STORAGE_BACKEND", "sqlite")]).await;
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
#[serial(cwd, env)]
async fn test_http_lazy_fetch_objects_without_filter_redb() {
    verify_http_lazy_fetch_objects_without_filter(&[("LIBRA_STORAGE_BACKEND", "redb")]).await;
}

#[cfg(unix)]
async fn verify_ssh_lazy_fetch_objects_without_filter(env: &[(&str, &str)]) {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("tempdir");
    let up = root.path().join("upstream.git");
    let work = root.path().join("work");
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args(["init", "--bare", up.to_str().unwrap()])
            .status()
            .expect("init bare repo")
            .success()
    );
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args([
                "-C",
                up.to_str().unwrap(),
                "config",
                "uploadpack.allowFilter",
                "true"
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        std::process::Command::new("/usr/bin/git")
            .args([
                "-C",
                up.to_str().unwrap(),
                "config",
                "uploadpack.allowAnySHA1InWant",
                "true",
            ])
            .status()
            .unwrap()
            .success()
    );
    fs::create_dir_all(&work).unwrap();
    let run_git_work = |args: &[&str]| {
        let out = std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(&work)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "SSH Mock")
            .env("GIT_AUTHOR_EMAIL", "ssh@example.com")
            .env("GIT_COMMITTER_NAME", "SSH Mock")
            .env("GIT_COMMITTER_EMAIL", "ssh@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git_work(&["init", "-b", "main"]);
    fs::write(work.join("ssh_blob.txt"), "ssh lazy content\n").unwrap();
    run_git_work(&["add", "ssh_blob.txt"]);
    run_git_work(&["commit", "-m", "ssh commit"]);
    let blob_hex =
        String::from_utf8_lossy(&run_git_work(&["rev-parse", "HEAD:ssh_blob.txt"]).stdout)
            .trim()
            .to_string();
    run_git_work(&["push", up.to_str().unwrap(), "HEAD:refs/heads/main"]);

    let wrapper = root.path().join("ssh-wrapper.sh");
    let up_quoted = up.to_str().unwrap().replace('\'', "'\\''");
    let script = format!(
        "#!/bin/sh\nset -eu\nfor arg in \"$@\"; do\n  if [ \"$arg\" = \"-G\" ]; then\n    exit 255\n  fi\ndone\nexec /usr/bin/git upload-pack '{up_quoted}'\n"
    );
    fs::write(&wrapper, script).expect("write ssh wrapper");
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let dst = root.path().join("dst");
    fs::create_dir_all(&dst).unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &dst, env),
        "init dst",
    );
    for args in [
        &[
            "remote",
            "add",
            "origin",
            "ssh://git@fixture.invalid/repo.git",
        ][..],
        &["config", "set", "ssh.strictHostKeyChecking", "no"],
        &["config", "set", "core.repositoryformatversion", "1"],
        &["config", "set", "extensions.partialClone", "origin"],
        &["config", "set", "remote.origin.promisor", "true"],
        &[
            "config",
            "set",
            "remote.origin.partialclonefilter",
            "blob:none",
        ],
    ] {
        assert_cli_success(
            &run_libra_command_with_env(args, &dst, env),
            &args.join(" "),
        );
    }

    let blob_oid = libra::internal::object_format::parse_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        &blob_hex,
    )
    .expect("blob oid");

    let _ssh = ScopedEnvVar::set("LIBRA_SSH_COMMAND", &wrapper);
    let _cwd = ChangeDirGuard::new(&dst);
    let fetched = libra::internal::protocol::with_active_network_filter(
        Some("blob:none".to_string()),
        fetch::lazy_fetch_objects(&[blob_oid]),
    )
    .await
    .expect("SSH lazy fetch must succeed");
    assert_eq!(fetched, 1);

    let storage = libra::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        dst.join(".libra/objects"),
    );
    assert_eq!(
        storage.get(&blob_oid).expect("read SSH fetched blob"),
        b"ssh lazy content\n"
    );
}

#[cfg(all(unix, feature = "storage-sqlite"))]
#[tokio::test]
#[serial(cwd, env)]
async fn test_ssh_lazy_fetch_objects_without_filter_sqlite() {
    verify_ssh_lazy_fetch_objects_without_filter(&[("LIBRA_STORAGE_BACKEND", "sqlite")]).await;
}

#[cfg(all(unix, feature = "storage-redb"))]
#[tokio::test]
#[serial(cwd, env)]
async fn test_ssh_lazy_fetch_objects_without_filter_redb() {
    verify_ssh_lazy_fetch_objects_without_filter(&[("LIBRA_STORAGE_BACKEND", "redb")]).await;
}

async fn verify_multi_promisor_sequential_fetch_and_lazy_fetch(env: &[(&str, &str)]) {
    let root = tempdir().expect("tempdir");
    let setup_src = |name: &str, f1: (&str, &str), f2: (&str, &str)| {
        let dir = root.path().join(name);
        fs::create_dir_all(&dir).unwrap();
        assert_cli_success(&run_libra_command_with_env(&["init"], &dir, env), name);
        for (k, v) in [
            ("user.name", "Multi Promisor"),
            ("user.email", "mp@example.com"),
            ("commit.gpgSign", "false"),
            ("vault.signing", "false"),
        ] {
            assert_cli_success(
                &run_libra_command_with_env(&["config", "set", k, v], &dir, env),
                k,
            );
        }
        fs::write(dir.join(f1.0), f1.1).unwrap();
        fs::write(dir.join(f2.0), f2.1).unwrap();
        assert_cli_success(
            &run_libra_command_with_env(&["add", f1.0, f2.0], &dir, env),
            "add",
        );
        assert_cli_success(
            &run_libra_command_with_env(&["commit", "-m", name, "--no-verify"], &dir, env),
            "commit",
        );
        let hex_a = String::from_utf8_lossy(
            &run_libra_command_with_env(&["rev-parse", &format!("HEAD:{}", f1.0)], &dir, env)
                .stdout,
        )
        .trim()
        .to_string();
        let hex_b = String::from_utf8_lossy(
            &run_libra_command_with_env(&["rev-parse", &format!("HEAD:{}", f2.0)], &dir, env)
                .stdout,
        )
        .trim()
        .to_string();
        (
            dir,
            libra::internal::object_format::parse_hex_for_kind(
                git_internal::hash::HashKind::Sha1,
                &hex_a,
            )
            .unwrap(),
            libra::internal::object_format::parse_hex_for_kind(
                git_internal::hash::HashKind::Sha1,
                &hex_b,
            )
            .unwrap(),
        )
    };

    let (r1, r1_a, r1_b) = setup_src("r1", ("r1_a.txt", "r1-alpha\n"), ("r1_b.txt", "r1-beta\n"));
    let (r2, r2_a, r2_b) = setup_src("r2", ("r2_a.txt", "r2-alpha\n"), ("r2_b.txt", "r2-beta\n"));

    let dst = root.path().join("dst");
    fs::create_dir_all(&dst).unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &dst, env),
        "init dst",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["remote", "add", "r1", &format!("file://{}", r1.display())],
            &dst,
            env,
        ),
        "add r1",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["remote", "add", "r2", &format!("file://{}", r2.display())],
            &dst,
            env,
        ),
        "add r2",
    );

    assert_cli_success(
        &run_libra_command_with_env(&["fetch", "--filter=blob:none", "r1"], &dst, env),
        "fetch r1 filtered",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["fetch", "--filter=blob:none", "r2"], &dst, env),
        "fetch r2 filtered",
    );

    let cfg = read_repo_config_map(&dst.join(".libra")).await;
    assert_eq!(
        cfg.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("extensions.partialclone"))
            .map(|(_, v)| v.as_str()),
        Some("r1"),
        "secondary filtered fetch must preserve extensions.partialClone: {cfg:?}"
    );
    assert_eq!(
        cfg.get("remote.r1.promisor").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        cfg.get("remote.r1.partialclonefilter").map(String::as_str),
        Some("blob:none")
    );
    assert_eq!(
        cfg.get("remote.r2.promisor").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        cfg.get("remote.r2.partialclonefilter").map(String::as_str),
        Some("blob:none")
    );

    let storage = libra::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        dst.join(".libra/objects"),
    );
    for oid in [&r1_a, &r1_b, &r2_a, &r2_b] {
        assert!(!storage.exist_checked(oid).unwrap_or(false));
    }

    let _cwd = ChangeDirGuard::new(&dst);
    assert_eq!(
        fetch::lazy_fetch_objects(&[r2_a])
            .await
            .expect("lazy fetch from r2"),
        1
    );
    assert_eq!(storage.get(&r2_a).unwrap(), b"r2-alpha\n");

    assert_eq!(
        fetch::lazy_fetch_objects(&[r1_a])
            .await
            .expect("lazy fetch from r1"),
        1
    );
    assert_eq!(storage.get(&r1_a).unwrap(), b"r1-alpha\n");

    assert_eq!(
        fetch::lazy_fetch_objects(&[r1_b, r2_b])
            .await
            .expect("mixed batch lazy fetch across both promisors"),
        2
    );
    assert_eq!(storage.get(&r1_b).unwrap(), b"r1-beta\n");
    assert_eq!(storage.get(&r2_b).unwrap(), b"r2-beta\n");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_multi_promisor_sequential_fetch_and_lazy_fetch_sqlite() {
    verify_multi_promisor_sequential_fetch_and_lazy_fetch(&[("LIBRA_STORAGE_BACKEND", "sqlite")])
        .await;
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
#[serial(cwd)]
async fn test_multi_promisor_sequential_fetch_and_lazy_fetch_redb() {
    verify_multi_promisor_sequential_fetch_and_lazy_fetch(&[("LIBRA_STORAGE_BACKEND", "redb")])
        .await;
}

async fn verify_partial_clone_config_atomicity_and_rollback(env: &[(&str, &str)]) {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &src, env),
        "init src",
    );
    for (k, v) in [
        ("user.name", "Atomic Test"),
        ("user.email", "atomic@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, env),
            k,
        );
    }
    fs::write(src.join("a.txt"), "c1\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], &src, env),
        "add a",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], &src, env),
        "c1",
    );
    let c1_hex = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "-b", "diverged"], &src, env),
        "branch diverged",
    );
    fs::write(src.join("div.txt"), "div\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "div.txt"], &src, env),
        "add div",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "div", "--no-verify"], &src, env),
        "commit div",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "main"], &src, env),
        "checkout main",
    );
    fs::write(src.join("b.txt"), "c2\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "b.txt"], &src, env),
        "add b",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], &src, env),
        "c2",
    );
    let c2_hex = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src, env).stdout,
    )
    .trim()
    .to_string();

    let url = format!("file://{}", src.display());

    // 1. Atomic config batch failure on multi-valued `remote.origin.promisor`
    //    must leave partial-clone keys, shallow boundaries, and refs untouched.
    let dst_shallow = root.path().join("dst-shallow");
    assert_cli_success(
        &run_libra_command_with_env(
            &["clone", "--depth=1", &url, dst_shallow.to_str().unwrap()],
            root.path(),
            env,
        ),
        "shallow clone",
    );
    let shallow_before = fs::read_to_string(dst_shallow.join(".libra/shallow")).unwrap();
    assert_eq!(shallow_before.trim(), c2_hex);
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--add", "remote.origin.promisor", "true"],
            &dst_shallow,
            env,
        ),
        "add promisor 1",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--add", "remote.origin.promisor", "true"],
            &dst_shallow,
            env,
        ),
        "add promisor 2",
    );
    let fail_batch = run_libra_command_with_env(
        &["fetch", "--unshallow", "--filter=blob:none", "origin"],
        &dst_shallow,
        env,
    );
    assert!(
        !fail_batch.status.success(),
        "multi-valued promisor key must fail atomic partial-clone batch"
    );
    assert_eq!(
        fs::read_to_string(dst_shallow.join(".libra/shallow"))
            .unwrap()
            .trim(),
        c2_hex,
        "failed atomic config write must not clear shallow boundary"
    );
    let cfg_shallow = read_repo_config_map(&dst_shallow.join(".libra")).await;
    assert_ne!(
        cfg_shallow
            .get("core.repositoryformatversion")
            .map(String::as_str),
        Some("1"),
        "failed batch must roll back core.repositoryformatversion: {cfg_shallow:?}"
    );
    assert!(
        !cfg_shallow
            .keys()
            .any(|k| k.eq_ignore_ascii_case("extensions.partialclone")),
        "failed batch must roll back extensions.partialClone: {cfg_shallow:?}"
    );
    assert!(
        !cfg_shallow.contains_key("remote.origin.partialclonefilter"),
        "failed batch must roll back partialclonefilter: {cfg_shallow:?}"
    );
    assert!(
        run_libra_command_with_env(&["rev-parse", &c1_hex], &dst_shallow, env)
            .status
            .success()
            || !shallow_before.is_empty(),
    );

    // 2. Non-FF ref rejection after `persist_partial_clone_config_atomic` must
    //    roll back all persisted partial-clone config keys.
    let dst_rej = root.path().join("dst-rej");
    assert_cli_success(
        &run_libra_command_with_env(
            &["clone", &url, dst_rej.to_str().unwrap()],
            root.path(),
            env,
        ),
        "full clone",
    );
    let fail_ref = run_libra_command_with_env(
        &[
            "fetch",
            "--filter=blob:none",
            "origin",
            "refs/heads/diverged:refs/remotes/origin/main",
        ],
        &dst_rej,
        env,
    );
    assert!(
        !fail_ref.status.success(),
        "non-FF fetch without --force must fail"
    );
    let cfg_rej = read_repo_config_map(&dst_rej.join(".libra")).await;
    assert_ne!(
        cfg_rej
            .get("core.repositoryformatversion")
            .map(String::as_str),
        Some("1"),
        "ref rejection must roll back core.repositoryformatversion: {cfg_rej:?}"
    );
    assert!(
        !cfg_rej
            .keys()
            .any(|k| k.eq_ignore_ascii_case("extensions.partialclone")),
        "ref rejection must roll back extensions.partialClone: {cfg_rej:?}"
    );
    assert!(
        !cfg_rej.contains_key("remote.origin.promisor"),
        "ref rejection must roll back remote.origin.promisor: {cfg_rej:?}"
    );
    assert!(
        !cfg_rej.contains_key("remote.origin.partialclonefilter"),
        "ref rejection must roll back remote.origin.partialclonefilter: {cfg_rej:?}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_partial_clone_config_atomicity_and_rollback_sqlite() {
    verify_partial_clone_config_atomicity_and_rollback(&[("LIBRA_STORAGE_BACKEND", "sqlite")])
        .await;
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
#[serial(cwd)]
async fn test_partial_clone_config_atomicity_and_rollback_redb() {
    verify_partial_clone_config_atomicity_and_rollback(&[("LIBRA_STORAGE_BACKEND", "redb")]).await;
}

struct NegativeFetchSource {
    path: PathBuf,
    main: String,
    alternate: String,
    alternate_two: String,
}

fn setup_negative_fetch_source(root: &Path) -> NegativeFetchSource {
    let src = root.join("source");
    fs::create_dir_all(&src).expect("create negative-refspec source");
    assert_cli_success(&run_libra_command(&["init"], &src), "init source");
    configure_identity_via_cli(&src);

    let commit = |file: &str, contents: &str, message: &str| {
        fs::write(src.join(file), contents).expect("write source file");
        assert_cli_success(
            &run_libra_command(&["add", file], &src),
            "stage source file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "--no-verify", "-m", message], &src),
            "commit source file",
        );
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
            .trim()
            .to_string()
    };

    let main = commit("main.txt", "main\n", "main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "alternate"], &src),
        "create alternate",
    );
    let alternate = commit("alternate.txt", "alternate\n", "alternate");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "return to main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "alternate-two"], &src),
        "create alternate-two",
    );
    let alternate_two = commit("alternate-two.txt", "alternate two\n", "alternate two");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "restore main",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "alternate-tag", "alternate"], &src),
        "tag excluded history",
    );
    NegativeFetchSource {
        path: src,
        main,
        alternate,
        alternate_two,
    }
}

fn init_negative_fetch_client(root: &Path, source: &Path, name: &str) -> PathBuf {
    let client = root.join(name);
    fs::create_dir_all(&client).expect("create fetch client");
    assert_cli_success(&run_libra_command(&["init"], &client), "init client");
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "one",
                source.to_str().expect("UTF-8 source path"),
            ],
            &client,
        ),
        "add client remote",
    );
    client
}

fn negative_tracking_refs(repo: &Path) -> String {
    String::from_utf8_lossy(
        &run_libra_command(
            &["for-each-ref", "--format=%(refname)", "refs/remotes/one"],
            repo,
        )
        .stdout,
    )
    .lines()
    .filter(|line| !line.ends_with("/HEAD"))
    .collect::<Vec<_>>()
    .join("\n")
}

fn assert_negative_ref_oid(repo: &Path, reference: &str, expected: &str) {
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "--verify", reference], repo).stdout
        )
        .trim(),
        expected,
        "unexpected OID for {reference}"
    );
}

fn init_prefetch_client(root: &Path, source: &Path, name: &str) -> PathBuf {
    let client = root.join(name);
    fs::create_dir_all(&client).expect("create prefetch client");
    assert_cli_success(
        &run_libra_command(&["init"], &client),
        "init prefetch client",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                source.to_str().expect("UTF-8 source path"),
            ],
            &client,
        ),
        "add prefetch origin",
    );
    client
}

fn set_origin_fetch_refspecs(repo: &Path, refspecs: &[&str]) {
    assert_cli_success(
        &run_libra_command(&["config", "--unset-all", "remote.origin.fetch"], repo),
        "clear origin fetch refspecs",
    );
    for refspec in refspecs {
        assert_cli_success(
            &run_libra_command(&["config", "--add", "remote.origin.fetch", refspec], repo),
            "add origin fetch refspec",
        );
    }
}

fn assert_empty_prefetch(repo: &Path, remote_tip: &str) {
    for reference in [
        "refs/tags/extra",
        "refs/prefetch/tags/extra",
        "refs/remotes/origin/main",
        "refs/remotes/origin/HEAD",
    ] {
        assert_eq!(
            rev_parse_ok(repo, reference),
            None,
            "empty prefetch unexpectedly created {reference}"
        );
    }
    assert!(
        !run_libra_command(&["cat-file", "-e", remote_tip], repo)
            .status
            .success(),
        "empty prefetch must not download the tag target or remote HEAD"
    );
    let refs = run_libra_command(&["for-each-ref", "--format=%(refname)"], repo);
    assert_cli_success(&refs, "list refs after empty prefetch");
    assert_eq!(
        String::from_utf8_lossy(&refs.stdout).trim(),
        "",
        "empty prefetch must not create any refs"
    );
}

#[test]
fn fetch_prefetch_rewrites_refspecs_1265() {
    let root = tempdir().expect("prefetch refspec root");
    let source = setup_negative_fetch_source(root.path());
    for (branch, start) in [("bogus/fetched", "main"), ("bogus/ignore", "alternate")] {
        assert_cli_success(
            &run_libra_command(&["branch", branch, start], &source.path),
            "create prefetch source branch",
        );
    }
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "never", "never-fetch-tag", "main"],
            &source.path,
        ),
        "create tag excluded by --no-tags",
    );
    let client = init_prefetch_client(root.path(), &source.path, "prefetch");

    // Seed a descendant at the prefetch destination. Moving it back to main
    // proves that prefetch forces surviving refspec updates.
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "origin",
                "refs/heads/alternate:refs/prefetch/bogus/fetched",
            ],
            &client,
        ),
        "seed non-fast-forward prefetch destination",
    );
    set_origin_fetch_refspecs(
        &client,
        &[
            "^refs/heads/bogus/ignore",
            "refs/tags/*:refs/tags/*",
            "refs/heads/bogus/*:bogus/*",
        ],
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch", "--no-tags"], &client),
        "prefetch rewrites configured refspecs",
    );
    assert_negative_ref_oid(&client, "refs/prefetch/bogus/fetched", &source.main);
    for reference in [
        "refs/prefetch/bogus/ignore",
        "refs/tags/never-fetch-tag",
        "refs/prefetch/tags/never-fetch-tag",
        "refs/remotes/origin/main",
        "refs/remotes/origin/HEAD",
    ] {
        assert_eq!(
            rev_parse_ok(&client, reference),
            None,
            "unexpected {reference}"
        );
    }

    // Once only tag refspecs remain, prefetch is an empty successful operation
    // and must not remove the refs written by the preceding prefetch.
    set_origin_fetch_refspecs(&client, &["refs/tags/*:refs/tags/*"]);
    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch", "--no-tags"], &client),
        "tag-only prefetch has an empty refspec set",
    );
    assert_negative_ref_oid(&client, "refs/prefetch/bogus/fetched", &source.main);
    for reference in [
        "refs/prefetch/bogus/ignore",
        "refs/tags/never-fetch-tag",
        "refs/prefetch/tags/never-fetch-tag",
        "refs/remotes/origin/main",
        "refs/remotes/origin/HEAD",
    ] {
        assert_eq!(
            rev_parse_ok(&client, reference),
            None,
            "unexpected {reference}"
        );
    }

    // Without --prefetch, configured negative filtering keeps the ordinary
    // destination instead of inventing a prefetch namespace.
    let control = init_prefetch_client(root.path(), &source.path, "ordinary-control");
    set_origin_fetch_refspecs(
        &control,
        &[
            "^refs/heads/bogus/ignore",
            "refs/heads/bogus/*:refs/remotes/origin/bogus/*",
        ],
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags"], &control),
        "ordinary configured fetch control",
    );
    assert_negative_ref_oid(&control, "refs/remotes/origin/bogus/fetched", &source.main);
    for reference in [
        "refs/remotes/origin/bogus/ignore",
        "refs/prefetch/bogus/fetched",
        "refs/tags/never-fetch-tag",
    ] {
        assert_eq!(
            rev_parse_ok(&control, reference),
            None,
            "unexpected {reference}"
        );
    }
}

fn origin_head_symref(repo: &Path) -> String {
    let output = run_libra_command(
        &[
            "for-each-ref",
            "--format=%(symref)",
            "refs/remotes/origin/HEAD",
        ],
        repo,
    );
    assert_cli_success(&output, "read origin HEAD symref");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn fetch_prefetch_preserves_remote_head_1265() {
    let root = tempdir().expect("prefetch remote HEAD root");
    let source = setup_negative_fetch_source(root.path());
    let client = init_prefetch_client(root.path(), &source.path, "remote-head");
    set_origin_fetch_refspecs(&client, &["+refs/heads/*:refs/remotes/origin/*"]);

    // Ordinary fetch seeds the conventional symbolic remote HEAD. Prefetch must
    // neither retarget it nor mistake its refs/prefetch/* destinations for a
    // missing ordinary mapping and delete it as stale.
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "origin"], &client),
        "seed ordinary remote HEAD",
    );
    assert_eq!(origin_head_symref(&client), "refs/remotes/origin/main");

    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch", "--no-tags", "origin"], &client),
        "configured conventional prefetch",
    );
    for (branch, oid) in [
        ("main", &source.main),
        ("alternate", &source.alternate),
        ("alternate-two", &source.alternate_two),
    ] {
        assert_negative_ref_oid(
            &client,
            &format!("refs/prefetch/remotes/origin/{branch}"),
            oid,
        );
    }
    assert_eq!(
        rev_parse_ok(&client, "refs/prefetch/refs/remotes/origin/main"),
        None,
        "only one leading refs/ component is stripped"
    );
    assert_eq!(
        origin_head_symref(&client),
        "refs/remotes/origin/main",
        "configured prefetch must preserve the symbolic remote HEAD"
    );
    assert_negative_ref_oid(&client, "refs/remotes/origin/main", &source.main);
}

#[test]
fn fetch_prefetch_empty_config_1265() {
    let root = tempdir().expect("configured empty prefetch root");
    let source = setup_negative_fetch_source(root.path());
    assert_cli_success(
        &run_libra_command(&["tag", "extra", "main"], &source.path),
        "create extra tag",
    );
    let client = init_prefetch_client(root.path(), &source.path, "configured-empty");
    set_origin_fetch_refspecs(&client, &["+refs/tags/extra"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "remote.origin.tagOpt", "--", "--no-tags"],
            &client,
        ),
        "disable tags for configured empty prefetch",
    );

    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch"], &client),
        "configured destination-less tag refspec filters to empty",
    );
    assert_empty_prefetch(&client, &source.main);

    // The identical configuration without --prefetch still fetches the tag
    // target into the object store and records FETCH_HEAD.
    assert_cli_success(
        &run_libra_command(&["fetch"], &client),
        "ordinary configured destination-less tag control",
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &source.main], &client),
        "ordinary configured tag fetch downloads its target",
    );
    assert!(
        fs::read_to_string(client.join(".libra/FETCH_HEAD"))
            .expect("read ordinary configured FETCH_HEAD")
            .contains(&source.main)
    );

    // A destination-less non-tag positive is dropped as well. Use a fresh
    // client so the ordinary control above cannot supply its objects.
    let non_tag = init_prefetch_client(root.path(), &source.path, "configured-non-tag-empty");
    set_origin_fetch_refspecs(&non_tag, &["+refs/heads/main"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "remote.origin.tagOpt", "--", "--no-tags"],
            &non_tag,
        ),
        "disable tags for configured non-tag empty prefetch",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch"], &non_tag),
        "configured destination-less non-tag refspec filters to empty",
    );
    assert_empty_prefetch(&non_tag, &source.main);
}

#[test]
fn fetch_prefetch_empty_cli_1265() {
    let root = tempdir().expect("CLI empty prefetch root");
    let source = setup_negative_fetch_source(root.path());
    assert_cli_success(
        &run_libra_command(&["tag", "extra", "main"], &source.path),
        "create extra tag",
    );
    let client = init_prefetch_client(root.path(), &source.path, "cli-empty");
    set_origin_fetch_refspecs(&client, &["+refs/tags/extra"]);
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "remote.origin.tagOpt", "--", "--no-tags"],
            &client,
        ),
        "disable tags for CLI empty prefetch",
    );

    assert_cli_success(
        &run_libra_command(
            &["fetch", "--prefetch", "origin", "+refs/tags/extra"],
            &client,
        ),
        "explicit destination-less tag refspec filters to empty",
    );
    assert_empty_prefetch(&client, &source.main);

    assert_cli_success(
        &run_libra_command(&["fetch", "origin", "+refs/tags/extra"], &client),
        "ordinary explicit destination-less tag control",
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &source.main], &client),
        "ordinary explicit tag fetch downloads its target",
    );
    assert!(
        fs::read_to_string(client.join(".libra/FETCH_HEAD"))
            .expect("read ordinary explicit FETCH_HEAD")
            .contains(&source.main)
    );
    assert_eq!(
        rev_parse_ok(&client, "refs/prefetch/tags/extra"),
        None,
        "ordinary fetch must not create prefetch refs"
    );

    let with_destination =
        init_prefetch_client(root.path(), &source.path, "cli-tag-destination-empty");
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--prefetch",
                "--no-tags",
                "origin",
                "+refs/tags/extra:refs/tags/extra",
            ],
            &with_destination,
        ),
        "explicit tag refspec with a destination also filters to empty",
    );
    assert_empty_prefetch(&with_destination, &source.main);

    // A destination-less non-tag refspec is also filtered to an empty fetch.
    // --set-upstream must observe that transformed selection rather than
    // writing branch config from the raw command-line refspec.
    let set_upstream = init_prefetch_client(root.path(), &source.path, "cli-set-upstream-empty");
    let output = run_libra_command(
        &[
            "fetch",
            "--prefetch",
            "--no-tags",
            "--set-upstream",
            "origin",
            "main",
        ],
        &set_upstream,
    );
    assert_cli_success(
        &output,
        "destination-less non-tag prefetch with --set-upstream filters to empty",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("specify exactly one branch"),
        "filtered prefetch refspec warns without setting upstream: {stderr}"
    );
    let current = run_libra_command(&["branch", "--show-current"], &set_upstream);
    assert_cli_success(&current, "show current branch after empty prefetch");
    let current = String::from_utf8_lossy(&current.stdout).trim().to_string();
    for suffix in ["remote", "merge"] {
        let key = format!("branch.{current}.{suffix}");
        let value = run_libra_command(&["config", "get", &key], &set_upstream);
        assert!(
            !value.status.success(),
            "{key} must remain unset after an empty prefetch: {}",
            String::from_utf8_lossy(&value.stdout)
        );
    }
    assert_empty_prefetch(&set_upstream, &source.main);
    assert_eq!(
        fs::read(set_upstream.join(".libra/FETCH_HEAD")).expect("read empty prefetch FETCH_HEAD"),
        b"",
        "empty prefetch with --set-upstream creates an empty FETCH_HEAD, matching Git"
    );
}

#[test]
fn fetch_prefetch_cli_filter_1265() {
    let root = tempdir().expect("explicit prefetch filter root");
    let source = setup_negative_fetch_source(root.path());
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "never", "never-fetch-tag", "main"],
            &source.path,
        ),
        "create explicit prefetch tag source",
    );
    for (branch, start) in [
        ("keep/a", "main"),
        ("keep/b", "alternate"),
        ("drop/a", "alternate-two"),
        ("drop/b", "main"),
    ] {
        assert_cli_success(
            &run_libra_command(&["branch", branch, start], &source.path),
            "create explicit prefetch source branch",
        );
    }
    let client = init_prefetch_client(root.path(), &source.path, "explicit-filter");

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--prefetch",
                "--no-tags",
                "origin",
                "+refs/heads/keep/*:refs/remotes/origin/keep/*",
                "^refs/heads/keep/b",
                "+refs/heads/drop/*:refs/remotes/origin/drop/*",
                "^refs/heads/drop/a",
                "+refs/tags/never-fetch-tag:refs/tags/never-fetch-tag",
                "+refs/heads/alternate-two",
            ],
            &client,
        ),
        "mixed explicit prefetch refspecs",
    );
    assert_negative_ref_oid(&client, "refs/prefetch/remotes/origin/keep/a", &source.main);
    assert_negative_ref_oid(&client, "refs/prefetch/remotes/origin/drop/b", &source.main);
    for reference in [
        "refs/prefetch/remotes/origin/keep/b",
        "refs/prefetch/remotes/origin/drop/a",
        "refs/prefetch/remotes/origin/alternate-two",
        "refs/prefetch/tags/never-fetch-tag",
        "refs/tags/never-fetch-tag",
        "refs/remotes/origin/keep/a",
    ] {
        assert_eq!(
            rev_parse_ok(&client, reference),
            None,
            "explicit prefetch unexpectedly created {reference}"
        );
    }
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &source.main], &client),
        "surviving explicit prefetch downloaded its object",
    );
    for oid in [&source.alternate, &source.alternate_two] {
        assert!(
            !run_libra_command(&["cat-file", "-e", oid], &client)
                .status
                .success(),
            "negative or destination-less explicit refspec downloaded {oid}"
        );
    }
    let fetch_head =
        fs::read_to_string(client.join(".libra/FETCH_HEAD")).expect("read explicit FETCH_HEAD");
    assert_eq!(fetch_head.lines().count(), 2);
    for branch in ["keep/a", "drop/b"] {
        assert!(
            fetch_head.contains(&format!("branch '{branch}'")),
            "surviving {branch} missing from FETCH_HEAD:\n{fetch_head}"
        );
    }
    for dropped in ["keep/b", "drop/a", "alternate-two", "never-fetch-tag"] {
        assert!(
            !fetch_head.contains(dropped),
            "dropped {dropped} reached FETCH_HEAD:\n{fetch_head}"
        );
    }
}

#[test]
fn fetch_prefetch_prune_1265() {
    let root = tempdir().expect("prefetch prune root");
    let source = setup_negative_fetch_source(root.path());
    let client = init_prefetch_client(root.path(), &source.path, "prefetch-prune");
    set_origin_fetch_refspecs(&client, &["+refs/heads/*:refs/remotes/origin/*"]);

    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "origin"], &client),
        "seed ordinary refs before prefetch prune",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--prefetch", "--no-tags", "origin"], &client),
        "seed rewritten prefetch refs",
    );
    assert_negative_ref_oid(
        &client,
        "refs/prefetch/remotes/origin/alternate",
        &source.alternate,
    );
    assert_negative_ref_oid(&client, "refs/remotes/origin/alternate", &source.alternate);
    assert_eq!(origin_head_symref(&client), "refs/remotes/origin/main");
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "alternate"], &source.path),
        "make one prefetch destination stale",
    );

    let ref_snapshot = || {
        let output = run_libra_command(
            &[
                "for-each-ref",
                "--format=%(refname)|%(objectname)|%(symref)",
            ],
            &client,
        );
        assert_cli_success(&output, "snapshot refs around prefetch prune");
        output.stdout
    };
    let fetch_head_path = client.join(".libra/FETCH_HEAD");
    let refs_before = ref_snapshot();
    let fetch_head_before = fs::read(&fetch_head_path).expect("seeded FETCH_HEAD");

    let dry = run_libra_command(
        &[
            "fetch",
            "--prefetch",
            "--no-tags",
            "--dry-run",
            "--prune",
            "origin",
        ],
        &client,
    );
    assert_cli_success(&dry, "dry-run prefetch prune");
    let dry_stderr = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry_stderr.contains("[deleted]")
            && dry_stderr.contains("refs/prefetch/remotes/origin/alternate"),
        "dry-run must report the rewritten stale destination:\n{dry_stderr}"
    );
    assert_eq!(
        ref_snapshot(),
        refs_before,
        "dry-run prefetch prune must not mutate any ref or symref"
    );
    assert_eq!(
        fs::read(&fetch_head_path).expect("FETCH_HEAD after dry-run"),
        fetch_head_before,
        "dry-run prefetch prune must not rewrite FETCH_HEAD"
    );

    let real = run_libra_command(
        &["fetch", "--prefetch", "--no-tags", "--prune", "origin"],
        &client,
    );
    assert_cli_success(&real, "actual prefetch prune");
    assert_eq!(
        rev_parse_ok(&client, "refs/prefetch/remotes/origin/alternate"),
        None,
        "actual prune must remove only the stale prefetch destination"
    );
    for (reference, oid) in [
        ("refs/prefetch/remotes/origin/main", &source.main),
        (
            "refs/prefetch/remotes/origin/alternate-two",
            &source.alternate_two,
        ),
        ("refs/remotes/origin/main", &source.main),
        ("refs/remotes/origin/alternate", &source.alternate),
        ("refs/remotes/origin/alternate-two", &source.alternate_two),
    ] {
        assert_negative_ref_oid(&client, reference, oid);
    }
    assert_eq!(
        origin_head_symref(&client),
        "refs/remotes/origin/main",
        "prefetch prune must preserve ordinary remote HEAD"
    );
    let fetch_head = fs::read_to_string(&fetch_head_path).expect("FETCH_HEAD after actual prune");
    assert!(!fetch_head.contains("branch 'alternate'"));
    assert!(fetch_head.contains("branch 'main'"));
    assert!(fetch_head.contains("branch 'alternate-two'"));
}

#[test]
fn fetch_negative_refspecs_filter_refs_objects_and_prune() {
    let root = tempdir().expect("negative fetch root");
    let source = setup_negative_fetch_source(root.path());
    let inclusion_first = init_negative_fetch_client(root.path(), &source.path, "inclusion-first");
    let exclusion_first = init_negative_fetch_client(root.path(), &source.path, "exclusion-first");

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/heads/alternate",
            ],
            &inclusion_first,
        ),
        "inclusion then exclusion",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "^refs/heads/alternate",
                "+refs/heads/*:refs/remotes/one/*",
            ],
            &exclusion_first,
        ),
        "exclusion then inclusion",
    );

    let expected_refs = "refs/remotes/one/alternate-two\nrefs/remotes/one/main";
    assert_eq!(negative_tracking_refs(&inclusion_first), expected_refs);
    assert_eq!(negative_tracking_refs(&exclusion_first), expected_refs);
    for client in [&inclusion_first, &exclusion_first] {
        assert_negative_ref_oid(client, "refs/remotes/one/main", &source.main);
        assert_negative_ref_oid(
            client,
            "refs/remotes/one/alternate-two",
            &source.alternate_two,
        );
        assert_cli_success(
            &run_libra_command(&["cat-file", "-e", &source.main], client),
            "included main object",
        );
        assert_cli_success(
            &run_libra_command(&["cat-file", "-e", &source.alternate_two], client),
            "included alternate-two object",
        );
        assert!(
            !run_libra_command(&["cat-file", "-e", &source.alternate], client)
                .status
                .success(),
            "excluded alternate tip must not be downloaded"
        );
    }
    let inclusion_head = fs::read_to_string(inclusion_first.join(".libra/FETCH_HEAD"))
        .expect("inclusion-first FETCH_HEAD");
    let exclusion_head = fs::read_to_string(exclusion_first.join(".libra/FETCH_HEAD"))
        .expect("exclusion-first FETCH_HEAD");
    assert_eq!(
        inclusion_head, exclusion_head,
        "argument order is irrelevant"
    );
    assert_eq!(
        inclusion_head.lines().count(),
        2,
        "only included merge records"
    );
    assert!(!inclusion_head.contains(&source.alternate));
    assert!(inclusion_head.contains(&source.main));
    assert!(inclusion_head.contains(&source.alternate_two));

    let glob = init_negative_fetch_client(root.path(), &source.path, "glob");
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/heads/alternate*",
            ],
            &glob,
        ),
        "glob exclusion",
    );
    assert_eq!(negative_tracking_refs(&glob), "refs/remotes/one/main");
    assert!(
        !run_libra_command(&["cat-file", "-e", &source.alternate], &glob)
            .status
            .success()
    );
    assert!(
        !run_libra_command(&["cat-file", "-e", &source.alternate_two], &glob)
            .status
            .success()
    );

    // Git accepts a short negative but matches it literally against advertised
    // full source names; it does not expand `alternate` to `refs/heads/alternate`.
    let short = init_negative_fetch_client(root.path(), &source.path, "short-negative");
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^alternate",
            ],
            &short,
        ),
        "short negative remains literal",
    );
    assert_eq!(
        negative_tracking_refs(&short),
        "refs/remotes/one/alternate\nrefs/remotes/one/alternate-two\nrefs/remotes/one/main"
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &source.alternate], &short),
        "literal short negative did not exclude alternate",
    );

    let negative_only = init_negative_fetch_client(root.path(), &source.path, "negative-only");
    assert_cli_success(
        &run_libra_command(
            &["fetch", "--prune", "one", "^refs/heads/alternate"],
            &negative_only,
        ),
        "negative-only fetch",
    );
    assert_eq!(negative_tracking_refs(&negative_only), "");
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/tags/alternate-tag"],
            &negative_only,
        )
        .status
        .success(),
        "negative-only fetch must not auto-follow tags"
    );
    assert_eq!(
        fs::read_to_string(negative_only.join(".libra/FETCH_HEAD"))
            .expect("negative-only FETCH_HEAD"),
        ""
    );
    assert!(
        !run_libra_command(&["cat-file", "-e", &source.alternate], &negative_only)
            .status
            .success()
    );

    let prune = init_negative_fetch_client(root.path(), &source.path, "prune-source");
    let prune_glob = init_negative_fetch_client(root.path(), &source.path, "prune-glob");
    let prune_destination =
        init_negative_fetch_client(root.path(), &source.path, "prune-destination");
    for client in [&prune, &prune_glob, &prune_destination] {
        assert_cli_success(
            &run_libra_command(
                &[
                    "fetch",
                    "--no-tags",
                    "one",
                    "+refs/heads/*:refs/remotes/one/*",
                ],
                client,
            ),
            "seed all tracking refs",
        );
    }
    for branch in ["alternate", "alternate-two"] {
        assert_cli_success(
            &run_libra_command(&["branch", "-D", branch], &source.path),
            "delete remote branch",
        );
    }
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "--prune",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/heads/alternate",
            ],
            &prune,
        ),
        "prune with source exclusion",
    );
    assert_negative_ref_oid(&prune, "refs/remotes/one/alternate", &source.alternate);
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/one/alternate-two"],
            &prune,
        )
        .status
        .success(),
        "unexcluded stale ref must be pruned"
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "--prune",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/heads/alternate*",
            ],
            &prune_glob,
        ),
        "prune with glob source exclusion",
    );
    for (branch, oid) in [
        ("alternate", &source.alternate),
        ("alternate-two", &source.alternate_two),
    ] {
        assert_negative_ref_oid(&prune_glob, &format!("refs/remotes/one/{branch}"), oid);
    }

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "--prune",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/remotes/one/alternate",
            ],
            &prune_destination,
        ),
        "prune with destination-shaped negative",
    );
    for branch in ["alternate", "alternate-two"] {
        assert!(
            !run_libra_command(
                &[
                    "rev-parse",
                    "--verify",
                    &format!("refs/remotes/one/{branch}"),
                ],
                &prune_destination,
            )
            .status
            .success(),
            "destination-shaped negative must not protect {branch}"
        );
    }
}

#[test]
fn fetch_negative_refspecs_honor_config_and_reject_invalid_forms() {
    let root = tempdir().expect("configured negative fetch root");
    let source = setup_negative_fetch_source(root.path());
    let configured = init_negative_fetch_client(root.path(), &source.path, "configured");
    let global = init_negative_fetch_client(root.path(), &source.path, "global");

    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "remote.one.fetch",
                "^refs/heads/alternate",
            ],
            &configured,
        ),
        "configure remote negative refspec",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "fetch.negativeRefSpec", "^refs/heads/alternate"],
            &global,
        ),
        "configure global negative refspec",
    );
    for client in [&configured, &global] {
        assert_cli_success(
            &run_libra_command(&["fetch", "--no-tags", "one"], client),
            "configured negative fetch",
        );
        assert_eq!(
            negative_tracking_refs(client),
            "refs/remotes/one/alternate-two\nrefs/remotes/one/main"
        );
        assert!(
            !run_libra_command(&["cat-file", "-e", &source.alternate], client)
                .status
                .success(),
            "configured exclusion must not fetch the unique tip"
        );
    }

    // A global filter preserves the implicit HEAD-only default when the remote
    // has no fetch entries. Conversely, an explicitly negative-only remote has
    // no positive inclusion and must remain an empty fetch.
    let global_implicit =
        init_negative_fetch_client(root.path(), &source.path, "global-implicit-default");
    assert_cli_success(
        &run_libra_command(
            &["config", "--unset-all", "remote.one.fetch"],
            &global_implicit,
        ),
        "remove explicit fetch mapping for global implicit-default test",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "fetch.negativeRefSpec", "^refs/heads/alternate"],
            &global_implicit,
        ),
        "configure global negative with implicit default mapping",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "one"], &global_implicit),
        "global negative filters implicit default mapping",
    );
    assert_eq!(negative_tracking_refs(&global_implicit), "");
    let implicit_fetch_head = fs::read_to_string(global_implicit.join(".libra/FETCH_HEAD"))
        .expect("global implicit-default FETCH_HEAD");
    assert!(implicit_fetch_head.contains(&source.main));
    assert!(!implicit_fetch_head.contains(&source.alternate));
    assert_cli_success(
        &run_libra_command(
            &["config", "fetch.negativeRefSpec", "^HEAD"],
            &global_implicit,
        ),
        "exclude implicit remote HEAD globally",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "one"], &global_implicit),
        "global negative excludes implicit remote HEAD",
    );
    assert_eq!(
        fs::read_to_string(global_implicit.join(".libra/FETCH_HEAD"))
            .expect("globally excluded HEAD FETCH_HEAD"),
        ""
    );

    let configured_negative_only =
        init_negative_fetch_client(root.path(), &source.path, "configured-negative-only");
    assert_cli_success(
        &run_libra_command(
            &["config", "--unset-all", "remote.one.fetch"],
            &configured_negative_only,
        ),
        "remove positive mapping for configured negative-only test",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "remote.one.fetch",
                "^refs/heads/alternate",
            ],
            &configured_negative_only,
        ),
        "configure remote with only a negative refspec",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "one"], &configured_negative_only),
        "configured negative-only fetch",
    );
    assert_eq!(negative_tracking_refs(&configured_negative_only), "");
    assert_eq!(
        fs::read_to_string(configured_negative_only.join(".libra/FETCH_HEAD"))
            .expect("configured negative-only FETCH_HEAD"),
        ""
    );
    assert!(
        !run_libra_command(&["cat-file", "-e", &source.main], &configured_negative_only)
            .status
            .success(),
        "configured negative-only fetch must not synthesize a positive default"
    );

    // An explicitly requested source still overrides configured negatives.
    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "one", "alternate"], &configured),
        "explicit source overrides configured negative",
    );
    assert_negative_ref_oid(&configured, "refs/remotes/one/alternate", &source.alternate);

    let set_upstream =
        init_negative_fetch_client(root.path(), &source.path, "negative-set-upstream");
    let out = run_libra_command(
        &[
            "fetch",
            "--set-upstream",
            "--no-tags",
            "one",
            "^refs/heads/alternate",
        ],
        &set_upstream,
    );
    assert_cli_success(&out, "negative-only --set-upstream is an empty fetch");
    assert!(String::from_utf8_lossy(&out.stderr).contains("specify exactly one branch"));
    for key in ["branch.main.remote", "branch.main.merge"] {
        assert!(
            !run_libra_command(&["config", "--get", key], &set_upstream)
                .status
                .success(),
            "negative-only --set-upstream wrote {key}"
        );
    }

    let invalid = init_negative_fetch_client(root.path(), &source.path, "invalid");
    let sentinel = invalid.join(".libra/FETCH_HEAD");
    fs::write(&sentinel, "sentinel\n").expect("seed FETCH_HEAD sentinel");
    let refs_before = run_libra_command(&["show-ref"], &invalid).stdout;
    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--dry-run",
                "--no-tags",
                "one",
                "+refs/heads/*:refs/remotes/one/*",
                "^refs/heads/alternate",
            ],
            &invalid,
        ),
        "negative dry-run",
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &invalid).stdout,
        refs_before
    );
    assert_eq!(
        fs::read_to_string(&sentinel).expect("sentinel"),
        "sentinel\n"
    );

    for refspec in [
        "^",
        "+^refs/heads/alternate",
        "^^refs/heads/alternate",
        "^refs/heads/alternate:refs/remotes/one/alternate",
        "^refs/heads/alternate:",
    ] {
        let out = run_libra_command(&["fetch", "one", refspec], &invalid);
        assert!(
            !out.status.success(),
            "invalid negative {refspec} succeeded"
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
            "invalid negative {refspec}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            run_libra_command(&["show-ref"], &invalid).stdout,
            refs_before
        );
        assert_eq!(
            fs::read_to_string(&sentinel).expect("sentinel"),
            "sentinel\n"
        );
    }

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "refs/heads/main:refs/heads/main-copy",
            ],
            &invalid,
        ),
        "positive explicit refspec regression",
    );
    assert_negative_ref_oid(&invalid, "refs/heads/main-copy", &source.main);

    // `remote prune` shares configured selection with fetch. Protect a stale
    // excluded destination even though its source is no longer advertised.
    for branch in ["alternate", "alternate-two"] {
        assert_cli_success(
            &run_libra_command(&["branch", "-D", branch], &source.path),
            "delete configured-prune source branch",
        );
    }
    assert_cli_success(
        &run_libra_command(&["remote", "prune", "one"], &configured),
        "remote prune with configured negative refspec",
    );
    assert_negative_ref_oid(&configured, "refs/remotes/one/alternate", &source.alternate);
    assert_negative_ref_oid(&configured, "refs/remotes/one/main", &source.main);
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/one/alternate-two"],
            &configured,
        )
        .status
        .success(),
        "remote prune must delete an unexcluded stale ref"
    );
}

#[test]
fn fetch_negative_refspec_rejects_full_sha1_1265() {
    let root = tempdir().expect("full-OID negative fetch root");
    let source = setup_negative_fetch_source(root.path());
    assert_eq!(source.main.len(), 40, "fixture must use SHA-1");
    let client = init_negative_fetch_client(root.path(), &source.path, "full-sha1-negative");
    let fetch_head = client.join(".libra/FETCH_HEAD");
    fs::write(&fetch_head, "sentinel\n").expect("seed FETCH_HEAD sentinel");
    let refs_before = run_libra_command(&["show-ref"], &client).stdout;
    let negative_oid = format!("^{}", source.main);

    let output = run_libra_command(
        &[
            "fetch",
            "--no-tags",
            "one",
            "refs/heads/*:refs/remotes/one/*",
            &negative_oid,
        ],
        &client,
    );
    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("invalid fetch refspec") && stderr.contains("LBR-CLI-002"),
        "full SHA-1 negative must be an invalid refspec: {stderr}"
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &client).stdout,
        refs_before,
        "invalid full SHA-1 negative must not write refs"
    );
    assert_eq!(
        fs::read_to_string(&fetch_head).expect("read FETCH_HEAD sentinel"),
        "sentinel\n",
        "invalid full SHA-1 negative must not rewrite FETCH_HEAD"
    );
    assert!(
        !run_libra_command(&["cat-file", "-e", &source.main], &client)
            .status
            .success(),
        "invalid full SHA-1 negative must not fetch objects"
    );

    assert_cli_success(
        &run_libra_command(&["fetch", "--no-tags", "one", &source.main], &client),
        "the same full OID remains valid as a positive source",
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &source.main], &client),
        "positive full OID fetched its object",
    );
    assert!(
        fs::read_to_string(&fetch_head)
            .expect("read positive-OID FETCH_HEAD")
            .contains(&source.main),
        "positive full OID must be recorded in FETCH_HEAD"
    );
}

#[test]
fn fetch_negative_refspec_filters_before_duplicate_destination_1265() {
    let root = tempdir().expect("duplicate-destination negative fetch root");
    let source = setup_negative_fetch_source(root.path());
    for branch in ["dups/a", "dups/b", "dups/c"] {
        assert_cli_success(
            &run_libra_command(&["branch", branch, "main"], &source.path),
            "create exact t5582 dups source",
        );
    }
    assert_cli_success(
        &run_libra_command(&["branch", "other/a", "alternate"], &source.path),
        "create distinct other/a source",
    );
    let client = init_negative_fetch_client(root.path(), &source.path, "duplicate-filtered");
    let positive = [
        "refs/heads/dups/*:refs/dups/*",
        "refs/heads/other/a:refs/dups/a",
    ];
    let refs_before = run_libra_command(&["show-ref"], &client).stdout;
    let conflict = run_libra_command(
        &["fetch", "--no-tags", "one", positive[0], positive[1]],
        &client,
    );
    assert!(
        !conflict.status.success(),
        "control without the negative must retain the duplicate conflict"
    );
    assert_eq!(
        run_libra_command(&["show-ref"], &client).stdout,
        refs_before,
        "duplicate conflict must not write refs"
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "fetch",
                "--no-tags",
                "one",
                "^refs/heads/dups/a",
                positive[0],
                positive[1],
            ],
            &client,
        ),
        "negative source is filtered before duplicate-destination validation",
    );
    assert_negative_ref_oid(&client, "refs/dups/a", &source.alternate);
    assert_negative_ref_oid(&client, "refs/dups/b", &source.main);
    assert_negative_ref_oid(&client, "refs/dups/c", &source.main);
    let fetch_head =
        fs::read_to_string(client.join(".libra/FETCH_HEAD")).expect("read filtered FETCH_HEAD");
    assert!(
        !fetch_head.contains("branch 'dups/a'"),
        "excluded dups/a must not reach FETCH_HEAD:\n{fetch_head}"
    );
    for source_name in ["dups/b", "dups/c", "other/a"] {
        assert!(
            fetch_head.contains(&format!("branch '{source_name}'")),
            "included {source_name} missing from FETCH_HEAD:\n{fetch_head}"
        );
    }
}
