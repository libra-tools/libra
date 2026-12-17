//! Windows P2 Batch 6 / PR-6A regressions (#1150, #1151, #1153, #1156).
//!
//! Covers CRLF smudge/config round-trips, `file://` remote archive paths,
//! Windows `PATHEXT` tool discovery, and quiet early stdout pipe shutdown.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use tempfile::{TempDir, tempdir};

struct CliFixture {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl CliFixture {
    fn new() -> Self {
        let temp = tempdir().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let home = root.join("home");
        let repo = root.join("repo");
        fs::create_dir_all(&home).expect("create isolated home");
        fs::create_dir_all(&repo).expect("create repo directory");
        Self {
            _temp: temp,
            root,
            home,
            repo,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let config_home = self.home.join(".config");
        let global_db = self.home.join(".libra").join("config.db");
        let system_db = self.home.join(".libra").join("system-config.db");
        fs::create_dir_all(&config_home).expect("create isolated config dir");

        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LIBRA_PAGER", "never")
            .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
            .env("LIBRA_TEST", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile_file);
        }
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args)
            .stdin(Stdio::null())
            .output()
            .expect("spawn libra")
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "libra {} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn init_repo(&self) {
        self.success(&self.repo, &["init", "--vault", "false"]);
        self.success(&self.repo, &["config", "user.name", "Windows Polish Test"]);
        self.success(
            &self.repo,
            &["config", "user.email", "windows-polish@example.test"],
        );
    }
}

fn file_url_for(path: &Path) -> String {
    #[cfg(windows)]
    {
        let slash_path = path.to_string_lossy().replace('\\', "/");
        let slash_path = slash_path.strip_prefix("//?/").unwrap_or(&slash_path);
        format!("file:///{}", slash_path.trim_start_matches('/'))
    }
    #[cfg(not(windows))]
    {
        format!("file://{}", path.to_string_lossy())
    }
}

#[test]
fn bat_eol_attribute_smudges_on_restore_and_status_is_clean() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::write(fixture.repo.join(".gitattributes"), "*.bat text eol=crlf\n")
        .expect("write attributes");
    fs::write(fixture.repo.join("run.bat"), b"echo hi\r\necho bye\r\n").expect("write batch file");

    fixture.success(&fixture.repo, &["add", ".gitattributes", "run.bat"]);
    fixture.success(
        &fixture.repo,
        &["commit", "-s", "--no-gpg-sign", "-m", "add batch"],
    );
    let oid = String::from_utf8(
        fixture
            .success(&fixture.repo, &["rev-parse", "HEAD:run.bat"])
            .stdout,
    )
    .expect("utf8 oid");
    let oid = oid.trim();
    let blob = fixture.success(&fixture.repo, &["cat-file", "-p", oid]);
    assert_eq!(
        blob.stdout, b"echo hi\necho bye\n",
        "stored blob must be LF-normalized"
    );

    fs::remove_file(fixture.repo.join("run.bat")).expect("remove batch file");
    fixture.success(&fixture.repo, &["restore", "run.bat"]);
    assert_eq!(
        fs::read(fixture.repo.join("run.bat")).expect("read restored batch"),
        b"echo hi\r\necho bye\r\n",
        "restore must materialize CRLF from text eol=crlf"
    );

    let status = fixture.success(&fixture.repo, &["status", "--short"]);
    assert!(
        status.stdout.is_empty(),
        "CRLF worktree must compare clean:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn core_autocrlf_true_smudges_restore_and_reports_clean() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.success(&fixture.repo, &["config", "core.autocrlf", "true"]);
    fs::write(fixture.repo.join("auto.txt"), b"first\nsecond\n").expect("write text");

    fixture.success(&fixture.repo, &["add", "auto.txt"]);
    fixture.success(
        &fixture.repo,
        &["commit", "-s", "--no-gpg-sign", "-m", "add auto text"],
    );
    fs::remove_file(fixture.repo.join("auto.txt")).expect("remove auto text");
    fixture.success(&fixture.repo, &["restore", "auto.txt"]);
    assert_eq!(
        fs::read(fixture.repo.join("auto.txt")).expect("read auto text"),
        b"first\r\nsecond\r\n"
    );

    let status = fixture.success(&fixture.repo, &["status", "--short"]);
    assert!(
        status.stdout.is_empty(),
        "core.autocrlf=true worktree must compare clean:\n{}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn archive_remote_file_url_resolves_local_repo() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::write(fixture.repo.join("hello.txt"), b"hello\n").expect("write tracked file");
    fixture.success(&fixture.repo, &["add", "hello.txt"]);
    fixture.success(
        &fixture.repo,
        &["commit", "-s", "--no-gpg-sign", "-m", "seed archive"],
    );

    // A separate target repository proves the `file://` URL selects the remote
    // repository rather than the invoking client's repository.
    let remote_repo = fixture.root.join("remote-repo");
    fs::create_dir_all(&remote_repo).expect("create remote repository directory");
    fixture.success(&remote_repo, &["init", "--vault", "false"]);
    fixture.success(
        &remote_repo,
        &["config", "user.name", "Remote Archive Test"],
    );
    fixture.success(
        &remote_repo,
        &["config", "user.email", "remote-archive@example.test"],
    );
    fs::write(remote_repo.join("archived.txt"), b"archived\n").expect("write remote file");
    fixture.success(&remote_repo, &["add", "archived.txt"]);
    fixture.success(
        &remote_repo,
        &["commit", "-s", "--no-gpg-sign", "-m", "seed remote archive"],
    );

    let output_path = fixture.root.join("remote.tar");
    let remote = format!("--remote={}", file_url_for(&remote_repo));
    let output_arg = output_path.to_string_lossy().into_owned();
    fixture.success(
        &fixture.repo,
        &[
            "archive",
            &remote,
            "--format=tar",
            "-o",
            &output_arg,
            "HEAD",
        ],
    );

    let bytes = fs::read(&output_path).expect("read archive output");
    assert!(
        bytes
            .windows(b"archived.txt".len())
            .any(|window| window == b"archived.txt"),
        "remote archive must come from the file:// target repository"
    );
}

#[cfg(windows)]
#[test]
fn mergetool_tool_help_detects_cmd_tool_on_path() {
    let fixture = CliFixture::new();
    let bin = fixture.root.join("bin");
    fs::create_dir_all(&bin).expect("create tool bin");
    fs::write(bin.join("code.cmd"), b"@echo off\r\n").expect("write code.cmd");

    let existing_path = std::env::var_os("PATH").unwrap_or_default();
    let joined_path = std::env::join_paths(
        std::iter::once(bin.clone()).chain(std::env::split_paths(&existing_path)),
    )
    .expect("join PATH");

    let output = fixture
        .command(&fixture.root, &["mergetool", "--tool-help"])
        .env("PATH", &joined_path)
        .output()
        .expect("run mergetool --tool-help");
    assert!(
        output.status.success(),
        "mergetool --tool-help failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("vscode") && line.contains("available")),
        "code.cmd should make vscode available:\n{stdout}"
    );
}

#[test]
fn early_stdout_pipe_close_exits_quietly_without_panic() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::write(fixture.repo.join("tracked.txt"), b"tracked\n").expect("write tracked");
    fixture.success(&fixture.repo, &["add", "tracked.txt"]);
    fixture.success(
        &fixture.repo,
        &["commit", "-s", "--no-gpg-sign", "-m", "seed refs"],
    );

    let mut child = fixture
        .command(&fixture.repo, &["for-each-ref", "--format=%(refname)"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra");
    drop(child.stdout.take());
    let output = child.wait_with_output().expect("wait for libra");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "early stdout close must exit cleanly\nstatus: {:?}\nstderr:\n{stderr}",
        output.status
    );
    assert!(
        stderr.trim().is_empty(),
        "early stdout close must not print panic or broken-pipe diagnostics:\n{stderr}"
    );
}
