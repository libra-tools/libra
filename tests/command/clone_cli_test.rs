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

/// Generate a real SSH host key fixture via `ssh-keygen` and return
/// `(key_type, base64_blob, sha256_fingerprint)`.
#[cfg(unix)]
fn generate_ssh_keygen_host_key(
    root: &Path,
    stem: &str,
    key_type_arg: &str,
) -> (String, String, String) {
    let key_base = root.join(stem);
    let pubfile = root.join(format!("{stem}.pub"));
    let mut cmd = Command::new("ssh-keygen");
    cmd.args([
        "-t",
        key_type_arg,
        "-f",
        key_base.to_str().unwrap(),
        "-N",
        "",
    ]);
    if key_type_arg == "rsa" {
        cmd.args(["-b", "2048"]);
    }
    assert!(
        cmd.status().expect("run ssh-keygen").success(),
        "ssh-keygen must generate {key_type_arg} fixture key"
    );
    let pubtext = fs::read_to_string(&pubfile).expect("read generated pubkey");
    let mut parts = pubtext.split_whitespace();
    let key_type = parts.next().expect("pubkey type").to_string();
    let blob = parts.next().expect("pubkey blob").to_string();
    let fp_out = Command::new("ssh-keygen")
        .args(["-E", "sha256", "-lf", pubfile.to_str().unwrap()])
        .output()
        .expect("run ssh-keygen -lf");
    assert!(fp_out.status.success(), "ssh-keygen -lf must succeed");
    let fp = String::from_utf8(fp_out.stdout)
        .expect("utf8 fingerprint")
        .split_whitespace()
        .nth(1)
        .expect("fingerprint token")
        .to_string();
    (key_type, blob, fp)
}

/// Seed a committed bare git remote for SSH clone CLI tests.
#[cfg(unix)]
fn init_bare_git_remote_for_clone(root: &Path, readme_body: &str) -> PathBuf {
    let remote_dir = root.join("remote.git");
    let work_dir = root.join("git_work");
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
    fs::write(work_dir.join("README.md"), readme_body).expect("write README");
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
    remote_dir
}

/// A fake `ssh` that reports a host-key verification failure on its first
/// invocation, then executes the remote command. The counter file drives the
/// state so a retry transport can succeed after an interactive accept.
#[cfg(unix)]
fn create_stateful_hostkey_ssh_script(root: &Path, counter: &Path, log: &Path) -> PathBuf {
    create_stateful_hostkey_ssh_script_with_policy(
        root,
        "hostkey_ssh.sh",
        counter,
        log,
        "ask",
        "Host key verification failed.",
    )
}

#[cfg(unix)]
fn create_stateful_hostkey_ssh_script_with_policy(
    root: &Path,
    filename: &str,
    counter: &Path,
    log: &Path,
    ssh_g_strict: &str,
    fail_stderr: &str,
) -> PathBuf {
    let script_path = root.join(filename);
    use std::os::unix::fs::PermissionsExt;
    let text = format!(
        r#"#!/bin/sh
set -eu
for arg in "$@"; do
  if [ "$arg" = "-G" ]; then
    printf 'host fakehost\nhostname fakehost\nport 22\nstricthostkeychecking {strict}\nuserknownhostsfile %s\n' "$HOME/.ssh/known_hosts"
    exit 0
  fi
done
count=0
[ -f '{counter}' ] && count=$(cat '{counter}')
printf '%s\n' "$@" >> '{log}'
printf '%s' "$((count+1))" > '{counter}'
if [ "$count" -lt 1 ]; then
  printf '%s\n' '{fail_stderr}' >&2
  exit 255
fi
remote_cmd=""
for arg in "$@"; do remote_cmd="$arg"; done
exec sh -c "$remote_cmd"
"#,
        strict = ssh_g_strict,
        counter = counter.to_string_lossy(),
        log = log.to_string_lossy(),
        fail_stderr = fail_stderr,
    );
    fs::write(&script_path, text).expect("write stateful ssh");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
        .expect("chmod stateful ssh");
    script_path
}

#[cfg(unix)]
fn create_keyscan_script(root: &Path, lines: &str, marker: Option<&Path>) -> PathBuf {
    let script_path = root.join("keyscan.sh");
    use std::os::unix::fs::PermissionsExt;
    let marker_cmd = match marker {
        Some(path) => format!("printf 'ran\\n' > '{}'\n", path.to_string_lossy()),
        None => String::new(),
    };
    let text = format!("#!/bin/sh\n{marker_cmd}cat <<'EOF'\n{lines}\nEOF\n");
    fs::write(&script_path, text).expect("write keyscan");
    fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755)).expect("chmod keyscan");
    script_path
}

/// Spawn `libra` under a real Unix `portable-pty` so stdin, stdout, and stderr
/// are all natural terminals without any `LIBRA_SSH_HOST_KEY_CONFIRM` override.
#[cfg(unix)]
fn run_libra_clone_in_pty(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, String)],
    wait_for_prompt: Option<&str>,
    input_bytes: Option<&[u8]>,
) -> (bool, String) {
    use std::io::{Read, Write};

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let home = cwd.join(".home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("create isolated home/config");

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_libra"));
    for arg in args {
        cmd.arg(arg);
    }
    cmd.cwd(cwd);
    cmd.env_clear();
    cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
    cmd.env("XDG_CONFIG_HOME", &config_home);
    cmd.env(
        "LIBRA_CONFIG_GLOBAL_DB",
        home.join(".libra").join("config.db"),
    );
    cmd.env(
        "LIBRA_CONFIG_SYSTEM_DB",
        home.join(".libra").join("system-config.db"),
    );
    cmd.env("LANG", "C");
    cmd.env("LC_ALL", "C");
    cmd.env("TERM", "dumb");
    cmd.env(LIBRA_TEST_ENV, "1");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    // Private HOME must be restored after any dynamic `extra_env` key.
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);

    let mut child = pair.slave.spawn_command(cmd).expect("spawn clone in pty");
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let sink = std::sync::Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
    let drain_sink = std::sync::Arc::clone(&sink);
    let drain = std::thread::spawn(move || {
        let mut buf = [0_u8; 4096];
        while let Ok(read) = reader.read(&mut buf) {
            if read == 0 {
                break;
            }
            drain_sink
                .lock()
                .expect("pty sink")
                .extend_from_slice(&buf[..read]);
        }
    });

    let mut writer = pair.master.take_writer().expect("pty writer");
    if let Some(needle) = wait_for_prompt {
        let prompt_deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let seen = String::from_utf8_lossy(&sink.lock().expect("pty sink")).into_owned();
            if seen.contains(needle) {
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                panic!(
                    "clone exited ({status:?}) before prompt containing '{needle}' appeared; output:\n{seen}"
                );
            }
            assert!(
                std::time::Instant::now() < prompt_deadline,
                "timed out waiting for prompt containing '{needle}'; output:\n{seen}"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        if let Some(bytes) = input_bytes {
            writer.write_all(bytes).expect("write answer into pty");
            writer.flush().expect("flush pty answer");
        }
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    let status = loop {
        match child.try_wait().expect("poll pty child") {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let seen = String::from_utf8_lossy(&sink.lock().expect("pty sink")).into_owned();
                panic!("libra clone did not exit within 60s on pty; output:\n{seen}");
            }
            None => std::thread::sleep(std::time::Duration::from_millis(25)),
        }
    };
    drop(writer);
    drop(pair.master);
    let _ = drain.join();
    let seen = String::from_utf8_lossy(&sink.lock().expect("pty sink")).into_owned();
    (status.success(), seen)
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_clone_ssh_host_key_interactive_accepts_and_writes_trust() {
    let root = tempdir().expect("clone interactive fixture root");
    let _config = ConfigDbFixture::new().expect("isolate configuration paths");
    let remote_dir = init_bare_git_remote_for_clone(root.path(), "interactive clone");
    let dest = root.path().join("clone-out");
    let counter = root.path().join("count");
    let log = root.path().join("ssh.log");

    let (key_type, blob, expected_fp) =
        generate_ssh_keygen_host_key(root.path(), "host_ed25519", "ed25519");
    let keyscan_line = format!("fakehost {key_type} {blob}");
    let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
    let keyscan = create_keyscan_script(root.path(), &keyscan_line, None);
    let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");

    let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());
    let (success, terminal) = run_libra_clone_in_pty(
        root.path(),
        &["clone", &remote_spec, dest.to_str().unwrap()],
        &[
            ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
            (
                "LIBRA_SSH_KEYSCAN_COMMAND",
                keyscan.to_string_lossy().into_owned(),
            ),
        ],
        Some("Are you sure you want to continue connecting"),
        Some(b"yes\n"),
    );

    assert!(
        success,
        "natural PTY interactive clone must succeed, terminal:\n{terminal}"
    );
    assert!(
        terminal.contains(&key_type) && terminal.contains(&expected_fp),
        "PTY prompt must show local algorithm and SHA-256 fingerprint ({key_type}, {expected_fp}), got:\n{terminal}"
    );
    assert!(dest.exists(), "clone must create the destination");
    assert!(
        known_hosts.exists(),
        "an accepted host key must write the known-hosts destination"
    );
    let content = fs::read_to_string(&known_hosts).expect("read known_hosts");
    assert!(
        content.contains(&keyscan_line),
        "known_hosts must contain the accepted host key, got: {content}"
    );
}

#[cfg(unix)]
#[test]
fn test_ssh_host_key_tty_integration_boundaries() {
    use std::{collections::BTreeSet, process::Stdio};

    let sentinel =
        b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIMockSentinelKey00000000000000000000000=\n";
    let mut executed = BTreeSet::new();

    // (a) Eligible full-TTY portable-pty reject and EOF: must reach keyscan and
    // prompt with local SHA-256 fingerprint, leave known_hosts sentinel
    // untouched, not retry discovery, and fail with untrusted error.
    for (case_id, answer_bytes) in [
        ("pty-reject", b"no\n".as_slice()),
        ("pty-eof", &[0x04_u8, 0x04_u8][..]),
    ] {
        let root = tempdir().expect("pty reject/eof root");
        let remote_dir = init_bare_git_remote_for_clone(root.path(), case_id);
        let dest = root.path().join("clone-out");
        let counter = root.path().join("count");
        let log = root.path().join("ssh.log");
        let marker = root.path().join("keyscan.marker");
        let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
        fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
        fs::write(&known_hosts, sentinel).expect("seed sentinel");

        let (key_type, blob, expected_fp) =
            generate_ssh_keygen_host_key(root.path(), "host_ed25519", "ed25519");
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
        let keyscan = create_keyscan_script(root.path(), &keyscan_line, Some(&marker));
        let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

        let (success, terminal) = run_libra_clone_in_pty(
            root.path(),
            &["clone", &remote_spec, dest.to_str().unwrap()],
            &[
                ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
                (
                    "LIBRA_SSH_KEYSCAN_COMMAND",
                    keyscan.to_string_lossy().into_owned(),
                ),
            ],
            Some("Are you sure you want to continue connecting"),
            Some(answer_bytes),
        );
        assert!(
            !success,
            "{case_id}: clone must fail when host key is not accepted, terminal:\n{terminal}"
        );
        assert!(
            marker.exists(),
            "{case_id}: eligible full-TTY unknown host must reach keyscan"
        );
        assert!(
            terminal.contains(&expected_fp),
            "{case_id}: prompt must show SHA-256 fingerprint {expected_fp}, terminal:\n{terminal}"
        );
        assert_eq!(
            fs::read(&known_hosts).expect("read sentinel").as_slice(),
            sentinel,
            "{case_id}: known_hosts sentinel must be unchanged byte-for-byte"
        );
        let attempts = fs::read_to_string(&counter)
            .expect("read counter")
            .trim()
            .parse::<u32>()
            .expect("parse attempt count");
        assert_eq!(
            attempts, 1,
            "{case_id}: must not retry discovery after reject/EOF"
        );
        assert!(
            !dest.exists(),
            "{case_id}: failed clone must not leave dest"
        );
        executed.insert(case_id.to_string());
    }

    // (b1) Eligible full-TTY changed host key: zero keyscan, zero prompt,
    // sentinel unchanged, changed-key error reported.
    {
        let case_id = "pty-changed";
        let root = tempdir().expect("pty changed root");
        let remote_dir = init_bare_git_remote_for_clone(root.path(), case_id);
        let dest = root.path().join("clone-out");
        let counter = root.path().join("count");
        let log = root.path().join("ssh.log");
        let marker = root.path().join("keyscan.marker");
        let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
        fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
        fs::write(&known_hosts, sentinel).expect("seed sentinel");

        let (key_type, blob, _) =
            generate_ssh_keygen_host_key(root.path(), "host_ed25519", "ed25519");
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let ssh = create_stateful_hostkey_ssh_script_with_policy(
            root.path(),
            "changed_ssh.sh",
            &counter,
            &log,
            "ask",
            "REMOTE HOST IDENTIFICATION HAS CHANGED; Host key verification failed.",
        );
        let keyscan = create_keyscan_script(root.path(), &keyscan_line, Some(&marker));
        let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

        let (success, terminal) = run_libra_clone_in_pty(
            root.path(),
            &["clone", &remote_spec, dest.to_str().unwrap()],
            &[
                ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
                (
                    "LIBRA_SSH_KEYSCAN_COMMAND",
                    keyscan.to_string_lossy().into_owned(),
                ),
            ],
            None,
            None,
        );
        assert!(!success, "{case_id}: changed key must fail");
        assert!(
            !marker.exists(),
            "{case_id}: changed key must never invoke keyscan"
        );
        assert!(
            !terminal.contains("The authenticity of host")
                && !terminal.contains("key fingerprint is")
                && !terminal.contains("Are you sure you want to continue connecting"),
            "{case_id}: changed key must not emit interactive prompt:\n{terminal}"
        );
        assert!(
            terminal.contains("SSH host identity has changed"),
            "{case_id}: must report changed host identity:\n{terminal}"
        );
        assert_eq!(
            fs::read(&known_hosts).expect("read sentinel").as_slice(),
            sentinel,
            "{case_id}: known_hosts sentinel must be unchanged"
        );
        executed.insert(case_id.to_string());
    }

    // (b2) Ineligible boundaries: json, machine, and non-TTY human pipe, each
    // tested with LIBRA_SSH_HOST_KEY_CONFIRM unset and set to "1".
    let boundary_cases: [(&str, Vec<&str>, bool, bool); 6] = [
        ("json-unset", vec!["--json"], true, false),
        ("json-override", vec!["--json"], true, true),
        ("machine-unset", vec!["--machine"], true, false),
        ("machine-override", vec!["--machine"], true, true),
        ("pipe-human-unset", vec![], false, false),
        ("pipe-human-override", vec![], false, true),
    ];
    for (case_id, prefix_args, use_pty, set_override) in boundary_cases {
        let root = tempdir().expect("boundary case root");
        let remote_dir = init_bare_git_remote_for_clone(root.path(), case_id);
        let dest = root.path().join("clone-out");
        let counter = root.path().join("count");
        let log = root.path().join("ssh.log");
        let marker = root.path().join("keyscan.marker");
        let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
        fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
        fs::write(&known_hosts, sentinel).expect("seed sentinel");

        let (key_type, blob, _) =
            generate_ssh_keygen_host_key(root.path(), "host_ed25519", "ed25519");
        let keyscan_line = format!("fakehost {key_type} {blob}");
        let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
        let keyscan = create_keyscan_script(root.path(), &keyscan_line, Some(&marker));
        let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

        let mut args: Vec<&str> = prefix_args;
        args.extend(["clone", &remote_spec, dest.to_str().unwrap()]);

        let combined = if use_pty {
            let mut env = vec![
                ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
                (
                    "LIBRA_SSH_KEYSCAN_COMMAND",
                    keyscan.to_string_lossy().into_owned(),
                ),
            ];
            if set_override {
                env.push(("LIBRA_SSH_HOST_KEY_CONFIRM", "1".to_string()));
            }
            let (success, terminal) = run_libra_clone_in_pty(root.path(), &args, &env, None, None);
            assert!(!success, "{case_id}: must fail closed");
            assert!(
                terminal.contains("LBR-NET-001"),
                "{case_id}: JSON/machine output must preserve LBR-NET-001, got:\n{terminal}"
            );
            terminal
        } else {
            let home = root.path().join(".home");
            let config_home = home.join(".config");
            fs::create_dir_all(&config_home).expect("create config home");
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
            cmd.current_dir(root.path())
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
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
                .env("LC_ALL", "C")
                .env(LIBRA_TEST_ENV, "1")
                .env("LIBRA_SSH_COMMAND", &ssh)
                .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .args(&args);
            if set_override {
                cmd.env("LIBRA_SSH_HOST_KEY_CONFIRM", "1");
            }
            let output = cmd.output().expect("run piped clone");
            assert!(!output.status.success(), "{case_id}: must fail closed");
            assert_eq!(output.status.code(), Some(128));
            let (_, report) = parse_cli_error_stderr(&output.stderr);
            assert_eq!(report.error_code, "LBR-NET-001", "{case_id}: {report:?}");
            format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            )
        };

        assert!(
            !marker.exists(),
            "{case_id}: ineligible boundary must not invoke keyscan"
        );
        assert!(
            !combined.contains("The authenticity of host")
                && !combined.contains("key fingerprint is")
                && !combined.contains("Are you sure you want to continue connecting"),
            "{case_id}: ineligible boundary must not emit interactive prompt:\n{combined}"
        );
        assert_eq!(
            fs::read(&known_hosts).expect("read sentinel").as_slice(),
            sentinel,
            "{case_id}: known_hosts sentinel must be unchanged byte-for-byte"
        );
        executed.insert(case_id.to_string());
    }

    let expected: BTreeSet<String> = [
        "pty-reject",
        "pty-eof",
        "pty-changed",
        "json-unset",
        "json-override",
        "machine-unset",
        "machine-override",
        "pipe-human-unset",
        "pipe-human-override",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(executed, expected);
}

/// Outside any repository, corrupt global/system config DBs or invalid
/// env/global/system `ssh.strictHostKeyChecking` values must fail closed before
/// invoking SSH or `ssh-keyscan`, preserving config-error classification (SHK-04).
#[cfg(unix)]
#[test]
fn test_clone_ssh_policy_read_error_blocks_transport() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempdir().expect("clone policy error root");
    let home = root.path().join(".home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("mkdir config home");

    let ssh_marker = root.path().join("ssh_ran");
    let keyscan_marker = root.path().join("keyscan_ran");
    let ssh_script = root.path().join("marker_ssh.sh");
    fs::write(
        &ssh_script,
        format!(
            "#!/bin/sh\nprintf 'ran\\n' > '{}'\nexit 0\n",
            ssh_marker.to_string_lossy()
        ),
    )
    .expect("write marker ssh");
    fs::set_permissions(&ssh_script, fs::Permissions::from_mode(0o755)).expect("chmod ssh");
    let keyscan_script = create_keyscan_script(root.path(), "", Some(&keyscan_marker));

    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    let isolated_cmd = |g_db: &Path, s_db: &Path| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.current_dir(root.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", g_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", s_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env(LIBRA_TEST_ENV, "1")
            .env("LIBRA_SSH_COMMAND", &ssh_script)
            .env("LIBRA_SSH_KEYSCAN_COMMAND", &keyscan_script);
        cmd
    };

    let dest = root.path().join("clone-dest");
    let assert_blocked =
        |label: &str, out: &std::process::Output, expected_code: &str, scope_fragment: &str| {
            assert!(
                !out.status.success(),
                "{label}: clone must fail closed, stderr: {}",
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
            assert!(!dest.exists(), "{label}: dest must not be created");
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

    // 1. Corrupt global DB.
    let corrupt_global = root.path().join("corrupt-global.db");
    fs::write(&corrupt_global, b"not-a-db").expect("corrupt global");
    let out = isolated_cmd(&corrupt_global, &system_db)
        .args(["clone", "git@fakehost:org/repo.git", dest.to_str().unwrap()])
        .output()
        .expect("clone corrupt global");
    assert_blocked("corrupt-global", &out, "LBR-IO-001", "global config");

    // 2. Corrupt system DB.
    let corrupt_system = root.path().join("corrupt-system.db");
    fs::write(&corrupt_system, b"not-a-db").expect("corrupt system");
    let out = isolated_cmd(&global_db, &corrupt_system)
        .args(["clone", "git@fakehost:org/repo.git", dest.to_str().unwrap()])
        .output()
        .expect("clone corrupt system");
    assert_blocked("corrupt-system", &out, "LBR-IO-001", "system config");

    // 3. Invalid env policy value.
    let out = isolated_cmd(&global_db, &system_db)
        .env("LIBRA_SSH_STRICT_HOST_KEY_CHECKING", "invalid-clone-env")
        .args(["clone", "git@fakehost:org/repo.git", dest.to_str().unwrap()])
        .output()
        .expect("clone invalid env");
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
                "bogus-sys",
            ])
            .output()
            .expect("seed invalid system")
            .status
            .success()
    );
    let out = isolated_cmd(&global_db, &system_db)
        .args(["clone", "git@fakehost:org/repo.git", dest.to_str().unwrap()])
        .output()
        .expect("clone invalid system");
    assert_blocked("invalid-system", &out, "LBR-CLI-002", "system config");

    // 5. Invalid global policy value (overrides system).
    assert!(
        isolated_cmd(&global_db, &system_db)
            .args([
                "config",
                "set",
                "--global",
                "ssh.strictHostKeyChecking",
                "bogus-glb",
            ])
            .output()
            .expect("seed invalid global")
            .status
            .success()
    );
    let out = isolated_cmd(&global_db, &system_db)
        .args(["clone", "git@fakehost:org/repo.git", dest.to_str().unwrap()])
        .output()
        .expect("clone invalid global");
    assert_blocked("invalid-global", &out, "LBR-CLI-002", "global config");
}

/// Natural PTY `clone` with Libra policy unset and OpenSSH effective
/// `stricthostkeychecking true` must fail closed without invoking keyscan,
/// prompting, or modifying `.home/.ssh/known_hosts` (SHK-02).
#[cfg(unix)]
#[test]
fn test_clone_ssh_openssh_strict_yes_never_prompts() {
    let root = tempdir().expect("openssh strict yes root");
    let remote_dir = init_bare_git_remote_for_clone(root.path(), "strict-yes");
    let dest = root.path().join("clone-out");
    let counter = root.path().join("count");
    let log = root.path().join("ssh.log");
    let marker = root.path().join("keyscan.marker");
    let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
    let sentinel =
        b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelStrictYes000000000000000=\n";
    fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
    fs::write(&known_hosts, sentinel).expect("seed sentinel");

    let (key_type, blob, _) =
        generate_ssh_keygen_host_key(root.path(), "strict_ed25519", "ed25519");
    let keyscan_line = format!("fakehost {key_type} {blob}");
    let ssh = create_stateful_hostkey_ssh_script_with_policy(
        root.path(),
        "strict_yes_ssh.sh",
        &counter,
        &log,
        "true",
        "Host key verification failed.",
    );
    let keyscan = create_keyscan_script(root.path(), &keyscan_line, Some(&marker));
    let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

    let (success, terminal) = run_libra_clone_in_pty(
        root.path(),
        &["clone", &remote_spec, dest.to_str().unwrap()],
        &[
            ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
            (
                "LIBRA_SSH_KEYSCAN_COMMAND",
                keyscan.to_string_lossy().into_owned(),
            ),
        ],
        None,
        None,
    );

    assert!(
        !success,
        "OpenSSH effective strict=true must fail closed, terminal:\n{terminal}"
    );
    assert!(
        !marker.exists(),
        "OpenSSH effective strict=true must never invoke ssh-keyscan"
    );
    assert!(
        !terminal.contains("The authenticity of host")
            && !terminal.contains("Are you sure you want to continue connecting"),
        "OpenSSH effective strict=true must never emit acceptance prompt:\n{terminal}"
    );
    assert!(
        terminal.contains("SSH host key could not be verified"),
        "unknown host-key error must be preserved:\n{terminal}"
    );
    assert_eq!(
        fs::read(&known_hosts).expect("read sentinel").as_slice(),
        sentinel,
        "known_hosts sentinel must be untouched byte-for-byte"
    );
    assert!(!dest.exists(), "failed clone must not leave destination");
}

/// Natural PTY `clone` receiving mixed invalid + multi-key host-key candidates:
/// answering `yes` preserves pre-existing sentinel bytes, explains that `yes`
/// trusts all displayed keys, excludes invalid entries, appends the exact
/// validated set, and succeeds on retry (SHK-05).
#[cfg(unix)]
#[test]
fn test_clone_ssh_multikey_yes_preserves_existing_trust() {
    let root = tempdir().expect("multikey yes root");
    let remote_dir = init_bare_git_remote_for_clone(root.path(), "multikey-yes");
    let dest = root.path().join("clone-out");
    let counter = root.path().join("count");
    let log = root.path().join("ssh.log");
    let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
    let sentinel =
        b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelMultiYes0000000000000000=\n";
    fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
    fs::write(&known_hosts, sentinel).expect("seed sentinel");

    let (ed_type, ed_blob, ed_fp) =
        generate_ssh_keygen_host_key(root.path(), "multi_ed25519", "ed25519");
    let (ec_type, ec_blob, ec_fp) =
        generate_ssh_keygen_host_key(root.path(), "multi_ecdsa", "ecdsa");
    let mixed_keyscan = format!(
        "fakehost ssh-ed25519 !!!invalid-front!!!\n\
         fakehost {ed_type} {ed_blob}\n\
         fakehost ssh-rsa {ed_blob}\n\
         fakehost {ec_type} {ec_blob}\n\
         fakehost ssh-ed25519 AAAATruncated"
    );
    let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
    let keyscan = create_keyscan_script(root.path(), &mixed_keyscan, None);
    let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

    let (success, terminal) = run_libra_clone_in_pty(
        root.path(),
        &["clone", &remote_spec, dest.to_str().unwrap()],
        &[
            ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
            (
                "LIBRA_SSH_KEYSCAN_COMMAND",
                keyscan.to_string_lossy().into_owned(),
            ),
        ],
        Some("Are you sure you want to continue connecting"),
        Some(b"yes\n"),
    );

    assert!(
        success,
        "multikey yes clone must retry and succeed, terminal:\n{terminal}"
    );
    assert!(
        terminal.contains("trust all displayed keys"),
        "prompt must explain yes trusts all displayed keys:\n{terminal}"
    );
    assert!(
        terminal.contains(&format!("{ed_type} key fingerprint is {ed_fp}."))
            && terminal.contains(&format!("{ec_type} key fingerprint is {ec_fp}.")),
        "prompt must bind each validated algorithm and fingerprint:\n{terminal}"
    );
    assert!(
        !terminal.contains("ssh-rsa"),
        "mismatched invalid ssh-rsa entry must not appear in prompt:\n{terminal}"
    );
    assert!(dest.join("README.md").exists());

    let actual = fs::read(&known_hosts).expect("read known_hosts");
    let mut expected = sentinel.to_vec();
    expected.extend_from_slice(
        format!("fakehost {ed_type} {ed_blob}\nfakehost {ec_type} {ec_blob}\n").as_bytes(),
    );
    assert_eq!(
        actual, expected,
        "known_hosts must preserve sentinel and append ONLY the exact validated candidates"
    );
}

/// Natural PTY `clone` with multiple valid host keys: entering one `ssh-keygen`
/// verified SHA-256 fingerprint appends ONLY that matched key while preserving
/// existing sentinel trust and leaving the unselected key absent (SHK-06).
#[cfg(unix)]
#[test]
fn test_clone_ssh_multikey_fingerprint_trust_is_scoped() {
    let root = tempdir().expect("multikey fp root");
    let remote_dir = init_bare_git_remote_for_clone(root.path(), "multikey-fp");
    let dest = root.path().join("clone-out");
    let counter = root.path().join("count");
    let log = root.path().join("ssh.log");
    let known_hosts = root.path().join(".home").join(".ssh").join("known_hosts");
    let sentinel =
        b"sentinel.example ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAISentinelMultiFp00000000000000000=\n";
    fs::create_dir_all(known_hosts.parent().unwrap()).expect("create .ssh");
    fs::write(&known_hosts, sentinel).expect("seed sentinel");

    let (ed_type, ed_blob, ed_fp) =
        generate_ssh_keygen_host_key(root.path(), "scoped_ed25519", "ed25519");
    let (ec_type, ec_blob, ec_fp) =
        generate_ssh_keygen_host_key(root.path(), "scoped_ecdsa", "ecdsa");
    let mixed_keyscan = format!(
        "fakehost ssh-ed25519 !!!invalid-front!!!\n\
         fakehost {ed_type} {ed_blob}\n\
         fakehost {ec_type} {ec_blob}\n\
         fakehost ssh-ed25519 AAAATruncated"
    );
    let ssh = create_stateful_hostkey_ssh_script(root.path(), &counter, &log);
    let keyscan = create_keyscan_script(root.path(), &mixed_keyscan, None);
    let remote_spec = format!("git@fakehost:{}", remote_dir.to_string_lossy());

    let answer = format!("{ec_fp}\n");
    let (success, terminal) = run_libra_clone_in_pty(
        root.path(),
        &["clone", &remote_spec, dest.to_str().unwrap()],
        &[
            ("LIBRA_SSH_COMMAND", ssh.to_string_lossy().into_owned()),
            (
                "LIBRA_SSH_KEYSCAN_COMMAND",
                keyscan.to_string_lossy().into_owned(),
            ),
        ],
        Some("Are you sure you want to continue connecting"),
        Some(answer.as_bytes()),
    );

    assert!(
        success,
        "single-fingerprint clone must retry and succeed, terminal:\n{terminal}"
    );
    assert!(
        terminal.contains(&ed_fp) && terminal.contains(&ec_fp),
        "prompt must display both valid fingerprints:\n{terminal}"
    );
    assert!(dest.join("README.md").exists());

    let actual = fs::read(&known_hosts).expect("read known_hosts");
    let mut expected = sentinel.to_vec();
    expected.extend_from_slice(format!("fakehost {ec_type} {ec_blob}\n").as_bytes());
    assert_eq!(
        actual, expected,
        "known_hosts must preserve sentinel and append ONLY the selected ecdsa key"
    );
    assert!(
        !String::from_utf8_lossy(&actual).contains(&ed_blob),
        "unselected ed25519 key must not be written"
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

#[test]
fn gic13_clone_template_empty_bare_and_long_path_warning() {
    let temp = tempdir().unwrap();
    let remote = create_remote_with_main(temp.path());

    // TC-3565: `clone --template= --bare` succeeds with zero template hooks/exclude.
    let bare_dest = temp.path().join("bare.git");
    let output = run_libra(
        &[
            "clone",
            "--template=",
            "--bare",
            remote.to_str().unwrap(),
            bare_dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!bare_dest.join("info/exclude").exists());

    // ENAMETOOLONG (>10,000 char) template warns and still completes clone.
    let long_tpl = "a".repeat(10_001);
    let long_dest = temp.path().join("long-tpl-clone");
    let long_out = run_libra(
        &[
            "clone",
            &format!("--template={long_tpl}"),
            remote.to_str().unwrap(),
            long_dest.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_eq!(
        long_out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&long_out.stderr)
    );
    let long_stderr = String::from_utf8_lossy(&long_out.stderr);
    assert!(
        long_stderr.contains("warning: templates not found in"),
        "expected ENAMETOOLONG template warning, got: {long_stderr}"
    );
    assert!(long_dest.join(".libra").is_dir());
}
