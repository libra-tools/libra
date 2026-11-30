//! Binary-level `libra clone` behavior checks.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(unix)]
use std::path::PathBuf;
use std::{fs, path::Path, process::Command};

use libra::utils::pager::LIBRA_TEST_ENV;
#[cfg(unix)]
use libra::utils::test::ConfigDbFixture;
#[cfg(unix)]
use serial_test::serial;
use tempfile::tempdir;

use super::parse_cli_error_stderr;

fn run_libra(args: &[&str], cwd: &Path) -> std::process::Output {
    let home = cwd.join(".home");
    let config_home = home.join(".config");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&config_home).unwrap();

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", cwd.join(".home"))
        .env("XDG_CONFIG_HOME", config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1")
        .output()
        .unwrap()
}

fn run_libra_with_home(args: &[&str], cwd: &Path, home: &Path) -> std::process::Output {
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();

    Command::new(env!("CARGO_BIN_EXE_libra"))
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1")
        .output()
        .unwrap()
}

/// Build a clone command whose global/system config DBs are pinned to the
/// isolated `ConfigDbFixture` paths, so a clone outside any repository can
/// read a seeded global policy (HKT-01).
#[cfg(unix)]
fn clone_command(cwd: &Path, config: &ConfigDbFixture) -> Command {
    let home = cwd.join(".home");
    let config_home = home.join(".config");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&config_home).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", config.global_db())
        .env("LIBRA_CONFIG_SYSTEM_DB", config.system_db())
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(LIBRA_TEST_ENV, "1");
    cmd
}

#[cfg(unix)]
fn create_clone_fake_ssh_script(root: &Path, log: &Path) -> PathBuf {
    let script_path = root.join("fake_ssh.sh");
    let script = format!(
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" >> {log}
printf -- '---\n' >> {log}
remote_cmd=""
for arg in "$@"; do remote_cmd="$arg"; done
if [ -z "$remote_cmd" ]; then
  echo "missing remote command" >&2
  exit 2
fi
exec sh -c "$remote_cmd"
"#,
        log = log.to_string_lossy()
    );
    fs::write(&script_path, script).expect("write fake ssh");
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(&script_path)
        .expect("stat fake ssh")
        .permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&script_path, perms).expect("chmod fake ssh");
    script_path
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_clone_ssh_uses_global_host_key_policy() {
    let root = tempdir().expect("clone fixture root");
    let remote_dir = root.path().join("remote.git");
    let work_dir = root.path().join("git_work");
    let log_path = root.path().join("fake_ssh.log");
    let dest = root.path().join("clone-out");
    let config = ConfigDbFixture::new().expect("isolate configuration paths");

    // Build a committed bare git remote over which clone will run.
    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("init bare remote")
            .success()
    );
    fs::create_dir_all(&work_dir).expect("create work dir");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["init"])
            .status()
            .expect("init work")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Clone Test User"])
            .status()
            .expect("git user.name")
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "clone-test@example.com"])
            .status()
            .expect("git user.email")
            .success()
    );
    fs::write(work_dir.join("README.md"), "ssh global policy clone").expect("write README");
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
            .args(["commit", "-m", "initial"])
            .status()
            .expect("git commit")
            .success()
    );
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
            .args(["push", "origin", "HEAD:refs/heads/main"])
            .status()
            .expect("git push")
            .success()
    );

    let ssh = create_clone_fake_ssh_script(root.path(), &log_path);

    // D1: a matching known_hosts entry is present for the fake host.
    let ssh_dir = root.path().join(".home").join(".ssh");
    fs::create_dir_all(&ssh_dir).expect("create .ssh");
    fs::write(
        ssh_dir.join("known_hosts"),
        "fakehost ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG8pcsF4tFk4q1mQtC0Zz0Yv\n",
    )
    .expect("seed known_hosts");

    // Seed a global policy through the real CLI, then clone from a cwd that is
    // NOT a repository so only the global scope can supply the policy.
    let seed = clone_command(root.path(), &config)
        .args([
            "config",
            "set",
            "--global",
            "ssh.strictHostKeyChecking",
            "accept-new",
        ])
        .output()
        .expect("seed global policy");
    assert!(
        seed.status.success(),
        "seed global policy failed: {}",
        String::from_utf8_lossy(&seed.stderr)
    );

    let clone = clone_command(root.path(), &config)
        .env("LIBRA_SSH_COMMAND", &ssh)
        .env("LIBRA_TEST_SSH_LOG", &log_path)
        .args([
            "clone",
            &format!("git@fakehost:{}", remote_dir.to_string_lossy()),
            dest.to_str().unwrap(),
        ])
        .output()
        .expect("run clone over fake ssh");
    assert!(
        clone.status.success(),
        "clone should succeed, stderr: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    assert!(dest.exists(), "clone must create the destination directory");
    let log = fs::read_to_string(&log_path).expect("read fake ssh log");
    assert!(
        log.contains("StrictHostKeyChecking=accept-new"),
        "clone outside a repo must adopt the seeded global policy, log: {log}"
    );
}

/// A fake `ssh` that reports a host-key verification failure on its first
/// invocation, then executes the remote command. The counter file drives the
/// state so a retry transport can succeed after an interactive accept.
#[cfg(unix)]
fn create_stateful_hostkey_ssh_script(root: &Path, counter: &Path, log: &Path) -> PathBuf {
    let script_path = root.join("hostkey_ssh.sh");
    use std::os::unix::fs::PermissionsExt;
    let text = format!(
        r#"#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "-G" ]; then
    printf 'host fakehost\nhostname fakehost\nport 22\nuserknownhostsfile %s\n' "$HOME/.ssh/known_hosts"
    exit 0
  fi
done
count=0
[ -f {counter} ] && count=$(cat {counter})
printf '%s\n' "$@" >> {log}
if [ "$count" -lt 1 ]; then
  echo "Host key verification failed." >&2
  printf '%s' "$((count+1))" > {counter}
  exit 255
fi
remote_cmd=""
for arg in "$@"; do remote_cmd="$arg"; done
exec sh -c "$remote_cmd"
"#,
        counter = counter.to_string_lossy(),
        log = log.to_string_lossy(),
    );
    fs::write(&script_path, text).expect("write stateful ssh");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
        .expect("chmod stateful ssh");
    script_path
}

#[cfg(unix)]
fn create_keyscan_script(root: &Path, line: &str) -> PathBuf {
    let script_path = root.join("keyscan.sh");
    use std::os::unix::fs::PermissionsExt;
    let text = format!("#!/bin/sh\necho '{line}'\n");
    fs::write(&script_path, text).expect("write keyscan");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).expect("chmod keyscan");
    script_path
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_clone_ssh_host_key_interactive_accepts_and_writes_trust() {
    use std::{io::Write, process::Stdio};

    let root = tempdir().expect("clone interactive fixture root");
    let remote_dir = root.path().join("remote.git");
    let work_dir = root.path().join("git_work");
    let dest = root.path().join("clone-out");
    let counter = root.path().join("count");
    let log = root.path().join("ssh.log");
    let config = ConfigDbFixture::new().expect("isolate configuration paths");

    assert!(
        Command::new("git")
            .args(["init", "--bare", remote_dir.to_str().unwrap()])
            .status()
            .expect("init bare remote")
            .success()
    );
    fs::create_dir_all(&work_dir).expect("create work dir");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["init"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.name", "Clone Test"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["config", "user.email", "c@example.com"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(work_dir.join("README.md"), "interactive clone").expect("write README");
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["add", "README.md"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["commit", "-m", "init"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["remote", "add", "origin", remote_dir.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&work_dir)
            .args(["push", "origin", "HEAD:refs/heads/main"])
            .status()
            .unwrap()
            .success()
    );

    let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
    let keyscan = create_keyscan_script(
        root.path(),
        "fakehost ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG8pcsF4tFk4q1mQtC0Zz0Yv",
    );
    let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");

    let mut child = clone_command(root.path(), &config)
        .env("LIBRA_SSH_HOST_KEY_CONFIRM", "1")
        .env("LIBRA_SSH_COMMAND", &ssh)
        .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .args([
            "clone",
            &format!("git@fakehost:{}", remote_dir.to_string_lossy()),
            dest.to_str().unwrap(),
        ])
        .spawn()
        .expect("spawn clone");
    child
        .stdin
        .take()
        .expect("clone stdin")
        .write_all(b"yes\n")
        .expect("feed yes");
    let output = child.wait_with_output().expect("wait for clone");

    assert!(
        output.status.success(),
        "interactive clone must succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dest.exists(), "clone must create the destination");
    assert!(
        known_hosts.exists(),
        "an accepted host key must write the known-hosts destination"
    );
    let content = fs::read_to_string(&known_hosts).expect("read known_hosts");
    assert!(
        content.contains("fakehost ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIG8pcsF4tFk4q1mQtC0Zz0Yv"),
        "known_hosts must contain the accepted host key, got: {content}"
    );
}

fn assert_retired_publish_restore_source(output: &std::process::Output, dest: &Path) {
    assert!(
        !output.status.success(),
        "retired publish restore source must not succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
    assert!(
        report.message.contains("no longer supported") || stderr.contains("no longer supported"),
        "expected removal message, got message={:?} stderr={stderr}",
        report.message
    );
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("libra cloud") && hint.contains("git remote"))
            || stderr.contains("libra cloud"),
        "expected migration hint toward git remotes / libra cloud, got hints={:?} stderr={stderr}",
        report.hints
    );
    assert!(
        !stderr.contains("D1") && !stderr.contains("R2") && !stderr.contains("publish_"),
        "refusal must not touch publish D1/R2: {stderr}"
    );
    assert!(!dest.exists(), "refusal must not create the destination");
}

#[test]
fn clone_retired_publish_restore_source_is_refused() {
    let cwd = tempdir().unwrap();
    let dest = cwd.path().join("restored");
    let output = run_libra(
        &[
            "clone",
            "libra+cloud://code.example.com/kepler-ledger",
            dest.to_str().unwrap(),
        ],
        cwd.path(),
    );
    assert_retired_publish_restore_source(&output, &dest);
}

#[test]
fn clone_retired_publish_restore_source_ignores_git_style_flags() {
    let cwd = tempdir().unwrap();
    let source = "libra+cloud://code.example.com/kepler-ledger";
    for (name, leading_args) in [
        ("branch", vec!["clone", "--branch", "main"]),
        ("depth", vec!["clone", "--depth", "1"]),
        ("single-branch", vec!["clone", "--single-branch"]),
        ("bare", vec!["clone", "--bare"]),
    ] {
        let dest = cwd.path().join(format!("restored-{name}"));
        let mut args = leading_args;
        args.push(source);
        args.push(dest.to_str().unwrap());
        let output = run_libra(&args, cwd.path());
        assert_retired_publish_restore_source(&output, &dest);
    }
}

#[test]
fn clone_retired_publish_restore_source_does_not_read_clone_domain_config() {
    let cwd = tempdir().unwrap();
    let dest = cwd.path().join("restored");
    for (key, value) in [
        (
            "cloud.clone_domains.code.example.com.account_id",
            "acct_123",
        ),
        (
            "cloud.clone_domains.code.example.com.d1_database_id",
            "d1_pub_456",
        ),
        (
            "cloud.clone_domains.code.example.com.r2_bucket",
            "publish-r2",
        ),
    ] {
        let output = run_libra(&["config", "set", "--global", key, value], cwd.path());
        assert!(
            output.status.success(),
            "config set should succeed for {key}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = run_libra(
        &[
            "clone",
            "libra+cloud://code.example.com/kepler-ledger?ref=refs/tags/v1.0.0",
            dest.to_str().unwrap(),
        ],
        cwd.path(),
    );
    assert_retired_publish_restore_source(&output, &dest);
}

fn run_git(args: &[&str], cwd: &Path) -> std::process::Output {
    Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .unwrap()
}

fn create_remote_with_main(base: &Path) -> std::path::PathBuf {
    let remote = base.join("remote.git");
    assert!(
        run_git(&["init", "--bare", remote.to_str().unwrap()], base)
            .status
            .success()
    );

    let work = base.join("work");
    fs::create_dir_all(&work).unwrap();
    assert!(run_git(&["init"], &work).status.success());
    assert!(
        run_git(&["config", "user.name", "T"], &work)
            .status
            .success()
    );
    assert!(
        run_git(&["config", "user.email", "t@example.com"], &work)
            .status
            .success()
    );
    assert!(
        run_git(&["config", "commit.gpgsign", "false"], &work)
            .status
            .success()
    );
    fs::write(work.join("README.md"), "hello\n").unwrap();
    assert!(run_git(&["add", "README.md"], &work).status.success());
    assert!(
        run_git(&["commit", "-m", "initial"], &work)
            .status
            .success()
    );
    assert!(run_git(&["branch", "-M", "main"], &work).status.success());
    assert!(
        run_git(
            &["remote", "add", "origin", remote.to_str().unwrap()],
            &work
        )
        .status
        .success()
    );
    assert!(run_git(&["push", "origin", "main"], &work).status.success());
    assert!(
        run_git(&["symbolic-ref", "HEAD", "refs/heads/main"], &remote)
            .status
            .success()
    );
    remote
}

fn create_remote_with_gitignore(base: &Path) -> std::path::PathBuf {
    let remote = base.join("remote-with-ignore.git");
    assert!(
        run_git(&["init", "--bare", remote.to_str().unwrap()], base)
            .status
            .success()
    );

    let work = base.join("work-with-ignore");
    fs::create_dir_all(work.join("nested")).unwrap();
    assert!(run_git(&["init"], &work).status.success());
    assert!(
        run_git(&["config", "user.name", "T"], &work)
            .status
            .success()
    );
    assert!(
        run_git(&["config", "user.email", "t@example.com"], &work)
            .status
            .success()
    );
    fs::write(work.join("README.md"), "hello\n").unwrap();
    fs::write(work.join(".gitignore"), "ignored-root.log\n").unwrap();
    fs::write(work.join("nested").join(".gitignore"), "*.tmp\n").unwrap();
    assert!(
        run_git(
            &["add", "README.md", ".gitignore", "nested/.gitignore"],
            &work
        )
        .status
        .success()
    );
    assert!(
        run_git(&["commit", "-m", "initial with ignore files"], &work)
            .status
            .success()
    );
    assert!(run_git(&["branch", "-M", "main"], &work).status.success());
    assert!(
        run_git(
            &["remote", "add", "origin", remote.to_str().unwrap()],
            &work
        )
        .status
        .success()
    );
    assert!(run_git(&["push", "origin", "main"], &work).status.success());
    assert!(
        run_git(&["symbolic-ref", "HEAD", "refs/heads/main"], &remote)
            .status
            .success()
    );
    remote
}

fn create_empty_remote(base: &Path) -> std::path::PathBuf {
    let remote = base.join("empty-remote.git");
    assert!(
        run_git(&["init", "--bare", remote.to_str().unwrap()], base)
            .status
            .success()
    );
    remote
}

// =========================================================================
// Existing tests (updated for new output behavior)
// =========================================================================

#[test]
fn invalid_source_does_not_panic() {
    let temp = tempdir().unwrap();
    let dest = temp.path().join("dest");
    let output = run_libra(&["clone", "/", dest.to_str().unwrap()], temp.path());
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("fatal:"),
        "expected fatal message, got: {stderr}"
    );
    assert!(
        stderr.contains("LBR-REPO-001"),
        "expected error code, got: {stderr}"
    );
    assert!(
        stderr.to_ascii_lowercase().contains("hint"),
        "expected hint, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert_eq!(report.exit_code, 128);
    assert!(!stderr.contains("thread 'main' panicked"));
}

#[test]
fn missing_branch_keeps_preexisting_empty_destination() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let existing = temp.path().join("existing");
    fs::create_dir_all(&existing).unwrap();

    let output = run_libra(
        &[
            "clone",
            "-b",
            "nope",
            remote.to_str().unwrap(),
            existing.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(stderr.contains("remote branch"));
    assert!(stderr.contains("nope"));
    assert!(stderr.contains("LBR-REPO-003"));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(existing.is_dir());
    assert_eq!(fs::read_dir(&existing).unwrap().count(), 0);
}

#[test]
fn successful_clone_output_has_no_debug_noise() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone");

    let output = run_libra(
        &["clone", remote.to_str().unwrap(), dest.to_str().unwrap()],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Cloned into"),
        "expected clone summary on stdout, got: {stdout}"
    );
    assert!(
        stdout.contains("branch: main"),
        "expected branch info, got: {stdout}"
    );
    assert!(stderr.contains("Connecting to"));
    assert!(!stderr.contains(" INFO "));
    assert!(!stderr.contains(" WARN "));
    assert!(!stderr.contains("fatal: fatal:"));
    assert!(!stderr.contains('\u{2}'));
    assert!(dest.join("README.md").exists());
}

#[test]
fn successful_clone_initializes_vault() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let output = run_libra_with_home(
        &["clone", remote.to_str().unwrap(), dest.to_str().unwrap()],
        temp.path(),
        &home,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(
        dest.join(".libra").join("vault.db").exists(),
        "clone should initialize .libra/vault.db for vault-backed workflows"
    );

    // CS-02a AC2: cloned repository leaves `vault.signing` unset (unsigned by default).
    let signing_output = run_libra_with_home(&["config", "--get", "vault.signing"], &dest, &home);
    assert!(
        !signing_output.status.success(),
        "CS-02a AC2: vault.signing must be unset after clone, got stdout={:?}",
        String::from_utf8_lossy(&signing_output.stdout)
    );
    let cfg_list = run_libra_with_home(&["config", "--list"], &dest, &home);
    assert_eq!(cfg_list.status.code(), Some(0));
    assert!(
        !String::from_utf8_lossy(&cfg_list.stdout)
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "CS-02a AC2: config --list must not contain vault.signing after clone"
    );

    let gpg_output = run_libra_with_home(&["config", "--get", "vault.gpg.pubkey"], &dest, &home);
    assert_eq!(gpg_output.status.code(), Some(0));
    assert!(
        !String::from_utf8_lossy(&gpg_output.stdout)
            .trim()
            .is_empty()
    );
}

#[test]
fn clone_default_vault_signing_unset() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-json");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let output = run_libra_with_home(
        &[
            "--json",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
        &home,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "clone --json failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse clone --json output");
    assert_eq!(
        parsed["data"]["vault_signing"],
        serde_json::json!(false),
        "CS-02a AC1: clone --json must report vault_signing=false, got: {parsed}"
    );
}

#[test]
fn clone_converts_gitignore_files_to_visible_libraignore_files() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_gitignore(temp.path());
    let dest = temp.path().join("clone-ignore");

    let output = run_libra(
        &["clone", remote.to_str().unwrap(), dest.to_str().unwrap()],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read_to_string(dest.join(".libraignore")).unwrap(),
        "ignored-root.log\n"
    );
    assert_eq!(
        fs::read_to_string(dest.join("nested").join(".libraignore")).unwrap(),
        "*.tmp\n"
    );

    fs::write(dest.join("ignored-root.log"), "ignored\n").unwrap();
    fs::write(dest.join("nested").join("ignored.tmp"), "ignored\n").unwrap();
    fs::write(dest.join("visible.txt"), "visible\n").unwrap();

    let status = run_libra(&["status", "--short"], &dest);
    assert_eq!(
        status.status.code(),
        Some(0),
        "status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("?? .libraignore") && stdout.contains("?? nested/.libraignore"),
        "converted .libraignore files should remain visible, got: {stdout}"
    );
    assert!(
        stdout.contains("?? visible.txt"),
        "non-ignored untracked files should remain visible, got: {stdout}"
    );
    assert!(
        !stdout.contains("ignored-root.log") && !stdout.contains("ignored.tmp"),
        "converted ignore rules should hide matching files, got: {stdout}"
    );
}

#[test]
fn bare_clone_does_not_create_libraignore() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_gitignore(temp.path());
    let dest = temp.path().join("bare-ignore.git");

    let output = run_libra(
        &[
            "clone",
            "--bare",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "bare clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !dest.join(".libraignore").exists(),
        "bare clone should not create a worktree .libraignore"
    );
}

#[test]
fn machine_clone_suppresses_decorative_stderr() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-machine");

    let output = run_libra(
        &[
            "--machine",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "machine clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.trim().is_empty(),
        "machine clone should emit JSON on stdout"
    );
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout should be valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "clone");
    assert!(
        stderr.trim().is_empty(),
        "machine clone should suppress decorative stderr, got: {stderr}"
    );
    assert!(dest.join("README.md").exists());
}

#[test]
fn json_clone_does_not_leak_init_output() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-json");

    let output = run_libra(
        &[
            "--json",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "json clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout should be valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "clone");
    assert!(
        !stderr.contains("\"command\":\"init\"")
            && !stderr.contains("Creating repository layout ..."),
        "clone stderr should not leak init output, got: {stderr}"
    );
    assert!(dest.join("README.md").exists());
}

// =========================================================================
// New tests
// =========================================================================

#[test]
fn json_clone_success_schema() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-schema");

    let output = run_libra(
        &[
            "--json",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();

    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "clone");
    let data = &json["data"];
    assert!(data["path"].is_string());
    assert_eq!(data["bare"], false);
    assert!(data["remote_url"].is_string());
    assert_eq!(data["remote_name"], "origin");
    assert_eq!(data["branch"], "main");
    assert!(data["object_format"].is_string());
    assert!(data["repo_id"].is_string());
    assert!(data["vault_signing"].is_boolean());
    assert_eq!(data["shallow"], false);
    assert!(data["warnings"].is_array());
    assert_eq!(data["warnings"].as_array().unwrap().len(), 0);
    assert!(data.get("source_kind").is_none());
    assert!(data.get("cloud_site").is_none());
}

#[test]
fn json_clone_empty_remote() {
    let temp = tempdir().unwrap();
    let remote = create_empty_remote(temp.path());
    let dest = temp.path().join("clone-empty");

    let output = run_libra(
        &[
            "--json",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "json clone of empty repo failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap();

    assert_eq!(json["ok"], true);
    let data = &json["data"];
    assert!(
        data["branch"].is_null(),
        "empty remote should have branch: null"
    );
    let warnings = data["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("empty repository")),
        "expected empty repo warning, got: {warnings:?}"
    );
}

#[test]
fn machine_clone_single_line_json() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-machine-line");

    let output = run_libra(
        &[
            "--machine",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine stdout should be exactly 1 non-empty line, got: {non_empty_lines:?}"
    );
    let _json: serde_json::Value =
        serde_json::from_str(non_empty_lines[0]).expect("single line should be valid JSON");
}

#[test]
fn quiet_clone_no_output_on_success() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-quiet");

    let output = run_libra(
        &[
            "--quiet",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.trim().is_empty(),
        "quiet clone should produce no stdout, got: {stdout}"
    );
    assert!(
        stderr.trim().is_empty(),
        "quiet clone should produce no stderr, got: {stderr}"
    );
    assert!(dest.join("README.md").exists());
}

#[test]
fn error_code_cannot_infer_destination() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["clone", "///"], temp.path());
    assert_eq!(output.status.code(), Some(129));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert_eq!(report.exit_code, 129);
}

#[test]
fn error_code_destination_exists_non_empty() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("non-empty-dest");
    fs::create_dir_all(&dest).unwrap();
    fs::write(dest.join("blocker.txt"), "exists").unwrap();

    let output = run_libra(
        &["clone", remote.to_str().unwrap(), dest.to_str().unwrap()],
        temp.path(),
    );
    assert_ne!(output.status.code(), Some(0));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("LBR-CLI-003"),
        "expected LBR-CLI-003, got: {stderr}"
    );
    assert_eq!(report.exit_code, 129);
}

#[test]
fn error_code_missing_local_repo() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["clone", "/nonexistent/path/to/repo"], temp.path());
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("LBR-REPO-001"),
        "expected LBR-REPO-001 for missing local repo, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-001");
}

#[test]
fn error_code_remote_branch_not_found() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-bad-branch");

    let output = run_libra(
        &[
            "clone",
            "-b",
            "nonexistent-branch",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(128));

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(stderr.contains("nonexistent-branch"));
}

#[test]
fn hint_present_on_network_like_errors() {
    let temp = tempdir().unwrap();
    let output = run_libra(&["clone", "/nonexistent/path/to/repo"], temp.path());
    assert_ne!(output.status.code(), Some(0));

    let (stderr, _report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.to_ascii_lowercase().contains("hint"),
        "expected a hint in error output, got: {stderr}"
    );
}

#[test]
fn json_clone_init_output_isolation() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());
    let dest = temp.path().join("clone-isolation");

    let output = run_libra(
        &[
            "--json",
            "clone",
            remote.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(output.status.code(), Some(0));

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout should be a single valid JSON object");
    assert_eq!(
        json["command"], "clone",
        "unexpected command in JSON envelope"
    );
    assert_eq!(json["ok"], true);

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("\"progress\""),
        "json clone stderr should not contain fetch NDJSON progress, got: {stderr}"
    );
}
