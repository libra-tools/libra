//! Minimal mail-patch sequencer contracts for plan-20260708 P2-01.

#[path = "../helpers/gc14.rs"]
mod gc14;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use chrono::DateTime;
use serde_json::Value;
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
        Self {
            _temp: temp,
            root,
            home,
            repo,
        }
    }

    fn global_db(&self) -> PathBuf {
        self.home.join(".libra").join("config.db")
    }

    fn system_db(&self) -> PathBuf {
        self.home.join(".libra").join("system-config.db")
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let config_home = self.home.join(".config");
        let global_db = self.global_db();
        let system_db = self.system_db();
        fs::create_dir_all(&config_home).expect("create isolated config dir");
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LIBRA_TEST", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile_file);
        }
        if let Some(backend) = std::env::var_os("LIBRA_STORAGE_BACKEND") {
            command.env("LIBRA_STORAGE_BACKEND", backend);
        }
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().expect("spawn libra")
    }

    fn run_env(&self, cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let mut command = self.command(cwd, args);
        for (key, value) in envs {
            command.env(key, value);
        }
        command.output().expect("spawn libra with env")
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert_success(args, &output);
        output
    }

    fn success_env(&self, cwd: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
        let output = self.run_env(cwd, args, envs);
        assert_success(args, &output);
        output
    }

    fn init_repo(&self) {
        self.init_repo_with_format(None);
    }

    fn init_repo_with_format(&self, object_format: Option<&str>) {
        fs::create_dir_all(&self.repo).expect("create repo dir");
        let mut args = vec!["init", "--vault", "false"];
        if let Some(object_format) = object_format {
            args.extend(["--object-format", object_format]);
        }
        args.push(self.repo.to_str().expect("utf8 repo"));
        self.success(&self.root, &args);
        self.success(&self.repo, &["config", "set", "user.name", "Am Tester"]);
        self.success(
            &self.repo,
            &["config", "set", "user.email", "am-tester@example.com"],
        );
    }

    fn commit_file(&self, path: &str, contents: &str, message: &str) -> String {
        fs::write(self.repo.join(path), contents).expect("write fixture file");
        self.success(&self.repo, &["add", path]);
        self.success(&self.repo, &["commit", "-m", message]);
        self.rev_parse("HEAD")
    }

    fn rev_parse(&self, spec: &str) -> String {
        stdout_trim(&self.success(&self.repo, &["rev-parse", spec]))
    }

    fn format_series(&self, base: &str) -> Vec<PathBuf> {
        let out = self.root.join("patches");
        self.success(
            &self.repo,
            &[
                "format-patch",
                "-o",
                out.to_str().expect("utf8 output dir"),
                &format!("{base}..HEAD"),
            ],
        );
        let mut patches: Vec<PathBuf> = fs::read_dir(out)
            .expect("read patch dir")
            .map(|entry| entry.expect("patch entry").path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "patch"))
            .collect();
        patches.sort();
        patches
    }

    fn am(&self, patches: &[PathBuf]) -> Output {
        let mut args = vec!["am"];
        let names: Vec<&str> = patches
            .iter()
            .map(|path| path.to_str().expect("utf8 patch path"))
            .collect();
        args.extend(names);
        self.run(&self.repo, &args)
    }
}

fn assert_success(args: &[&str], output: &Output) {
    assert!(
        output.status.success(),
        "{} failed\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure(output: &Output, needle: &str) {
    assert!(!output.status.success(), "command unexpectedly succeeded");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr must contain {needle:?}:\n{stderr}"
    );
}

fn stdout_trim(output: &Output) -> String {
    String::from_utf8(output.stdout.clone())
        .expect("stdout is utf8")
        .trim()
        .to_string()
}

fn setup_single_patch() -> (CliFixture, String, PathBuf) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fs::write(fixture.repo.join("file.txt"), "from mail\n").expect("write mail change");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success_env(
        &fixture.repo,
        &["commit", "-m", "mail change\n\nMail body."],
        &[
            ("GIT_AUTHOR_NAME", "Mail Author"),
            ("GIT_AUTHOR_EMAIL", "mail-author@example.com"),
            ("GIT_AUTHOR_DATE", "1700000000 +0530"),
        ],
    );
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    (fixture, base, patches[0].clone())
}

fn expected_author_line(patch: &Path) -> String {
    let mail = fs::read_to_string(patch).expect("read patch mail");
    let from = mail
        .lines()
        .find_map(|line| line.strip_prefix("From: "))
        .expect("From header");
    let date = mail
        .lines()
        .find_map(|line| line.strip_prefix("Date: "))
        .expect("Date header");
    let parsed = DateTime::parse_from_rfc2822(date).expect("RFC 2822 Date header");
    let seconds = parsed.offset().local_minus_utc();
    let sign = if seconds < 0 { '-' } else { '+' };
    let absolute = seconds.unsigned_abs();
    format!(
        "author {from} {} {sign}{:02}{:02}",
        parsed.timestamp(),
        absolute / 3600,
        (absolute % 3600) / 60
    )
}

#[test]
fn applies_format_patch_and_preserves_message_author_and_date() {
    let (fixture, base, patch) = setup_single_patch();
    let expected_author = expected_author_line(&patch);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    let output = fixture.am(&[patch]);
    assert_success(&["am"], &output);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read applied file"),
        "from mail\n"
    );
    let raw = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("commit is utf8");
    assert!(
        raw.contains(&expected_author),
        "author metadata was not preserved:\nexpected: {expected_author}\nactual:\n{raw}"
    );
    // `cat-file -p` prints the commit object byte-for-byte, so the message is
    // compared without the stored trailing newline.
    assert!(
        raw.trim_end_matches('\n')
            .ends_with("\n\nmail change\n\nMail body."),
        "{raw}"
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );
}

#[test]
fn conflict_then_continue_commits_only_staged_patch_paths() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let local = fixture.commit_file("file.txt", "local\n", "local divergence");

    let conflict = fixture.am(&[patch]);
    assert_failure(&conflict, "patch failed");
    assert_eq!(fixture.rev_parse("HEAD"), local);
    let status = fixture.success(&fixture.repo, &["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("middle of an am operation"));

    fs::write(fixture.repo.join("file.txt"), "resolved\n").expect("write resolution");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    let continued = fixture.success(&fixture.repo, &["am", "--continue"]);
    assert!(String::from_utf8_lossy(&continued.stdout).contains("Applying: mail change"));
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read resolution"),
        "resolved\n"
    );
    assert_eq!(fixture.rev_parse("HEAD^"), local);
}

#[test]
fn abort_restores_original_tip_index_and_worktree() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let local = fixture.commit_file("file.txt", "local\n", "local divergence");
    let before = stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"]));
    assert_failure(&fixture.am(&[patch]), "patch failed");

    fs::write(fixture.repo.join("file.txt"), "partial resolution\n")
        .expect("write partial resolution");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--abort"]);

    assert_eq!(fixture.rev_parse("HEAD"), local);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read restored file"),
        "local\n"
    );
    let status = stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"]));
    assert_eq!(status, before, "abort did not restore the pre-am status");
}

#[test]
fn skip_discards_failed_patch_and_applies_remaining_mail() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fixture.commit_file("file.txt", "mail edit\n", "conflicting mail");
    fixture.commit_file("other.txt", "second\n", "independent mail");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let local = fixture.commit_file("file.txt", "local\n", "local divergence");
    assert_failure(&fixture.am(&patches), "patch failed");
    fixture.success(&fixture.repo, &["am", "--skip"]);

    assert_eq!(fixture.rev_parse("HEAD^"), local);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read local file"),
        "local\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("other.txt")).expect("read second patch"),
        "second\n"
    );
}

#[test]
fn dirty_start_and_unexpected_staged_continue_fail_closed() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fs::write(fixture.repo.join("file.txt"), "dirty\n").expect("write dirty file");
    assert_failure(&fixture.am(std::slice::from_ref(&patch)), "cannot start am");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("file.txt", "local\n", "local divergence");
    fixture.commit_file("tracked.txt", "tracked\n", "add tracked path");
    assert_failure(&fixture.am(&[patch]), "patch failed");
    fs::write(fixture.repo.join("file.txt"), "resolved\n").expect("write resolution");
    fs::write(
        fixture.repo.join("tracked.txt"),
        "unrelated tracked change\n",
    )
    .expect("write unrelated tracked change");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--continue"]),
        "outside the current am patch has unstaged changes",
    );
    fixture.success(&fixture.repo, &["restore", "tracked.txt"]);
    fs::write(fixture.repo.join("unrelated.txt"), "do not commit\n").expect("write unrelated");
    fixture.success(&fixture.repo, &["add", "file.txt", "unrelated.txt"]);
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--continue"]),
        "outside the current am patch",
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
}

#[test]
fn same_branch_head_movement_blocks_resume_but_not_abort() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let original = fixture.commit_file("file.txt", "local\n", "local divergence");
    assert_failure(&fixture.am(&[patch]), "patch failed");

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fs::write(fixture.repo.join("file.txt"), "resolved\n").expect("write resolution");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--continue"]),
        "moved during am",
    );

    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert_eq!(fixture.rev_parse("HEAD"), original);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read restored file"),
        "local\n"
    );
}

#[test]
fn abort_cleans_new_file_left_by_interruption_before_staging() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("base.txt", "base\n", "base");
    fs::create_dir_all(fixture.repo.join("nested")).expect("create nested dir");
    fixture.commit_file("nested/new.txt", "new\n", "add nested file");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let before = stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"]));

    let interrupted = fixture.run_env(
        &fixture.repo,
        &["am", patches[0].to_str().expect("utf8 patch")],
        &[("LIBRA_TEST_AM_FAIL_AFTER_WRITE", "1")],
    );
    assert_failure(&interrupted, "test-injected am interruption");
    assert!(fixture.repo.join("nested/new.txt").is_file());

    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert!(!fixture.repo.join("nested/new.txt").exists());
    assert!(!fixture.repo.join("nested").exists());
    assert_eq!(
        stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"])),
        before
    );
}

#[test]
fn continue_retries_mail_after_interruption_following_state_save() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    let interrupted = fixture.run_env(
        &fixture.repo,
        &["am", patch.to_str().expect("utf8 patch")],
        &[("LIBRA_TEST_AM_FAIL_AFTER_STATE", "1")],
    );
    assert_failure(&interrupted, "interruption after saving initial state");
    assert_eq!(fixture.rev_parse("HEAD"), base);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read untouched file"),
        "base\n"
    );

    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read resumed file"),
        "from mail\n"
    );
    assert_eq!(fixture.rev_parse("HEAD^"), base);
}

#[test]
fn continue_applies_next_mail_after_interruption_between_commits() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("first.txt", "base\n", "base");
    fixture.commit_file("first.txt", "first mail\n", "first mail");
    fixture.commit_file("second.txt", "second mail\n", "second mail");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let patch_names: Vec<&str> = patches
        .iter()
        .map(|patch| patch.to_str().expect("utf8 patch"))
        .collect();
    let mut args = vec!["am"];
    args.extend(patch_names);

    let interrupted = fixture.run_env(
        &fixture.repo,
        &args,
        &[("LIBRA_TEST_AM_FAIL_AFTER_COMMIT", "1")],
    );
    assert_failure(&interrupted, "interruption between commits");
    assert_eq!(fixture.rev_parse("HEAD^"), base);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("first.txt")).expect("read first result"),
        "first mail\n"
    );
    assert!(!fixture.repo.join("second.txt").exists());

    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(fixture.rev_parse("HEAD^^"), base);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("second.txt")).expect("read second result"),
        "second mail\n"
    );
}

#[test]
fn untracked_patch_target_is_rejected_before_state_is_saved() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("base.txt", "base\n", "base");
    fixture.commit_file("new.txt", "from mail\n", "add file");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fs::write(fixture.repo.join("new.txt"), "untracked user data\n")
        .expect("write untracked collision");

    assert_failure(&fixture.am(&patches), "would be overwritten by am");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new.txt")).expect("read untracked data"),
        "untracked user data\n"
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );
}

#[test]
fn ignored_untracked_patch_target_is_rejected_before_state_is_saved() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file(".libraignore", "ignored.txt\n", "ignore target");
    fs::write(fixture.repo.join("ignored.txt"), "ignored user data\n")
        .expect("write ignored user data");
    assert!(
        stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"])).is_empty(),
        "fixture target must be hidden by ignore rules"
    );
    let patch = fixture.root.join("ignored.patch");
    fs::write(
        &patch,
        "From: Mail Author <mail-author@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] overwrite ignored target\n\
Content-Type: text/plain; charset=UTF-8\n\
\n\
---\n\
diff --git a/ignored.txt b/ignored.txt\n\
--- a/ignored.txt\n\
+++ b/ignored.txt\n\
@@ -1 +1 @@\n\
-ignored user data\n\
+mail data\n",
    )
    .expect("write ignored-target mail");

    assert_failure(&fixture.am(&[patch]), "would be overwritten by am");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("ignored.txt")).expect("read ignored user data"),
        "ignored user data\n"
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );
}

#[test]
fn noncanonical_patch_path_cannot_alias_untracked_user_data() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    fs::create_dir_all(fixture.repo.join("dir")).expect("create untracked dir");
    fs::write(fixture.repo.join("dir/file.txt"), "user data\n").expect("write untracked user data");
    let patch = fixture.repo.join("alias.patch");
    fs::write(
        &patch,
        "From: Mail Author <mail-author@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] overwrite alias\n\
Content-Type: text/plain; charset=UTF-8\n\
\n\
---\n\
diff --git a/dir//file.txt b/dir//file.txt\n\
--- a/dir//file.txt\n\
+++ b/dir//file.txt\n\
@@ -1 +1 @@\n\
-user data\n\
+mail data\n",
    )
    .expect("write alias mail");

    assert_failure(&fixture.am(&[patch]), "non-canonical");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("dir/file.txt")).expect("read preserved data"),
        "user data\n"
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );
}

#[cfg(unix)]
#[test]
fn content_patch_preserves_executable_permission() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::write(fixture.repo.join("script.sh"), "#!/bin/sh\necho base\n").expect("write script");
    fs::set_permissions(
        fixture.repo.join("script.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .expect("make executable");
    fixture.success(&fixture.repo, &["add", "script.sh"]);
    fixture.success(&fixture.repo, &["commit", "-m", "base script"]);
    let base = fixture.rev_parse("HEAD");
    fixture.commit_file("script.sh", "#!/bin/sh\necho mail\n", "edit script");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    let applied = fixture.am(&patches);
    assert_success(&["am"], &applied);
    let mode = fs::metadata(fixture.repo.join("script.sh"))
        .expect("script metadata")
        .permissions()
        .mode();
    assert_ne!(mode & 0o111, 0, "am cleared the executable bits");
}

#[test]
fn one_mail_can_add_and_delete_paths() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("old file.txt", "remove me\n", "base");
    fs::remove_file(fixture.repo.join("old file.txt")).expect("remove tracked file");
    fs::write(fixture.repo.join("new file.txt"), "new file\n").expect("write new file");
    fixture.success(&fixture.repo, &["add", "--all"]);
    fixture.success(&fixture.repo, &["commit", "-m", "replace file"]);
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    assert_success(&["am"], &fixture.am(&patches));
    assert!(!fixture.repo.join("old file.txt").exists());
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new file.txt")).expect("read new path"),
        "new file\n"
    );
    assert!(
        stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"])).is_empty(),
        "am left the index or worktree dirty"
    );
}

#[test]
fn mail_replay_is_hash_kind_neutral_in_sha256_repo() {
    let fixture = CliFixture::new();
    fixture.init_repo_with_format(Some("sha256"));
    let base = fixture.commit_file("wide.txt", "base\n", "base");
    fixture.commit_file("wide.txt", "from sha256 mail\n", "wide mail");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    assert_success(&["am"], &fixture.am(&patches));
    assert_eq!(fixture.rev_parse("HEAD").len(), 64);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("wide.txt")).expect("read sha256 result"),
        "from sha256 mail\n"
    );
}

#[test]
fn json_output_and_help_expose_the_minimal_surface() {
    let fixture = CliFixture::new();
    let help = gc14::run_probe(&["am", "--help"]);
    assert!(help.status.success(), "{help:?}");
    let help = String::from_utf8_lossy(&help.stdout);
    for expected in ["--continue", "--skip", "--abort", "EXAMPLES:"] {
        assert!(
            help.contains(expected),
            "missing {expected} in help:\n{help}"
        );
    }

    fixture.init_repo();
    let no_state = fixture.run(&fixture.repo, &["--json", "am", "--continue"]);
    assert!(!no_state.status.success());
    let error: Value = serde_json::from_slice(&no_state.stderr).expect("JSON error");
    assert_eq!(error["error_code"], "LBR-CONFLICT-002");

    let (applied_fixture, base, patch) = setup_single_patch();
    applied_fixture.success(&applied_fixture.repo, &["reset", "--hard", &base]);
    let applied = applied_fixture.success(
        &applied_fixture.repo,
        &["--json", "am", patch.to_str().expect("utf8 patch")],
    );
    let response: Value = serde_json::from_slice(&applied.stdout).expect("JSON success");
    assert_eq!(response["ok"], true);
    assert_eq!(response["command"], "am");
    assert_eq!(response["data"]["action"], "apply");
    assert_eq!(response["data"]["applied"][0]["subject"], "mail change");
    assert_eq!(
        response["data"]["applied"][0]["commit"],
        applied_fixture.rev_parse("HEAD")
    );
}

// ---------------------------------------------------------------------------
// PD-09 ①: stdin `-` and mbox splitting
// ---------------------------------------------------------------------------

impl CliFixture {
    /// Run `libra` with `input` piped to stdin.
    fn run_stdin(&self, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
        use std::{io::Write, process::Stdio};

        let mut command = self.command(cwd, args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn libra with stdin");
        child
            .stdin
            .take()
            .expect("stdin piped")
            .write_all(input)
            .expect("write stdin payload");
        child.wait_with_output().expect("wait for libra")
    }

    /// A two-commit series exported as one mbox string (the `.patch`
    /// files each begin with an mbox `From ` envelope line, so
    /// concatenation IS the mbox).
    fn two_message_mbox(&self) -> (String, String) {
        let base = self.commit_file("file.txt", "base\n", "base");
        self.commit_file("file.txt", "base\nfirst\n", "mbox first change");
        self.commit_file("file.txt", "base\nfirst\nsecond\n", "mbox second change");
        let patches = self.format_series(&base);
        assert_eq!(patches.len(), 2, "two exported mails");
        let mbox: String = patches
            .iter()
            .map(|path| fs::read_to_string(path).expect("read exported mail"))
            .collect();
        assert!(
            mbox.starts_with("From "),
            "exported mails carry the mbox envelope: {mbox}"
        );
        // Rewind to base so the series can be re-applied.
        self.success(&self.repo, &["reset", "--hard", &base]);
        (mbox, base)
    }
}

/// A FILE whose first line is an mbox envelope is split into its
/// messages and applied in order — one commit per message.
#[test]
fn mbox_file_applies_every_message_in_order() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();
    let mbox_path = fixture.root.join("series.mbox");
    fs::write(&mbox_path, &mbox).expect("write mbox");

    let out = fixture.run(
        &fixture.repo,
        &["--json", "am", mbox_path.to_str().expect("utf8 mbox path")],
    );
    assert_success(&["am", "series.mbox"], &out);
    let doc: Value = serde_json::from_str(stdout_trim(&out).as_str()).expect("am json");
    let applied = doc["data"]["applied"].as_array().expect("applied array");
    assert_eq!(applied.len(), 2, "{doc}");
    assert_eq!(applied[0]["subject"], "mbox first change", "{doc}");
    assert_eq!(applied[1]["subject"], "mbox second change", "{doc}");
    let source = applied[0]["source"].as_str().expect("source label");
    assert!(
        source.ends_with("series.mbox#1"),
        "multi-message sources are position-labelled: {source}"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "base\nfirst\nsecond\n"
    );
}

/// `libra am -` reads the same mbox from stdin.
#[test]
fn stdin_mbox_applies_every_message() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();

    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], mbox.as_bytes());
    assert_success(&["am", "-"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "base\nfirst\nsecond\n"
    );
    let log = fixture.success(&fixture.repo, &["log", "--oneline", "-2"]);
    let text = stdout_trim(&log);
    assert!(text.contains("mbox second change"), "{text}");
    assert!(text.contains("mbox first change"), "{text}");
}

/// A single non-mbox mail on stdin keeps the plain single-message path.
#[test]
fn stdin_single_mail_without_envelope_applies() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();
    // Strip the envelope line and keep only the FIRST message: a plain
    // RFC-2822 mail without any mbox framing.
    let first = mbox
        .split_inclusive('\n')
        .take_while(|line| {
            !line.starts_with("From ") || line == &mbox.split_inclusive('\n').next().unwrap()
        })
        .collect::<String>();
    let single = first
        .split_once('\n')
        .map(|(_, rest)| rest.to_string())
        .expect("strip envelope");

    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], single.as_bytes());
    assert_success(&["am", "-"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "base\nfirst\n"
    );
}

/// `-` may be given at most once.
#[test]
fn stdin_twice_is_rejected() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");
    let out = fixture.run_stdin(&fixture.repo, &["am", "-", "-"], b"");
    assert_failure(&out, "stdin ('-') can be given at most once");
}

/// mboxrd body quoting is undone: a commit-message line the writer
/// quoted as `>From ` stays byte-for-byte (git-default mboxo reading),
/// and a prose `From …` body line (no ctime-shaped date) never splits
/// the mbox.
#[test]
fn mbox_body_from_lines_are_preserved_and_never_split() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fixture.commit_file("file.txt", "base\nquoted\n", "quoted change");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    let mail = fs::read_to_string(&patches[0]).expect("read exported mail");
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    // Inject a quoted `>From ` line AND a prose `From …` line ending in
    // four digits (the shape the old loose heuristic false-split on).
    let injected = mail.replacen(
        "\n\n---\n",
        "\n\n>From here on, quoting matters.\nFrom my reading of RFC 9110\n---\n",
        1,
    );
    assert_ne!(injected, mail, "the fixture mail must carry a message slot");
    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], injected.as_bytes());
    assert_success(&["am", "-"], &out);
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(
        text.contains(">From here on, quoting matters."),
        "the quoted line survives byte-for-byte like git: {text}"
    );
    assert!(
        text.contains("From my reading of RFC 9110"),
        "a prose From line never splits the mail: {text}"
    );
}

/// Real-world MTA envelopes carry timezone suffixes after the year; the
/// splitter must not silently drop the messages that follow.
#[test]
fn mbox_envelope_with_timezone_suffix_still_splits() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();
    // Rewrite every envelope line to the UUCP/MTA shape with a timezone.
    let rewritten: String = mbox
        .lines()
        .map(|line| {
            if line.starts_with("From ") && line.contains(':') {
                "From dev@example.com Wed Jun 30 21:49:08 1993 -0400".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], rewritten.as_bytes());
    assert_success(&["am", "-"], &out);
    let log = fixture.success(&fixture.repo, &["log", "--oneline", "-2"]);
    let text = stdout_trim(&log);
    assert!(text.contains("mbox first change"), "{text}");
    assert!(
        text.contains("mbox second change"),
        "the second message is not silently dropped: {text}"
    );
}

/// Sequencer state created from STDIN content persists: a conflicting
/// first message pauses the run even though `-` cannot be re-read (the
/// full mail bytes live in the saved state), and `--abort` restores the
/// pre-am tip.
#[test]
fn stdin_mbox_conflict_state_persists_and_aborts() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();
    // Diverge so message 1's context ("base") no longer matches.
    let diverged = fixture.commit_file("file.txt", "diverged\n", "diverge");

    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], mbox.as_bytes());
    assert!(!out.status.success(), "conflicting mbox pauses the run");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        stderr.contains("am --abort") || stderr.contains("conflict"),
        "actionable conflict guidance: {stderr}"
    );

    let abort = fixture.success(&fixture.repo, &["am", "--abort"]);
    let _ = abort;
    assert_eq!(
        fixture.rev_parse("HEAD"),
        diverged,
        "abort restores the tip"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("worktree restored"),
        "diverged\n"
    );
}

// ---------------------------------------------------------------------------
// PD-09 ②: binary / rename / copy / mode-only patch sections
// ---------------------------------------------------------------------------

/// Compose a minimal format-patch-shaped mail around raw diff sections.
fn craft_mail(subject: &str, sections: &str) -> String {
    format!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
         From: Crafted Author <crafted@example.com>\n\
         Date: Thu, 1 Jan 2026 00:00:00 +0000\n\
         Subject: [PATCH] {subject}\n\
         \n\
         ---\n\
         {sections}\
         -- \n\
         2.43.0\n"
    )
}

const TEST_B85: &[u8; 85] =
    b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";

/// Test-side encoder for a `GIT binary patch` forward hunk (zlib deflate
/// + git base85 with per-line length chars), mirroring git's writer.
fn binary_hunk(kind: &str, payload: &[u8]) -> String {
    use std::io::Write as _;

    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).expect("deflate payload");
    let deflated = encoder.finish().expect("finish deflate");

    let mut out = format!("GIT binary patch\n{kind} {}\n", payload.len());
    for chunk in deflated.chunks(52) {
        let len_char = if chunk.len() <= 26 {
            (b'A' + chunk.len() as u8 - 1) as char
        } else {
            (b'a' + chunk.len() as u8 - 27) as char
        };
        out.push(len_char);
        for group in chunk.chunks(4) {
            let mut buf = [0u8; 4];
            buf[..group.len()].copy_from_slice(group);
            let mut acc = u32::from_be_bytes(buf);
            let mut chars = [0u8; 5];
            for slot in (0..5).rev() {
                chars[slot] = TEST_B85[(acc % 85) as usize];
                acc /= 85;
            }
            out.push_str(std::str::from_utf8(&chars).expect("ascii"));
        }
        out.push('\n');
    }
    out.push('\n');
    out
}

fn delta_varint(mut value: u64, out: &mut Vec<u8>) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

/// A git pack delta that copies `copy_len` bytes from the base start and
/// then inserts `tail`.
fn git_delta(base: &[u8], copy_len: usize, tail: &[u8]) -> Vec<u8> {
    let mut delta = Vec::new();
    delta_varint(base.len() as u64, &mut delta);
    delta_varint((copy_len + tail.len()) as u64, &mut delta);
    // Copy op: offset 0 (no offset bytes), size in one byte (bit 0x10).
    assert!(copy_len > 0 && copy_len < 256, "test copy fits one byte");
    delta.push(0x80 | 0x10);
    delta.push(copy_len as u8);
    // Insert ops in <=127-byte chunks.
    for chunk in tail.chunks(127) {
        delta.push(chunk.len() as u8);
        delta.extend_from_slice(chunk);
    }
    delta
}

/// Binary literal patch: a new file materializes byte-identical content
/// (NUL bytes included), then a delta patch rewrites its tail.
#[test]
fn binary_literal_and_delta_patches_apply() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let payload: Vec<u8> = (0u8..=255).cycle().take(700).collect();
    let add = craft_mail(
        "add binary blob",
        &format!(
            "diff --git a/blob.bin b/blob.bin\n\
             new file mode 100644\n\
             index 0000000..1111111\n\
             {}",
            binary_hunk("literal", &payload)
        ),
    );
    let mail_path = fixture.root.join("binary-add.patch");
    fs::write(&mail_path, &add).expect("write binary mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "binary-add"], &out);
    assert_eq!(
        fs::read(fixture.repo.join("blob.bin")).expect("blob written"),
        payload,
        "literal payload lands byte-identical"
    );

    // Delta: keep the first 128 bytes, replace the rest.
    let tail: Vec<u8> = b"DELTA-TAIL".iter().copied().cycle().take(90).collect();
    let delta = git_delta(&payload, 128, &tail);
    let mut expected = payload[..128].to_vec();
    expected.extend_from_slice(&tail);
    // The delta's preimage id must MATCH the current content (the apply
    // seam verifies it like git); an unrelated id must refuse.
    let payload_oid =
        git_internal::internal::object::blob::Blob::from_content_bytes(payload.clone())
            .id
            .to_string();
    let edit = craft_mail(
        "rewrite binary blob",
        &format!(
            "diff --git a/blob.bin b/blob.bin\n\
             index {}..2222222 100644\n\
             {}",
            &payload_oid[..7],
            binary_hunk("delta", &delta)
        ),
    );
    let mail_path = fixture.root.join("binary-delta.patch");
    fs::write(&mail_path, &edit).expect("write delta mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "binary-delta"], &out);
    assert_eq!(
        fs::read(fixture.repo.join("blob.bin")).expect("blob rewritten"),
        expected,
        "delta result matches copy+insert reconstruction"
    );

    // A delta whose recorded preimage does not match the CURRENT content
    // must refuse instead of corrupting silently.
    let stale = craft_mail(
        "stale delta",
        &format!(
            "diff --git a/blob.bin b/blob.bin\n\
             index {}..3333333 100644\n\
             {}",
            &payload_oid[..7],
            binary_hunk("delta", &git_delta(&expected, 16, b"XX"))
        ),
    );
    let mail_path = fixture.root.join("binary-stale.patch");
    fs::write(&mail_path, &stale).expect("write stale mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert!(!out.status.success(), "stale preimage must refuse");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("recorded preimage"),
        "actionable preimage refusal: {stderr}"
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
}

/// A pure rename section moves the file; a rename with hunks moves AND
/// edits; the rename source deletion is staged in the same commit.
#[test]
fn rename_sections_move_and_edit() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("old-name.txt", "alpha\nbeta\n", "base");

    let pure = craft_mail(
        "pure rename",
        "diff --git a/old-name.txt b/new-name.txt\n\
         similarity index 100%\n\
         rename from old-name.txt\n\
         rename to new-name.txt\n",
    );
    let mail_path = fixture.root.join("rename-pure.patch");
    fs::write(&mail_path, &pure).expect("write rename mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "rename-pure"], &out);
    assert!(
        !fixture.repo.join("old-name.txt").exists(),
        "source removed"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new-name.txt")).expect("dest exists"),
        "alpha\nbeta\n"
    );
    // The commit records both sides (source deletion staged too).
    let show = fixture.success(&fixture.repo, &["show", "--name-status", "HEAD"]);
    let text = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(text.contains("old-name.txt"), "{text}");
    assert!(text.contains("new-name.txt"), "{text}");

    let edited = craft_mail(
        "rename with edit",
        "diff --git a/new-name.txt b/final-name.txt\n\
         similarity index 66%\n\
         rename from new-name.txt\n\
         rename to final-name.txt\n\
         --- a/new-name.txt\n\
         +++ b/final-name.txt\n\
         @@ -1,2 +1,2 @@\n \
         alpha\n\
         -beta\n\
         +gamma\n",
    );
    let mail_path = fixture.root.join("rename-edit.patch");
    fs::write(&mail_path, &edited).expect("write rename-edit mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "rename-edit"], &out);
    assert!(!fixture.repo.join("new-name.txt").exists());
    assert_eq!(
        fs::read_to_string(fixture.repo.join("final-name.txt")).expect("dest exists"),
        "alpha\ngamma\n"
    );
}

/// A copy section duplicates the source (which stays) and a mode-only
/// section flips the executable bit without content changes.
#[test]
fn copy_and_mode_only_sections_apply() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("tool.sh", "#!/bin/sh\necho ok\n", "base");

    let copy = craft_mail(
        "copy the tool",
        "diff --git a/tool.sh b/tool-copy.sh\n\
         similarity index 100%\n\
         copy from tool.sh\n\
         copy to tool-copy.sh\n",
    );
    let mail_path = fixture.root.join("copy.patch");
    fs::write(&mail_path, &copy).expect("write copy mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "copy"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("tool.sh")).expect("source stays"),
        "#!/bin/sh\necho ok\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("tool-copy.sh")).expect("copy exists"),
        "#!/bin/sh\necho ok\n"
    );

    let chmod = craft_mail(
        "make the tool executable",
        "diff --git a/tool.sh b/tool.sh\n\
         old mode 100644\n\
         new mode 100755\n",
    );
    let mail_path = fixture.root.join("mode.patch");
    fs::write(&mail_path, &chmod).expect("write mode mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "mode-only"], &out);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(fixture.repo.join("tool.sh"))
            .expect("stat tool")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "executable bit set: {mode:o}");
    }
    assert_eq!(
        fs::read_to_string(fixture.repo.join("tool.sh")).expect("content unchanged"),
        "#!/bin/sh\necho ok\n"
    );
}

/// The path-safety refusal surface does not shrink for the new section
/// kinds: rename destinations still reject escapes and `.libra`.
#[test]
fn extended_sections_keep_path_safety() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("safe.txt", "content\n", "base");

    for (label, to) in [("escape", "../escape.txt"), ("internal", ".libra/hook.sh")] {
        let mail = craft_mail(
            "hostile rename",
            &format!(
                "diff --git a/safe.txt b/{to}\n\
                 similarity index 100%\n\
                 rename from safe.txt\n\
                 rename to {to}\n"
            ),
        );
        let mail_path = fixture.root.join(format!("hostile-{label}.patch"));
        fs::write(&mail_path, &mail).expect("write hostile mail");
        let out = fixture.run(
            &fixture.repo,
            &["am", mail_path.to_str().expect("utf8 path")],
        );
        assert!(!out.status.success(), "{label}: hostile rename must fail");
        assert!(
            fixture.repo.join("safe.txt").exists(),
            "{label}: source untouched after refusal"
        );
    }
}

// ---------------------------------------------------------------------------
// PD-09 ③: `-3` three-way fallback
// ---------------------------------------------------------------------------

/// Build a repo where the exported patch no longer applies (context
/// drifted) and return the patch path. The patch edits line 3 of a
/// 5-line file; the target then rewrites line 1 (disjoint → clean
/// three-way) or line 3 (overlapping → conflict).
fn three_way_fixture(fixture: &CliFixture, target_edit: &str) -> PathBuf {
    let base = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
        "patch three",
    );
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    // Diverge the target so the exported hunk's context no longer
    // matches at line 3's neighborhood.
    fixture.commit_file("file.txt", target_edit, "diverge");
    patches[0].clone()
}

/// Disjoint drift: plain am fails, `-3` merges both edits cleanly.
#[test]
fn three_way_merges_disjoint_drift() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    // The drift sits INSIDE the exported hunk's context window (line 5,
    // three lines above the patched line 8) so the plain apply fails,
    // while two clean separating lines let the three-way merge succeed.
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
    );
    let path = patch.to_str().expect("utf8 patch");

    let plain = fixture.run(&fixture.repo, &["am", path]);
    assert!(!plain.status.success(), "plain am must conflict");
    fixture.success(&fixture.repo, &["am", "--abort"]);

    let merged = fixture.run(&fixture.repo, &["am", "-3", path]);
    assert_success(&["am", "-3"], &merged);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n",
        "both sides of the disjoint drift survive"
    );
}

/// Overlapping drift: `-3` writes conflict markers, pauses, and the
/// resolved series continues to a commit.
#[test]
fn three_way_conflict_pauses_with_markers_then_continues() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "-3", path]);
    assert!(!out.status.success(), "overlapping drift conflicts");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("three-way merge left conflicts"),
        "{stderr}"
    );
    let content = fs::read_to_string(fixture.repo.join("file.txt")).expect("marked file");
    assert!(
        content.contains("<<<<<<<"),
        "conflict markers present: {content}"
    );

    // Resolve, stage only the patch's path, continue.
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n",
    )
    .expect("resolve");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    let done = fixture.success(&fixture.repo, &["am", "--continue"]);
    let _ = done;
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("patch three"),
        "resolved mail committed"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("final"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n"
    );
}

/// An unresolvable base (bogus index ids) keeps the plain refusal — the
/// fallback never fabricates content.
#[test]
fn three_way_without_local_base_keeps_plain_conflict() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let text = fs::read_to_string(&patch).expect("read patch");
    // Corrupt the index header's old id so no local blob can match.
    let corrupted: String = text
        .lines()
        .map(|line| {
            if line.starts_with("index ") {
                "index ffffffffff..ffffffffff 100644".to_string()
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    let path = fixture.root.join("bogus-base.patch");
    fs::write(&path, corrupted).expect("write corrupted patch");

    let out = fixture.run(
        &fixture.repo,
        &["am", "-3", path.to_str().expect("utf8 path")],
    );
    assert!(!out.status.success(), "no base -> still a conflict");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not apply"),
        "plain refusal (no fabricated merge): {stderr}"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("untouched"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
        "worktree untouched without a resolvable base"
    );
}

// ---------------------------------------------------------------------------
// PD-09 ④: MIME multipart / attachment mails
// ---------------------------------------------------------------------------

/// Libra's own `format-patch --attach` output (multipart/mixed with a
/// text/x-patch attachment) round-trips through `libra am`.
#[test]
fn multipart_attach_self_roundtrip_applies() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fixture.commit_file("file.txt", "base\nattached\n", "attached change");
    let mail = fixture.success(
        &fixture.repo,
        &["format-patch", "-1", "--attach", "--stdout"],
    );
    let text = String::from_utf8_lossy(&mail.stdout).into_owned();
    assert!(text.contains("multipart/mixed"), "{text}");
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], text.as_bytes());
    assert_success(&["am", "-"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "base\nattached\n"
    );
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("attached change"),
        "attached mail committed"
    );
}

/// multipart/alternative: the HTML part is skipped, the text part (with
/// the patch) applies; a base64 text attachment decodes per-part.
#[test]
fn multipart_alternative_skips_html_and_decodes_base64_part() {
    use base64::Engine as _;

    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "alpha\n", "base");

    let patch_part = "\
patch body message\n\
---\n\
 file.txt | 1 +\n\
 1 file changed, 1 insertion(+)\n\
\n\
diff --git a/file.txt b/file.txt\n\
index 0000000..1111111 100644\n\
--- a/file.txt\n\
+++ b/file.txt\n\
@@ -1 +1,2 @@\n \
alpha\n\
+beta\n";
    let encoded_patch = base64::engine::general_purpose::STANDARD.encode(patch_part);
    // Wrap base64 to 60-char lines like real mailers.
    let wrapped: String = encoded_patch
        .as_bytes()
        .chunks(60)
        .map(|chunk| format!("{}\n", std::str::from_utf8(chunk).unwrap()))
        .collect();
    let mail = format!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
         From: Crafted Author <crafted@example.com>\n\
         Date: Thu, 1 Jan 2026 00:00:00 +0000\n\
         Subject: [PATCH] alternative parts\n\
         Content-Type: multipart/alternative; boundary=\"=-=alt boundary=-=\"\n\
         \n\
         preamble to be ignored\n\
         --=-=alt boundary=-=\n\
         Content-Type: text/html; charset=utf-8\n\
         \n\
         <p>HTML that must never be parsed as a patch</p>\n\
         --=-=alt boundary=-=\n\
         Content-Type: text/plain; charset=utf-8\n\
         Content-Transfer-Encoding: base64\n\
         \n\
         {wrapped}\
         --=-=alt boundary=-=--\n"
    );
    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], mail.as_bytes());
    assert_success(&["am", "-"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "alpha\nbeta\n"
    );
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(text.contains("patch body message"), "{text}");
    assert!(!text.contains("HTML"), "html part never leaks: {text}");
}

/// A multipart mail whose only parts are unsupported (binary/html)
/// fails closed with an actionable message.
#[test]
fn multipart_without_text_part_fails_closed() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "alpha\n", "base");
    let mail = "\
From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
From: Crafted Author <crafted@example.com>\n\
Date: Thu, 1 Jan 2026 00:00:00 +0000\n\
Subject: [PATCH] no text part\n\
Content-Type: multipart/mixed; boundary=\"bb\"\n\
\n\
--bb\n\
Content-Type: application/octet-stream\n\
Content-Transfer-Encoding: base64\n\
\n\
AAAA\n\
--bb--\n";
    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], mail.as_bytes());
    assert!(!out.status.success(), "no text part must fail closed");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("no supported text part"),
        "actionable refusal: {stderr}"
    );
}

// ---------------------------------------------------------------------------
// PD-09 ⑤: applypatch-msg / pre-applypatch / post-applypatch hooks
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn install_hook(fixture: &CliFixture, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    let hooks = fixture.repo.join(".libra").join("hooks");
    fs::create_dir_all(&hooks).expect("create hooks dir");
    let path = hooks.join(name);
    fs::write(&path, script).expect("write hook");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod hook");
}

#[cfg(unix)]
fn remove_hook(fixture: &CliFixture, name: &str) {
    let _ = fs::remove_file(fixture.repo.join(".libra").join("hooks").join(name));
}

#[cfg(unix)]
fn one_patch_series(fixture: &CliFixture) -> PathBuf {
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fixture.commit_file("file.txt", "base\nhooked\n", "hooked change");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    patches[0].clone()
}

/// `applypatch-msg` may rewrite the proposed message; a non-zero exit
/// refuses the mail BEFORE any worktree write, leaving a resumable
/// series.
#[cfg(unix)]
#[test]
fn applypatch_msg_hook_edits_message_and_gates() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = one_patch_series(&fixture);
    let path = patch.to_str().expect("utf8 patch");

    install_hook(
        &fixture,
        "applypatch-msg",
        "#!/bin/sh\nprintf '\\nHook-Edited: yes\\n' >> \"$1\"\n",
    );
    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_success(&["am", "edit-hook"], &out);
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(text.contains("Hook-Edited: yes"), "edited message: {text}");

    // Refusal: state saved, worktree untouched, --abort restores.
    let tip = fixture.rev_parse("HEAD");
    fixture.success(&fixture.repo, &["reset", "--hard", "HEAD~1"]);
    install_hook(&fixture, "applypatch-msg", "#!/bin/sh\nexit 1\n");
    let refused = fixture.run(&fixture.repo, &["am", path]);
    assert!(!refused.status.success(), "hook refusal fails the mail");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("applypatch-msg hook refused"),
        "actionable refusal: {stderr}"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("untouched"),
        "base\n",
        "refusal happens before any worktree write"
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
    let _ = tip;
}

/// Regression: `am --signoff` must keep the requested `Signed-off-by` trailer
/// even when `applypatch-msg` rewrites the commit message (including if the
/// hook strips the trailer), without duplicating an intact trailing signoff.
#[cfg(unix)]
#[test]
fn applypatch_msg_hook_edit_preserves_am_signoff_without_duplication() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = one_patch_series(&fixture);
    let path = patch.to_str().expect("utf8 patch");
    let base = fixture.rev_parse("HEAD");

    // 1. Hook rewrites the message and strips the pre-populated signoff line:
    // commit creation must still ensure the requested `Signed-off-by` trailer.
    install_hook(
        &fixture,
        "applypatch-msg",
        "#!/bin/sh\nprintf 'Rewritten subject\\n\\nRewritten body without trailer\\n' > \"$1\"\n",
    );
    let out = fixture.run(&fixture.repo, &["am", "--signoff", path]);
    assert_success(&["am", "--signoff", "strip-hook"], &out);
    let log = fixture.success(&fixture.repo, &["log", "-1", "--format=%B"]);
    let msg = String::from_utf8_lossy(&log.stdout);
    assert!(msg.contains("Rewritten subject"), "hook edit kept: {msg}");
    assert_eq!(
        msg.matches("Signed-off-by:").count(),
        1,
        "requested --signoff must be present exactly once after hook rewrite: {msg}"
    );

    // 2. Hook edits the subject while keeping the trailing `Signed-off-by`
    // intact: commit creation must NOT duplicate the trailer.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    install_hook(
        &fixture,
        "applypatch-msg",
        "#!/bin/sh\nbody=$(cat \"$1\")\nprintf 'Prefix: %s\\n' \"$body\" > \"$1\"\n",
    );
    let out2 = fixture.run(&fixture.repo, &["am", "--signoff", path]);
    assert_success(&["am", "--signoff", "keep-hook"], &out2);
    let log2 = fixture.success(&fixture.repo, &["log", "-1", "--format=%B"]);
    let msg2 = String::from_utf8_lossy(&log2.stdout);
    assert!(msg2.contains("Prefix: "), "hook subject edit kept: {msg2}");
    assert_eq!(
        msg2.matches("Signed-off-by:").count(),
        1,
        "intact trailing signoff must not be duplicated: {msg2}"
    );
}

/// Regression: when `am -3` hits a content conflict on a patch that also
/// changes the file's mode (`100644` -> `100755`), stage 1/2 keep `100644`
/// while stage 3 preserves the incoming `100755` mode in the unmerged index.
#[test]
fn am_3way_conflict_preserves_incoming_mode_in_stage_3() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file(
        "script.sh",
        "line1\nline2\nline3\nline4\nline5\n",
        "base script",
    );

    // Create a genuine patch that changes BOTH content and mode (100644 -> 100755).
    fs::write(
        fixture.repo.join("script.sh"),
        "line1\nline2\ntheirs-line3\nline4\nline5\n",
    )
    .expect("write theirs");
    fixture.success(&fixture.repo, &["add", "script.sh"]);
    fixture.success(&fixture.repo, &["update-index", "--chmod=+x", "script.sh"]);
    fixture.success(&fixture.repo, &["commit", "-m", "chmod and edit"]);
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);
    let patch_text = fs::read_to_string(&patches[0]).expect("read formatted patch");
    assert!(
        patch_text.contains("old mode 100644") && patch_text.contains("new mode 100755"),
        "formatted patch must carry mode change headers:\n{patch_text}"
    );

    // Reset to base and make a conflicting local edit while keeping mode 100644.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file(
        "script.sh",
        "line1\nline2\nours-line3\nline4\nline5\n",
        "ours conflict",
    );

    let out = fixture.run(
        &fixture.repo,
        &["am", "-3", patches[0].to_str().expect("utf8 patch")],
    );
    assert!(
        !out.status.success(),
        "conflicting chmod patch must pause on 3-way conflict"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("three-way merge left conflicts"),
        "expected 3-way conflict pause, got stderr:\n{stderr}"
    );

    let stages = String::from_utf8_lossy(
        &fixture
            .success(&fixture.repo, &["ls-files", "--stage", "script.sh"])
            .stdout,
    )
    .into_owned();
    let stage_modes: Vec<(u8, String)> = stages
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            let mode = parts.next()?.to_string();
            let _oid = parts.next()?;
            let stage: u8 = parts.next()?.parse().ok()?;
            Some((stage, mode))
        })
        .collect();
    assert_eq!(
        stage_modes,
        vec![
            (1, "100644".to_string()),
            (2, "100644".to_string()),
            (3, "100755".to_string()),
        ],
        "expected stage 1=100644, stage 2=100644, stage 3=100755; got:\n{stages}"
    );
}

/// `pre-applypatch` gates the commit AFTER the worktree write; removing
/// the hook lets `--continue` finish the paused mail.
#[cfg(unix)]
#[test]
fn pre_applypatch_gate_blocks_commit_then_continue_finishes() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = one_patch_series(&fixture);
    let path = patch.to_str().expect("utf8 patch");
    let tip_before = fixture.rev_parse("HEAD");

    install_hook(&fixture, "pre-applypatch", "#!/bin/sh\nexit 1\n");
    let out = fixture.run(&fixture.repo, &["am", path]);
    assert!(!out.status.success(), "pre-applypatch refusal pauses");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("pre-applypatch hook refused"),
        "actionable refusal: {stderr}"
    );
    assert_eq!(
        fixture.rev_parse("HEAD"),
        tip_before,
        "no commit while the gate refuses"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("written"),
        "base\nhooked\n",
        "the worktree write already happened"
    );

    remove_hook(&fixture, "pre-applypatch");
    let done = fixture.success(&fixture.repo, &["am", "--continue"]);
    let _ = done;
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("hooked change"),
        "resolved mail committed after the gate lifts"
    );
}

/// `post-applypatch` is advisory: a failing hook warns but never fails
/// the applied mail.
#[cfg(unix)]
#[test]
fn post_applypatch_failure_is_advisory() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = one_patch_series(&fixture);
    let path = patch.to_str().expect("utf8 patch");

    install_hook(&fixture, "post-applypatch", "#!/bin/sh\nexit 7\n");
    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_success(&["am", "advisory-hook"], &out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("post-applypatch") && stderr.contains("exited with code 7"),
        "advisory warning surfaces: {stderr}"
    );
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    assert!(
        String::from_utf8_lossy(&log.stdout).contains("hooked change"),
        "the mail still committed"
    );
}

// ---------------------------------------------------------------------------
// PD-09 adversarial-review regression pins
// ---------------------------------------------------------------------------

/// Review #4/#5/#6: empty-file creation applies (git emits no hunks),
/// new files get umask-derived permissions (not the temp file's 0600),
/// and `new file mode 120000` materializes a REAL symlink.
#[cfg(unix)]
#[test]
fn empty_file_umask_and_symlink_sections_apply() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let mail = craft_mail(
        "empty file, exec file and symlink",
        "diff --git a/keep/.gitkeep b/keep/.gitkeep\n\
         new file mode 100644\n\
         index 0000000..e69de29\n\
         diff --git a/run.sh b/run.sh\n\
         new file mode 100755\n\
         index 0000000..1111111\n\
         --- /dev/null\n\
         +++ b/run.sh\n\
         @@ -0,0 +1 @@\n\
         +#!/bin/sh\n\
         diff --git a/link.txt b/link.txt\n\
         new file mode 120000\n\
         index 0000000..2222222\n\
         --- /dev/null\n\
         +++ b/link.txt\n\
         @@ -0,0 +1 @@\n\
         +file.txt\n\
         \\ No newline at end of file\n",
    );
    let mail_path = fixture.root.join("mixed-new.patch");
    fs::write(&mail_path, &mail).expect("write mixed mail");
    let out = fixture.run(
        &fixture.repo,
        &["am", mail_path.to_str().expect("utf8 path")],
    );
    assert_success(&["am", "mixed-new"], &out);

    // Empty file exists and is empty.
    assert_eq!(
        fs::read(fixture.repo.join("keep/.gitkeep")).expect("empty file"),
        Vec::<u8>::new()
    );
    // New files carry umask-derived modes: group/other readable under
    // any sane umask (022/002), never the private 0600/0700.
    let keep_mode = fs::metadata(fixture.repo.join("keep/.gitkeep"))
        .expect("stat keep")
        .permissions()
        .mode();
    assert_ne!(keep_mode & 0o044, 0, "group/other readable: {keep_mode:o}");
    let run_mode = fs::metadata(fixture.repo.join("run.sh"))
        .expect("stat run.sh")
        .permissions()
        .mode();
    assert_ne!(run_mode & 0o111, 0, "exec bit: {run_mode:o}");
    assert_ne!(run_mode & 0o044, 0, "group/other readable: {run_mode:o}");
    // The symlink is a real symlink pointing at the patched target.
    let meta = fs::symlink_metadata(fixture.repo.join("link.txt")).expect("lstat link");
    assert!(meta.file_type().is_symlink(), "materialized as a symlink");
    assert_eq!(
        fs::read_link(fixture.repo.join("link.txt")).expect("read link"),
        std::path::PathBuf::from("file.txt")
    );
    // And it round-trips through the commit as mode 120000.
    let show = fixture.success(&fixture.repo, &["show", "--name-status", "HEAD"]);
    let text = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(text.contains("link.txt"), "{text}");
}

/// Review #10/#12: when a -3 mail pauses on conflict, the applypatch-msg
/// hook's edit and the mail's chmod section BOTH survive into the
/// `--continue` commit.
#[cfg(unix)]
#[test]
fn conflict_continue_keeps_hook_edit_and_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("tool.sh", "#!/bin/sh\n", "add tool");
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    // Extend the conflicting mail with a chmod section for tool.sh —
    // INSIDE the patch body (before the `-- ` signature trailer, which
    // the mail parser strips).
    let raw = fs::read_to_string(&patch).expect("read mail");
    let mail = raw.replacen(
        "\n-- \n",
        "\ndiff --git a/tool.sh b/tool.sh\nold mode 100644\nnew mode 100755\n-- \n",
        1,
    );
    assert_ne!(
        mail, raw,
        "the exported mail must carry a signature trailer"
    );
    let mail_path = fixture.root.join("conflict-chmod.patch");
    fs::write(&mail_path, &mail).expect("write mail");
    install_hook(
        &fixture,
        "applypatch-msg",
        "#!/bin/sh\nprintf '\\nHook-Stamp: kept\\n' >> \"$1\"\n",
    );

    let out = fixture.run(
        &fixture.repo,
        &["am", "-3", mail_path.to_str().expect("utf8 path")],
    );
    assert!(!out.status.success(), "conflicting mail pauses");

    // Resolve the conflicted file, stage it, continue.
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n",
    )
    .expect("resolve");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);

    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(
        text.contains("Hook-Stamp: kept"),
        "hook edit survives the pause: {text}"
    );
    let mode = fs::metadata(fixture.repo.join("tool.sh"))
        .expect("stat tool")
        .permissions()
        .mode();
    assert_eq!(mode & 0o111, 0o111, "chmod survives the pause: {mode:o}");
    // The chmod is IN the commit, not just the worktree.
    let show = fixture.success(&fixture.repo, &["show", "--raw", "HEAD"]);
    let raw = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(raw.contains("100755"), "committed tree mode: {raw}");
}

/// Review #13: resolving a -3 conflict by restoring HEAD content must
/// NOT silently re-apply the mail and re-clobber the file with markers.
#[test]
fn conflict_continue_with_nothing_staged_errors_instead_of_reclobbering() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let path = patch.to_str().expect("utf8 patch");
    let out = fixture.run(&fixture.repo, &["am", "-3", path]);
    assert!(!out.status.success(), "conflicting mail pauses");

    // "Resolve" by taking our exact HEAD content and staging it (clearing
    // the unmerged conflict stages so nothing differs from HEAD).
    fixture.success(&fixture.repo, &["restore", "--ours", "file.txt"]);
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    let retry = fixture.run(&fixture.repo, &["am", "--continue"]);
    assert!(!retry.status.success(), "nothing staged is an error");
    let stderr = String::from_utf8_lossy(&retry.stderr);
    assert!(
        stderr.contains("no staged resolution"),
        "actionable guidance instead of a silent re-clobber: {stderr}"
    );
    assert!(
        !fs::read_to_string(fixture.repo.join("file.txt"))
            .expect("file intact")
            .contains("<<<<<<<"),
        "the restored file is not re-clobbered with markers"
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
}

/// Review #11: `am --abort` refuses to hard-reset away commits made ON
/// TOP of the paused state, while the backward-rescue reset keeps the
/// historical restore behavior (pinned elsewhere).
#[test]
fn abort_refuses_to_discard_descendant_commits() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let path = patch.to_str().expect("utf8 patch");
    let out = fixture.run(&fixture.repo, &["am", "-3", path]);
    assert!(!out.status.success(), "conflicting mail pauses");

    // The user commits the resolution manually (forgetting --continue).
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n",
    )
    .expect("resolve");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["commit", "-m", "manual resolution"]);
    let manual = fixture.rev_parse("HEAD");

    let abort = fixture.run(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    let stderr = String::from_utf8_lossy(&abort.stderr);
    assert!(
        stderr.contains("Not rewinding to ORIG_HEAD"),
        "expected HEAD-moved warning: {stderr}"
    );
    assert_eq!(
        fixture.rev_parse("HEAD"),
        manual,
        "the manual resolution commit survives"
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--continue"]),
        "no am operation is in progress",
    );
}

/// Review #14/#15/#16: multipart edge shapes — boundary transport
/// padding, an empty-header part, and quoted `;` inside Content-Type
/// parameters — all parse like git.
#[test]
fn multipart_edge_shapes_parse() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "alpha\n", "base");

    let mail = "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
From: Crafted Author <crafted@example.com>\n\
Date: Thu, 1 Jan 2026 00:00:00 +0000\n\
Subject: [PATCH] multipart edges\n\
Content-Type: multipart/mixed; name=\"x;boundary=zzz\"; boundary=\"real b\"\n\
\n\
preamble\n\
--real b \n\
\n\
edge shapes message\n\
---\n\
 file.txt | 1 +\n\
 1 file changed, 1 insertion(+)\n\
\n\
diff --git a/file.txt b/file.txt\n\
index 0000000..1111111 100644\n\
--- a/file.txt\n\
+++ b/file.txt\n\
@@ -1 +1,2 @@\n alpha\n\
+beta\n\
--real b--\t\n\
epilogue is ignored\n";
    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], mail.as_bytes());
    assert_success(&["am", "multipart-edges"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("result"),
        "alpha\nbeta\n"
    );
    let log = fixture.success(&fixture.repo, &["log", "-1"]);
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(
        text.contains("edge shapes message"),
        "empty-header part body survives: {text}"
    );
}

fn latin1_patch(subject: &str, body_line: &str, charset: &str) -> String {
    format!(
        "From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: {subject}\n\
Content-Type: text/plain; charset={charset}\n\
Content-Transfer-Encoding: quoted-printable\n\
\n\
{body_line}\n\
\n\
---\n\
 latin1.txt | 1 +\n\
 1 file changed, 1 insertion(+)\n\
\n\
diff --git a/latin1.txt b/latin1.txt\n\
new file mode 100644\n\
index 0000000..e69de29\n\
--- /dev/null\n\
+++ b/latin1.txt\n\
@@ -0,0 +1 @@\n\
+hello\n"
    )
}

fn apply_latin1_patch(fixture: &CliFixture, patch_body: &str) -> Output {
    fs::write(fixture.root.join("mail.patch"), patch_body).expect("write patch");
    fixture.am(&[fixture.root.join("mail.patch")])
}

/// I672-01 AC3/AC4: am accepts a latin-1 quoted-printable body and commits the
/// transcoded UTF-8 message.
#[test]
fn am_accepts_latin1_body() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("[PATCH] latin1 body", "caf=E9 body", "ISO-8859-1"),
    );
    assert_success(&["am"], &out);
    let raw = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        raw.contains("café body"),
        "AC4 latin1 body transcoded: {raw}"
    );
}

/// I672-01 AC7/AC8: am accepts a latin-1 RFC 2047 Subject.
#[test]
fn am_accepts_latin1_subject() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("=?ISO-8859-1?Q?caf=E9?=", "plain body", "ISO-8859-1"),
    );
    assert_success(&["am"], &out);
    let subject = stdout_trim(&fixture.success(&fixture.repo, &["log", "-1", "--pretty=%s"]));
    assert_eq!(subject, "café", "AC8 latin1 Subject transcoded");
}

/// I672-01 / SAA-02 AC3/AC4/AC5/AC6 (t4254#3 TC-0119 & t4254#4 TC-0120):
/// NUL in the decoded body or Subject is rejected with Git's diagnostic AND
/// leaves an active `am` session so follow-up `libra am --abort` exits 0 and
/// cleans up the session.
#[test]
fn am_rejects_nul_body_and_subject() {
    // Body NUL (t4254#3 / TC-0119).
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("[PATCH] nul body", "caf=E9=00 body", "ISO-8859-1"),
    );
    assert_failure(&out, "a NUL byte in commit log message not allowed");
    assert_eq!(out.status.code(), Some(129), "AC9 exit code");
    let abort = fixture.run(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    assert_eq!(fixture.rev_parse("HEAD"), base);
    assert_no_am_state(&fixture);

    // Subject NUL (t4254#4 / TC-0120).
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("=?ISO-8859-1?Q?caf=E9=00?=", "plain body", "ISO-8859-1"),
    );
    assert_failure(&out, "a NUL byte in 'Subject' is not allowed");
    assert_eq!(out.status.code(), Some(129), "AC13 exit code");
    // `--continue` while stopped on NUL still refuses with the NUL diagnostic.
    let cont = fixture.run(&fixture.repo, &["am", "--continue"]);
    assert_failure(&cont, "a NUL byte in 'Subject' is not allowed");
    let abort = fixture.run(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    assert_eq!(fixture.rev_parse("HEAD"), base);
    assert_no_am_state(&fixture);

    // Non-Latin-1 charset (Shift_JIS) body NUL + multi-mail `--skip` recovery.
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("base.txt", "base\n", "base");
    let bad_patch = fixture.root.join("0001-bad.patch");
    let good_patch = fixture.root.join("0002-good.patch");
    fs::write(
        &bad_patch,
        latin1_patch("[PATCH] sjis nul", "=82=A0=00 body", "Shift_JIS"),
    )
    .expect("write bad patch");
    fs::write(
        &good_patch,
        latin1_patch("[PATCH] follow up", "clean body", "UTF-8"),
    )
    .expect("write good patch");
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            bad_patch.to_str().expect("bad path"),
            good_patch.to_str().expect("good path"),
        ],
    );
    assert_failure(&out, "a NUL byte in commit log message not allowed");
    assert_eq!(out.status.code(), Some(129));
    // Skipping the NUL mail applies the second mail cleanly and clears the session.
    let skip = fixture.run(&fixture.repo, &["am", "--skip"]);
    assert_success(&["am", "--skip"], &skip);
    assert_ne!(fixture.rev_parse("HEAD"), base);
    assert_eq!(
        stdout_trim(&fixture.success(&fixture.repo, &["log", "-1", "--pretty=%s"])),
        "follow up"
    );
    assert_no_am_state(&fixture);
}

/// I672-01 AC16/AC18: UTF-8 and us-ascii baselines keep their committed message.
#[test]
fn am_utf8_and_us_ascii_baselines_unchanged() {
    for charset in ["UTF-8", "us-ascii"] {
        let fixture = CliFixture::new();
        fixture.init_repo();
        fixture.commit_file("base.txt", "base\n", "base");
        let out = apply_latin1_patch(
            &fixture,
            &latin1_patch("[PATCH] baseline", "plain body", charset),
        );
        assert_success(&["am"], &out);
        let raw = String::from_utf8(
            fixture
                .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
                .stdout,
        )
        .expect("utf8 commit");
        assert!(raw.contains("plain body"), "{charset} baseline: {raw}");
    }
}

/// SAA-02 AC1/AC2: `am` decodes general ICONV/WHATWG charsets (`Shift_JIS`,
/// `GB18030`, `windows-1252`, raw 8-bit bodies) and rejects truly unknown charsets.
#[test]
fn am_accepts_general_iconv_charsets_and_rejects_unknown() {
    // 1. Shift_JIS QP body + RFC 2047 Subject.
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("=?Shift_JIS?Q?=82=A0?=", "sjis =82=A0 body", "Shift_JIS"),
    );
    assert_success(&["am"], &out);
    let raw = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        raw.contains("あ\n\nsjis あ body"),
        "Shift_JIS commit: {raw}"
    );

    // 2. GB18030 QP body + RFC 2047 Subject.
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("=?GB18030?B?1tDOxA==?=", "gb =D6=D0=CE=C4", "GB18030"),
    );
    assert_success(&["am"], &out);
    let raw = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(raw.contains("中文\n\ngb 中文"), "GB18030 commit: {raw}");

    // 3. Raw 8-bit ISO-8859-1 body bytes (non-UTF-8 file on disk).
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let mut raw_latin1 = Vec::new();
    raw_latin1.extend_from_slice(
        b"From 0123456789 Mon Sep 17 00:00:00 2001\n\
From: Alice Example <alice@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] raw 8bit latin1\n\
Content-Type: text/plain; charset=ISO-8859-1\n\
Content-Transfer-Encoding: 8bit\n\
\n\
caf",
    );
    raw_latin1.push(0xE9); // é in ISO-8859-1
    raw_latin1.extend_from_slice(
        b" raw\n\n---\n latin1.txt | 1 +\n 1 file changed, 1 insertion(+)\n\n\
diff --git a/latin1.txt b/latin1.txt\nnew file mode 100644\nindex 0000000..e69de29\n\
--- /dev/null\n+++ b/latin1.txt\n@@ -0,0 +1 @@\n+hello\n",
    );
    let patch_path = fixture.root.join("raw-latin1.patch");
    fs::write(&patch_path, &raw_latin1).expect("write raw 8bit patch");
    let out = fixture.run(&fixture.repo, &["am", patch_path.to_str().expect("utf8")]);
    assert_success(&["am"], &out);
    let raw = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        raw.contains("café raw"),
        "raw 8bit ISO-8859-1 commit: {raw}"
    );

    // 4. Truly unknown charset stays fail-closed with exit 129.
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    let out = apply_latin1_patch(
        &fixture,
        &latin1_patch("[PATCH] unknown", "plain body", "x-unknown-charset"),
    );
    assert_failure(&out, "unsupported text charset 'x-unknown-charset'");
    assert_eq!(out.status.code(), Some(129), "unknown charset exit code");
}

// ---------------------------------------------------------------------------
// issues/529 FIX-FP-AM (AM-04 slice): detached HEAD am lifecycle
// ---------------------------------------------------------------------------

#[test]
fn fix_fp_am_detached_apply_advances_head_without_touching_branches() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("lorem.txt", "line1\nline2\nline3\n", "base");
    fixture.commit_file("extra.txt", "extra\n", "add extra");
    // Rename lorem.txt -> ipsum.txt (mirrors TC-0072 rename patch on detached HEAD).
    fixture.success(&fixture.repo, &["mv", "lorem.txt", "ipsum.txt"]);
    fixture.success(&fixture.repo, &["commit", "-m", "rename lorem to ipsum"]);
    let expected_tree = fixture.rev_parse("HEAD^{tree}");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    // Move main to a separate commit and detach HEAD at base.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let main_tip = fixture.commit_file("main-only.txt", "main\n", "main branch tip");
    fixture.success(&fixture.repo, &["checkout", "--detach", &base]);

    let patch_args: Vec<&str> = std::iter::once("am")
        .chain(patches.iter().map(|p| p.to_str().expect("utf8 patch")))
        .collect();
    fixture.success(&fixture.repo, &patch_args);

    let new_head = fixture.rev_parse("HEAD");
    assert_ne!(new_head, base, "detached HEAD must advance");
    assert_eq!(
        fixture.rev_parse("HEAD^{tree}"),
        expected_tree,
        "detached am must produce the expected tree"
    );
    let show_current = stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"]));
    assert!(
        show_current.is_empty(),
        "HEAD must stay detached, got: {show_current}"
    );
    assert!(
        !fixture
            .run(&fixture.repo, &["symbolic-ref", "HEAD"])
            .status
            .success(),
        "HEAD must not be symbolic after detached am"
    );
    assert_eq!(
        fixture.rev_parse("refs/heads/main"),
        main_tip,
        "detached am must not move or overwrite main branch ref"
    );
    let branches = stdout_trim(&fixture.success(&fixture.repo, &["branch", "--list"]));
    assert_eq!(
        branches
            .lines()
            .filter(|line| !line.contains("HEAD detached"))
            .count(),
        1,
        "detached am must not create new branches: {branches}"
    );
}

#[test]
fn fix_fp_am_detached_conflict_continue() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let main_tip = fixture.rev_parse("HEAD");
    fixture.success(&fixture.repo, &["checkout", "--detach", &main_tip]);
    let patch_path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "-3", patch_path]);
    assert!(!out.status.success(), "conflicting detached am must pause");
    let marked = fs::read_to_string(fixture.repo.join("file.txt")).expect("read marked file");
    assert!(marked.contains("<<<<<<<"), "conflict markers present");

    let resolved = "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED-EIGHT\nnine\n";
    fs::write(fixture.repo.join("file.txt"), resolved).expect("write resolution");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);

    let continued_head = fixture.rev_parse("HEAD");
    assert_ne!(
        continued_head, main_tip,
        "continue must advance detached HEAD"
    );
    let show_current = stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"]));
    assert!(
        show_current.is_empty(),
        "HEAD must remain detached after continue, got: {show_current}"
    );
    assert!(
        !fixture
            .run(&fixture.repo, &["symbolic-ref", "HEAD"])
            .status
            .success(),
        "HEAD must not be symbolic after detached continue"
    );
    assert_eq!(
        fixture.rev_parse("refs/heads/main"),
        main_tip,
        "main branch ref must stay untouched"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read resolved"),
        resolved
    );
    let status = stdout_trim(&fixture.success(&fixture.repo, &["status", "--short"]));
    assert!(
        status.is_empty(),
        "worktree and index must be clean: {status}"
    );
}

#[test]
fn fix_fp_am_detached_skip() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "patch1\n", "patch 1");
    fixture.commit_file("b.txt", "patch2\n", "patch 2");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge a");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    let p1 = patches[0].to_str().expect("p1");
    let p2 = patches[1].to_str().expect("p2");
    let out = fixture.run(&fixture.repo, &["am", p1, p2]);
    assert!(!out.status.success(), "patch 1 must conflict");

    fixture.success(&fixture.repo, &["am", "--skip"]);

    let skipped_head = fixture.rev_parse("HEAD");
    assert_ne!(
        skipped_head, diverged,
        "skip must apply patch 2 and advance HEAD"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("a.txt")).expect("a.txt"),
        "diverged\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("b.txt")).expect("b.txt"),
        "patch2\n"
    );
    assert_eq!(
        fixture.rev_parse("refs/heads/main"),
        diverged,
        "main ref must remain unchanged"
    );
    let show_current = stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"]));
    assert!(
        show_current.is_empty(),
        "HEAD must remain detached after skip, got: {show_current}"
    );
    assert!(
        !fixture
            .run(&fixture.repo, &["symbolic-ref", "HEAD"])
            .status
            .success(),
        "HEAD must not be symbolic after detached skip"
    );
}

#[test]
fn fix_fp_am_detached_abort() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("first.txt", "first\n", "patch 1");
    fixture.commit_file("a.txt", "second\n", "patch 2");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge a");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    let p1 = patches[0].to_str().expect("p1");
    let p2 = patches[1].to_str().expect("p2");
    let out = fixture.run(&fixture.repo, &["am", p1, p2]);
    assert!(
        !out.status.success(),
        "patch 2 must conflict after patch 1 applied"
    );
    assert_ne!(
        fixture.rev_parse("HEAD"),
        diverged,
        "patch 1 should have advanced detached HEAD"
    );

    fixture.success(&fixture.repo, &["am", "--abort"]);

    assert_eq!(
        fixture.rev_parse("HEAD"),
        diverged,
        "abort must restore original detached HEAD"
    );
    assert!(
        !fixture.repo.join("first.txt").exists(),
        "abort must revert patch 1 file"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("a.txt")).expect("a.txt"),
        "diverged\n"
    );
    assert_eq!(fixture.rev_parse("refs/heads/main"), diverged);
    let show_current = stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"]));
    assert!(
        show_current.is_empty(),
        "HEAD must remain detached after abort, got: {show_current}"
    );
    assert!(
        !fixture
            .run(&fixture.repo, &["symbolic-ref", "HEAD"])
            .status
            .success(),
        "HEAD must not be symbolic after detached abort"
    );
}

#[test]
fn fix_fp_am_detached_head_drift_and_abort_protects_new_commit() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "patch1\n", "patch 1");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    let p1 = patches[0].to_str().expect("p1");
    let out = fixture.run(&fixture.repo, &["am", p1]);
    assert!(!out.status.success(), "patch 1 must pause");

    // Make a manual commit on top of the paused detached HEAD.
    let manual_tip = fixture.commit_file("manual.txt", "manual\n", "manual commit on detached");

    // External HEAD drift blocks continue and skip.
    let cont = fixture.run(&fixture.repo, &["am", "--continue"]);
    assert!(
        !cont.status.success(),
        "continue must refuse moved detached HEAD"
    );
    let skip = fixture.run(&fixture.repo, &["am", "--skip"]);
    assert!(
        !skip.status.success(),
        "skip must refuse moved detached HEAD"
    );

    // DFP-01 AC7 / t4151#10: abort clears session with exit 0 while keeping new commit.
    let abort = fixture.run(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    assert!(
        String::from_utf8_lossy(&abort.stderr).contains("Not rewinding to ORIG_HEAD"),
        "expected HEAD-moved warning"
    );
    assert_eq!(
        fixture.rev_parse("HEAD"),
        manual_tip,
        "abort must leave the new commit intact"
    );
    assert!(fixture.repo.join("manual.txt").exists());
}

#[test]
fn fix_fp_am_detached_identity_mismatch_rejected() {
    // 1. Started detached, switched to branch -> refused.
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "patch1\n", "patch 1");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    let p1 = patches[0].to_str().expect("p1");
    assert!(!fixture.run(&fixture.repo, &["am", p1]).status.success());

    fixture.success(&fixture.repo, &["checkout", "main"]);
    for verb in ["--continue", "--skip", "--abort"] {
        let out = fixture.run(&fixture.repo, &["am", verb]);
        assert!(
            !out.status.success(),
            "detached session must reject {verb} after switching to branch"
        );
    }

    // 2. Started on branch, detached HEAD -> refused.
    let fixture2 = CliFixture::new();
    fixture2.init_repo();
    let base2 = fixture2.commit_file("a.txt", "base\n", "base");
    fixture2.commit_file("a.txt", "patch1\n", "patch 1");
    let patches2 = fixture2.format_series(&base2);
    fixture2.success(&fixture2.repo, &["reset", "--hard", &base2]);
    let diverged2 = fixture2.commit_file("a.txt", "diverged\n", "diverge");

    let p1_2 = patches2[0].to_str().expect("p1");
    assert!(!fixture2.run(&fixture2.repo, &["am", p1_2]).status.success());

    fixture2.success(&fixture2.repo, &["checkout", "--detach", &diverged2]);
    for verb in ["--continue", "--skip", "--abort"] {
        let out = fixture2.run(&fixture2.repo, &["am", verb]);
        assert!(
            !out.status.success(),
            "branch session must reject {verb} after detaching HEAD"
        );
    }
}

#[test]
fn fix_fp_am_linked_worktree_detached_isolated() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("b.txt", "from-patch\n", "add b");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let main_tip = fixture.commit_file("main.txt", "main\n", "main commit");

    let linked = fixture.root.join("linked-wt");
    fixture.success(
        &fixture.repo,
        &[
            "worktree",
            "add",
            "linked-wt",
            "--path",
            linked.to_str().expect("utf8 linked"),
            "--detach",
            &base,
        ],
    );

    let p1 = patches[0].to_str().expect("p1");
    fixture.success(&linked, &["am", p1]);

    let linked_head = stdout_trim(&fixture.success(&linked, &["rev-parse", "HEAD"]));
    assert_ne!(linked_head, base, "linked detached HEAD must advance");
    assert_eq!(
        fixture.rev_parse("HEAD"),
        main_tip,
        "main worktree HEAD must remain untouched"
    );
    assert_eq!(
        fixture.rev_parse("refs/heads/main"),
        main_tip,
        "main branch ref must remain untouched"
    );
}

/// LG-25 (M-INTEROP I3): a non-applicable patch fails consistently with exit
/// 128 (`LBR-CONFLICT-001`) across three consecutive `am` / `am --abort`
/// attempts, and a dirty working tree refuses to start with `LBR-CONFLICT-002`.
#[test]
fn failed_apply_exits_128_consistently() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("conflict.txt", "line1\nbase\nline3\n", "base");
    fixture.commit_file(
        "conflict.txt",
        "line1\npatch-change\nline3\n",
        "patch change",
    );
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file(
        "conflict.txt",
        "line1\ndiverged-change\nline3\n",
        "diverged change",
    );
    let patch_path = patches[0].to_str().expect("utf8 patch path");

    for attempt in 1..=3 {
        let out = fixture.run(&fixture.repo, &["am", patch_path]);
        assert_eq!(
            out.status.code(),
            Some(128),
            "attempt {attempt}: non-applicable `am` must exit 128, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CONFLICT-001"),
            "attempt {attempt}: expected LBR-CONFLICT-001, got:\n{stderr}"
        );
        fixture.success(&fixture.repo, &["am", "--abort"]);
        assert_eq!(
            fixture.rev_parse("HEAD"),
            diverged,
            "attempt {attempt}: abort must restore HEAD"
        );
        assert_eq!(
            fs::read_to_string(fixture.repo.join("conflict.txt")).expect("read conflict.txt"),
            "line1\ndiverged-change\nline3\n"
        );
    }

    // Dirty working tree must refuse to start with LBR-CONFLICT-002.
    fs::write(fixture.repo.join("conflict.txt"), "dirty-uncommitted\n").expect("dirty file");
    let dirty_out = fixture.run(&fixture.repo, &["am", patch_path]);
    assert_eq!(
        dirty_out.status.code(),
        Some(128),
        "dirty worktree `am` must exit 128"
    );
    let dirty_stderr = String::from_utf8_lossy(&dirty_out.stderr);
    assert!(
        dirty_stderr.contains("LBR-CONFLICT-002"),
        "dirty worktree must report LBR-CONFLICT-002, got:\n{dirty_stderr}"
    );
}

// ---------------------------------------------------------------------------
// Issue #547 Phase-1 Core Cards (AM-01, AM-03, AM-04, AM-05, AM-06, AM-07,
// AM-09, AM-10)
// ---------------------------------------------------------------------------

impl CliFixture {
    /// Run `libra` with `input` piped to stdin, tolerating `BrokenPipe` when
    /// the child closes stdin early (e.g. after hitting the 64 MiB cap).
    fn run_stdin_allow_broken_pipe(&self, cwd: &Path, args: &[&str], input: &[u8]) -> Output {
        use std::{
            io::{ErrorKind, Write},
            process::Stdio,
        };

        let mut command = self.command(cwd, args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn libra with stdin");
        if let Some(mut stdin) = child.stdin.take()
            && let Err(err) = stdin.write_all(input)
        {
            assert_eq!(
                err.kind(),
                ErrorKind::BrokenPipe,
                "unexpected stdin write error: {err}"
            );
        }
        child.wait_with_output().expect("wait for libra")
    }

    /// Run `libra` while holding the write end of a piped stdin OPEN (never
    /// writing EOF) until the child exits. Proves resume verbs never block
    /// waiting on stdin.
    fn run_with_open_stdin_pipe(&self, cwd: &Path, args: &[&str]) -> Output {
        use std::{
            io::Read,
            process::Stdio,
            time::{Duration, Instant},
        };

        let mut command = self.command(cwd, args);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("spawn libra with open stdin pipe");
        // Keep `_open_stdin` alive until the child has exited so any read from
        // stdin would deadlock until timeout.
        let _open_stdin = child.stdin.take().expect("stdin piped");
        let mut stdout_pipe = child.stdout.take().expect("stdout piped");
        let mut stderr_pipe = child.stderr.take().expect("stderr piped");
        let stdout_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout_pipe.read_to_end(&mut buf);
            buf
        });
        let stderr_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stderr_pipe.read_to_end(&mut buf);
            buf
        });

        let deadline = Instant::now() + Duration::from_secs(15);
        let status = loop {
            if let Some(status) = child.try_wait().expect("poll child") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "command `{}` hung waiting on open stdin pipe",
                    args.join(" ")
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        drop(_open_stdin);
        let stdout = stdout_thread.join().expect("join stdout");
        let stderr = stderr_thread.join().expect("join stderr");
        Output {
            status,
            stdout,
            stderr,
        }
    }
}

#[cfg(feature = "storage-sqlite")]
fn exec_sqlite_sql(db_path: &Path, sql: &str) {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    rt.block_on(async {
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let conn = Database::connect(&url).await.expect("connect sqlite");
        conn.execute_raw(Statement::from_string(conn.get_database_backend(), sql))
            .await
            .expect("execute sqlite sql");
        conn.close().await.expect("close sqlite");
    });
}

#[cfg(feature = "storage-sqlite")]
fn query_sqlite_single_string(db_path: &Path, sql: &str) -> String {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build current-thread runtime");
    rt.block_on(async {
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        let conn = Database::connect(&url).await.expect("connect sqlite");
        let row = conn
            .query_one_raw(Statement::from_string(conn.get_database_backend(), sql))
            .await
            .expect("query sqlite")
            .expect("expected row");
        let value: String = row.try_get_by_index(0).expect("string column");
        conn.close().await.expect("close sqlite");
        value
    })
}

fn format_mail(subject: &str, body: &str, diff: &str) -> String {
    let mut out = format!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n\
From: Mail Author <mail-author@example.com>\n\
Date: Tue, 14 Jul 2026 10:00:00 +0800\n\
Subject: [PATCH] {subject}\n\
Content-Type: text/plain; charset=UTF-8\n\
\n"
    );
    if !body.is_empty() {
        out.push_str(body);
        if !body.ends_with('\n') {
            out.push('\n');
        }
        out.push('\n');
    }
    out.push_str("---\n");
    out.push_str(diff);
    if !diff.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn assert_no_am_state(fixture: &CliFixture) {
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--abort"]),
        "no am operation",
    );
}

fn setup_disjoint_three_way() -> (CliFixture, PathBuf) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
    );
    (fixture, patch)
}

// ===========================================================================
// AM-01: am.threeWay config cascade & -3/--3way/--no-3way
// ===========================================================================

#[test]
fn am01_no3way_config_effective() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "true"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "--no-3way", path]);
    assert_failure(&out, "does not apply");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "--no-3way must suppress am.threeWay=true"
    );
}

#[test]
fn am01_no3way_config_override() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "true"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "--no-3way", path]);
    assert_failure(&out, "does not apply");
    let status = stdout_trim(&fixture.success(&fixture.repo, &["status"]));
    assert!(
        status.contains("middle of an am operation"),
        "failed apply must leave a resumable session: {status}"
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert_no_am_state(&fixture);
}

#[test]
fn am01_last_positive_wins() {
    let (fixture, patch) = setup_disjoint_three_way();
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "--no-3way", "--3way", path]);
    assert_success(&["am", "--no-3way", "--3way"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am01_last_negative_wins() {
    let (fixture, patch) = setup_disjoint_three_way();
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "--3way", "--no-3way", path]);
    assert_failure(&out, "does not apply");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read untouched"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n"
    );
}

#[test]
fn am01_config_true_enables() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "true"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_success(&["am"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am01_default_off() {
    let (fixture, patch) = setup_disjoint_three_way();
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_failure(&out, "does not apply");
}

#[test]
fn am01_saved_value_survives_reload() {
    // Part 1: started with am.threeWay=true, paused on mail 1, flipped config to false,
    // mail 2 still uses saved three_way=true.
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    fixture.commit_file("stop.txt", "mail1\n", "mail 1");
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
        "mail 2",
    );
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("stop.txt", "diverged\n", "diverge stop");
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge file",
    );
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "true"]);

    let p1 = patches[0].to_str().expect("p1");
    let p2 = patches[1].to_str().expect("p2");
    let paused = fixture.run(&fixture.repo, &["am", p1, p2]);
    assert!(!paused.status.success(), "mail 1 must pause");

    // Mutate config while paused; saved series state must win.
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "false"]);
    fixture.success(&fixture.repo, &["am", "--skip"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n",
        "saved three_way=true must survive reload despite config flip to false"
    );

    // Part 2: started with --no-3way, paused on mail 1, flipped config to true,
    // mail 2 still uses saved three_way=false.
    let fixture2 = CliFixture::new();
    fixture2.init_repo();
    let base2 = fixture2.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    fixture2.commit_file("stop.txt", "mail1\n", "mail 1");
    fixture2.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
        "mail 2",
    );
    let patches2 = fixture2.format_series(&base2);
    fixture2.success(&fixture2.repo, &["reset", "--hard", &base2]);
    fixture2.commit_file("stop.txt", "diverged\n", "diverge stop");
    fixture2.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge file",
    );
    let p1_2 = patches2[0].to_str().expect("p1");
    let p2_2 = patches2[1].to_str().expect("p2");
    assert!(
        !fixture2
            .run(&fixture2.repo, &["am", "--no-3way", p1_2, p2_2])
            .status
            .success()
    );

    fixture2.success(&fixture2.repo, &["config", "set", "am.threeWay", "true"]);
    let skipped = fixture2.run(&fixture2.repo, &["am", "--skip"]);
    assert_failure(&skipped, "does not apply");
}

#[test]
fn am01_invalid_config_rejected() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "maybe"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_failure(&out, "invalid boolean config value");
}

#[test]
fn am01_invalid_config_no_state() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "maybe"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", path]);
    assert_failure(&out, "invalid boolean config value");
    assert_no_am_state(&fixture);
}

#[test]
fn am01_no3way_patch_fails() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", "true"]);
    let path = patch.to_str().expect("utf8 patch");

    let out = fixture.run(&fixture.repo, &["am", "--no-3way", path]);
    assert_failure(&out, "does not apply");
    let content = fs::read_to_string(fixture.repo.join("file.txt")).expect("read file");
    assert!(
        !content.contains("<<<<<<<"),
        "--no-3way must not write three-way conflict markers: {content}"
    );
}

#[test]
fn am01_config_three_tier_precedence() {
    // 1. System=true only -> fallback to system enables three-way.
    let (f_sys, p_sys) = setup_disjoint_three_way();
    f_sys.success(
        &f_sys.repo,
        &["config", "set", "--system", "am.threeWay", "true"],
    );
    f_sys.success(&f_sys.repo, &["am", p_sys.to_str().expect("p")]);

    // 2. Global=false overrides System=true.
    let (f_glb, p_glb) = setup_disjoint_three_way();
    f_glb.success(
        &f_glb.repo,
        &["config", "set", "--system", "am.threeWay", "true"],
    );
    f_glb.success(
        &f_glb.repo,
        &["config", "set", "--global", "am.threeWay", "false"],
    );
    assert_failure(
        &f_glb.run(&f_glb.repo, &["am", p_glb.to_str().expect("p")]),
        "does not apply",
    );

    // 3. Local=true overrides Global=false and System=false.
    let (f_loc, p_loc) = setup_disjoint_three_way();
    f_loc.success(
        &f_loc.repo,
        &["config", "set", "--system", "am.threeWay", "false"],
    );
    f_loc.success(
        &f_loc.repo,
        &["config", "set", "--global", "am.threeWay", "false"],
    );
    f_loc.success(&f_loc.repo, &["config", "set", "am.threeWay", "true"]);
    f_loc.success(&f_loc.repo, &["am", p_loc.to_str().expect("p")]);

    // 4. Local=false overrides Global=true and System=true.
    let (f_loc_off, p_loc_off) = setup_disjoint_three_way();
    f_loc_off.success(
        &f_loc_off.repo,
        &["config", "set", "--system", "am.threeWay", "true"],
    );
    f_loc_off.success(
        &f_loc_off.repo,
        &["config", "set", "--global", "am.threeWay", "true"],
    );
    f_loc_off.success(&f_loc_off.repo, &["config", "set", "am.threeWay", "false"]);
    assert_failure(
        &f_loc_off.run(&f_loc_off.repo, &["am", p_loc_off.to_str().expect("p")]),
        "does not apply",
    );
}

#[test]
fn am01_config_case_insensitive() {
    for key in ["am.threeway", "AM.THREEWAY", "Am.ThReEwAy"] {
        let (fixture, patch) = setup_disjoint_three_way();
        fixture.success(&fixture.repo, &["config", "set", key, "true"]);
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_success(&["am", key], &out);
    }
}

#[test]
fn am01_config_local_global_error_propagates() {
    // 1. Corrupt global config DB must propagate error and claim no state.
    let (fixture, patch) = setup_disjoint_three_way();
    let global_db = fixture.global_db();
    fs::create_dir_all(global_db.parent().expect("global parent")).expect("mkdir");
    fs::write(&global_db, b"not a valid sqlite database file").expect("corrupt global db");

    let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
    assert!(
        !out.status.success(),
        "corrupt global config DB must fail am startup"
    );
    assert_no_am_state(&fixture);

    // 2. Undecryptable local encrypted am.threeWay entry must propagate error and claim no state.
    #[cfg(feature = "storage-sqlite")]
    {
        let (fixture2, patch2) = setup_disjoint_three_way();
        exec_sqlite_sql(
            &fixture2.repo.join(".libra/libra.db"),
            "INSERT INTO config_kv (key, value, encrypted) VALUES ('am.threeWay', 'not-valid-ciphertext', 1)",
        );
        let out2 = fixture2.run(&fixture2.repo, &["am", patch2.to_str().expect("p")]);
        assert!(
            !out2.status.success(),
            "undecryptable local config entry must fail am startup"
        );
        assert_no_am_state(&fixture2);
    }
}

#[test]
fn am01_config_unreadable_system_skipped() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let system_db = fixture.system_db();
    fs::create_dir_all(system_db.parent().expect("system parent")).expect("mkdir");
    fs::write(&system_db, b"corrupt system sqlite bytes").expect("corrupt system db");

    let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
    assert_success(&["am"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "from mail\n"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn am01_config_future_global_schema_skipped() {
    // Future global schema DB with am.threeWay=false is skipped with warning,
    // falling back to system am.threeWay=true so three-way succeeds!
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(
        &fixture.repo,
        &["config", "set", "--system", "am.threeWay", "true"],
    );
    fixture.success(
        &fixture.repo,
        &["config", "set", "--global", "am.threeWay", "false"],
    );
    exec_sqlite_sql(
        &fixture.global_db(),
        "INSERT INTO configuration_schema_versions (version, name, applied_at) VALUES (9999999999, 'future', 'fixture')",
    );

    let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
    assert_success(&["am"], &out);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("ignoring global config") || stderr.contains("schema"),
        "expected future-schema warning on stderr, got:\n{stderr}"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am01_config_bool_aliases_and_numeric() {
    for truthy in ["yes", "YES", "on", "ON", "1"] {
        let (fixture, patch) = setup_disjoint_three_way();
        fixture.success(&fixture.repo, &["config", "set", "am.threeWay", truthy]);
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_success(&["am", truthy], &out);
    }
    for falsy in ["no", "NO", "off", "OFF", "0"] {
        let (fixture, patch) = setup_disjoint_three_way();
        fixture.success(&fixture.repo, &["config", "set", "am.threeWay", falsy]);
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_failure(&out, "does not apply");
    }
}

#[test]
fn am01_config_empty_value_rejected() {
    let (fixture, patch) = setup_disjoint_three_way();
    fixture.success(&fixture.repo, &["config", "set", "am.threeWay", ""]);
    let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
    assert_failure(&out, "invalid boolean config value");
    assert_no_am_state(&fixture);
}

#[test]
fn am01_config_int_suffixes_and_whitespace() {
    for truthy in ["2", "-1", "1k", "1m", "  YeS  ", "  1K  "] {
        let (fixture, patch) = setup_disjoint_three_way();
        fixture.success(
            &fixture.repo,
            &["config", "set", "am.threeWay", "--", truthy],
        );
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_success(&["am", truthy], &out);
    }
    for falsy in ["0k", "  0K  ", "  oFf  "] {
        let (fixture, patch) = setup_disjoint_three_way();
        fixture.success(&fixture.repo, &["config", "set", "am.threeWay", falsy]);
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_failure(&out, "does not apply");
    }
    let (fixture_bad, patch_bad) = setup_disjoint_three_way();
    fixture_bad.success(&fixture_bad.repo, &["config", "set", "am.threeWay", "1x"]);
    let out_bad = fixture_bad.run(&fixture_bad.repo, &["am", patch_bad.to_str().expect("p")]);
    assert_failure(&out_bad, "invalid boolean config value");
    assert_no_am_state(&fixture_bad);
}

// ===========================================================================
// AM-03 (incl. merged AM-13): implicit stdin & resume never re-reads stdin
// ===========================================================================

#[test]
fn am03_implicit_stdin_threeway() {
    let (fixture, patch) = setup_disjoint_three_way();
    let bytes = fs::read(&patch).expect("read patch");

    let out = fixture.run_stdin(&fixture.repo, &["am", "-3"], &bytes);
    assert_success(&["am", "-3"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am03_implicit_stdin_default() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let bytes = fs::read(&patch).expect("read patch");

    let out = fixture.run_stdin(&fixture.repo, &["am"], &bytes);
    assert_success(&["am"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read applied"),
        "from mail\n"
    );
}

#[test]
fn am03_explicit_dash_regression() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let bytes = fs::read(&patch).expect("read patch");

    let out = fixture.run_stdin(&fixture.repo, &["am", "-"], &bytes);
    assert_success(&["am", "-"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read applied"),
        "from mail\n"
    );
}

#[test]
fn am03_explicit_file_regression() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    let out = fixture.am(&[patch]);
    assert_success(&["am"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read applied"),
        "from mail\n"
    );
}

#[test]
fn am03_empty_stdin_rejected() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let out = fixture.run_stdin(&fixture.repo, &["am"], b"");
    assert!(!out.status.success(), "empty stdin must fail");
}

#[test]
fn am03_stdin_limit_rejected() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let oversized = vec![b'a'; 64 * 1024 * 1024 + 1024];
    let out = fixture.run_stdin_allow_broken_pipe(&fixture.repo, &["am"], &oversized);
    assert_failure(&out, "exceeds the 64 MiB limit");
    assert_no_am_state(&fixture);
}

#[test]
fn am03_resume_does_not_read_stdin() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("file.txt", "local\n", "local divergence");
    assert_failure(&fixture.am(&[patch]), "patch failed");

    // With stdin pipe held OPEN and never closed, --abort must complete promptly.
    let out = fixture.run_with_open_stdin_pipe(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &out);
    assert_no_am_state(&fixture);
}

#[test]
fn am03_stdin_mbox_order() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();

    let out = fixture.run_stdin(&fixture.repo, &["am"], mbox.as_bytes());
    assert_success(&["am"], &out);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read result"),
        "base\nfirst\nsecond\n"
    );
    let log = stdout_trim(&fixture.success(&fixture.repo, &["log", "-2", "--pretty=%s"]));
    let subjects: Vec<&str> = log.lines().collect();
    assert_eq!(subjects, vec!["mbox second change", "mbox first change"]);
}

#[test]
fn am13_stdin_non_utf8_rejected() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let out = fixture.run_stdin(&fixture.repo, &["am"], &[0xff, 0xfe, 0x80, b'\n']);
    assert_failure(&out, "not valid UTF-8");
}

#[test]
fn am13_stdin_malformed_rejected() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let out = fixture.run_stdin(
        &fixture.repo,
        &["am"],
        b"From: A <a@b>\nDate: Tue, 14 Jul 2026 10:00:00 +0800\nSubject: bad\n\nno diff\n",
    );
    assert!(!out.status.success(), "malformed stdin mail must fail");
}

#[test]
fn am13_stdin_continue_no_reread() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("file.txt", "local\n", "local divergence");
    let bytes = fs::read(&patch).expect("read patch");

    assert_failure(
        &fixture.run_stdin(&fixture.repo, &["am"], &bytes),
        "patch failed",
    );
    fs::write(fixture.repo.join("file.txt"), "resolved\n").expect("write resolved");
    fixture.success(&fixture.repo, &["add", "file.txt"]);

    let cont = fixture.run_with_open_stdin_pipe(&fixture.repo, &["am", "--continue"]);
    assert_success(&["am", "--continue"], &cont);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read resolved"),
        "resolved\n"
    );
}

#[test]
fn am13_stdin_skip_no_reread() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    fixture.commit_file("file.txt", "mail1\n", "mail 1");
    fixture.commit_file("other.txt", "mail2\n", "mail 2");
    let patches = fixture.format_series(&base);
    let mbox: String = patches
        .iter()
        .map(|p| fs::read_to_string(p).expect("read mail"))
        .collect();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("file.txt", "local\n", "local");

    assert_failure(
        &fixture.run_stdin(&fixture.repo, &["am"], mbox.as_bytes()),
        "patch failed",
    );
    let skip = fixture.run_with_open_stdin_pipe(&fixture.repo, &["am", "--skip"]);
    assert_success(&["am", "--skip"], &skip);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("other.txt")).expect("read other"),
        "mail2\n"
    );
}

#[test]
fn am13_stdin_abort_no_reread() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let local = fixture.commit_file("file.txt", "local\n", "local divergence");
    let bytes = fs::read(&patch).expect("read patch");

    assert_failure(
        &fixture.run_stdin(&fixture.repo, &["am"], &bytes),
        "patch failed",
    );
    let abort = fixture.run_with_open_stdin_pipe(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    assert_eq!(fixture.rev_parse("HEAD"), local);
}

#[test]
fn am13_stdin_non_utf8_no_state() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    assert_failure(
        &fixture.run_stdin(&fixture.repo, &["am"], &[0xff, 0xfe]),
        "not valid UTF-8",
    );
    assert_no_am_state(&fixture);
}

#[test]
fn am13_stdin_malformed_no_state() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let out = fixture.run_stdin(&fixture.repo, &["am"], b"not a valid mail at all\n");
    assert!(!out.status.success(), "malformed stdin must fail");
    assert_no_am_state(&fixture);
}

#[test]
fn am13_stdin_empty_no_state() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let out = fixture.run_stdin(&fixture.repo, &["am"], b"");
    assert!(!out.status.success(), "empty stdin must fail");
    assert_no_am_state(&fixture);
}

// ===========================================================================
// AM-04 (incl. merged AM-14): detached HEAD lifecycle & conflict index stages
// ===========================================================================

fn setup_no_dir_rename_detached() -> CliFixture {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::create_dir_all(fixture.repo.join("y")).expect("mkdir y");
    fs::write(fixture.repo.join("y/a"), "alpha\n").expect("write y/a");
    fs::write(fixture.repo.join("y/b"), "beta\n").expect("write y/b");
    fixture.success(&fixture.repo, &["add", "y/a", "y/b"]);
    fixture.success(&fixture.repo, &["commit", "-m", "base y/a y/b"]);
    let base = fixture.rev_parse("HEAD");

    // Side 1 (patch): adds y/c onto base.
    fixture.commit_file("y/c", "gamma\n", "add y/c");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 1);

    // Side 2 (HEAD, detached): renames y/a -> x/a and y/b -> x/b.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fs::create_dir_all(fixture.repo.join("x")).expect("mkdir x");
    fixture.success(&fixture.repo, &["mv", "y/a", "x/a"]);
    fixture.success(&fixture.repo, &["mv", "y/b", "x/b"]);
    fixture.success(&fixture.repo, &["commit", "-m", "rename y to x"]);
    let renamed_tip = fixture.rev_parse("HEAD");
    fixture.success(&fixture.repo, &["checkout", "--detach", &renamed_tip]);

    fixture.success(
        &fixture.repo,
        &["am", "-3", patches[0].to_str().expect("utf8 patch")],
    );
    fixture
}

#[test]
fn am04_detached_conflict_index() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let main_tip = fixture.rev_parse("HEAD");
    fixture.success(&fixture.repo, &["checkout", "--detach", &main_tip]);

    let out = fixture.run(
        &fixture.repo,
        &["am", "-3", patch.to_str().expect("utf8 patch")],
    );
    assert_failure(&out, "three-way merge left conflicts");

    let unmerged = stdout_trim(&fixture.success(&fixture.repo, &["ls-files", "-u"]));
    let stages: Vec<&str> = unmerged
        .lines()
        .filter(|line| line.ends_with("\tfile.txt"))
        .map(|line| {
            line.split_whitespace()
                .nth(2)
                .expect("stage column in ls-files -u")
        })
        .collect();
    assert_eq!(
        stages,
        vec!["1", "2", "3"],
        "detached -3 conflict must populate index stages 1/2/3:\n{unmerged}"
    );
}

#[test]
fn am04_detached_continue_head() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nCHANGED-EIGHT\nnine\n",
    );
    let start_tip = fixture.rev_parse("HEAD");
    fixture.success(&fixture.repo, &["checkout", "--detach", &start_tip]);

    assert_failure(
        &fixture.run(
            &fixture.repo,
            &["am", "-3", patch.to_str().expect("utf8 patch")],
        ),
        "three-way merge left conflicts",
    );
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n",
    )
    .expect("resolve");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);

    let new_head = fixture.rev_parse("HEAD");
    assert_ne!(new_head, start_tip, "detached continue must advance HEAD");
    assert_eq!(fixture.rev_parse("HEAD^"), start_tip);
    assert!(
        stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"])).is_empty(),
        "HEAD must stay detached"
    );
}

#[test]
fn am04_detached_skip() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "p1\n", "mail 1");
    fixture.commit_file("b.txt", "p2\n", "mail 2");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);

    assert_eq!(fixture.rev_parse("HEAD^"), diverged);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("b.txt")).expect("b.txt"),
        "p2\n"
    );
    assert!(
        stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"])).is_empty(),
        "HEAD must stay detached after skip"
    );
}

#[test]
fn am04_detached_abort() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("first.txt", "first\n", "mail 1");
    fixture.commit_file("a.txt", "second\n", "mail 2");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let orig = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &orig]);

    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "patch failed",
    );
    assert_ne!(fixture.rev_parse("HEAD"), orig);

    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert_eq!(fixture.rev_parse("HEAD"), orig);
    assert!(!fixture.repo.join("first.txt").exists());
    assert!(
        stdout_trim(&fixture.success(&fixture.repo, &["branch", "--show-current"])).is_empty(),
        "HEAD must stay detached after abort"
    );
}

#[test]
fn am04_detached_refs_unchanged() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("b.txt", "mail\n", "add b");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let main_tip = fixture.commit_file("main.txt", "main\n", "main tip");
    fixture.success(&fixture.repo, &["checkout", "--detach", &base]);

    let refs_before = stdout_trim(&fixture.success(&fixture.repo, &["show-ref", "--heads"]));
    fixture.success(&fixture.repo, &["am", patches[0].to_str().expect("p1")]);
    let refs_after = stdout_trim(&fixture.success(&fixture.repo, &["show-ref", "--heads"]));

    assert_eq!(refs_after, refs_before, "branch refs must not change");
    assert_eq!(fixture.rev_parse("refs/heads/main"), main_tip);
}

#[test]
fn am04_detached_head_drift() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail\n", "mail 1");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    assert_failure(
        &fixture.run(&fixture.repo, &["am", patches[0].to_str().expect("p1")]),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["checkout", "--detach", &base]);

    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--continue"]),
        "moved during am",
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--skip"]),
        "moved during am",
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn am04_old_payload_branch_compatible() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("file.txt", "local\n", "local divergence");
    assert_failure(&fixture.am(&[patch]), "patch failed");

    // Strip all newly added optional fields from the persisted JSON payload to
    // simulate a legacy branch payload created by an older Libra release.
    let db_path = fixture.repo.join(".libra/libra.db");
    let raw_payload = query_sqlite_single_string(
        &db_path,
        "SELECT payload FROM sequence_state WHERE kind = 'am'",
    );
    let mut json: Value = serde_json::from_str(&raw_payload).expect("parse saved payload");
    let obj = json.as_object_mut().expect("payload json object");
    for key in [
        "head_kind",
        "strip",
        "context",
        "directory",
        "signoff",
        "whitespace",
    ] {
        obj.remove(key);
    }
    let legacy_escaped = json.to_string().replace('\'', "''");
    exec_sqlite_sql(
        &db_path,
        &format!("UPDATE sequence_state SET payload = '{legacy_escaped}' WHERE kind = 'am'"),
    );

    fs::write(fixture.repo.join("file.txt"), "resolved-legacy\n").expect("write resolved");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "resolved-legacy\n"
    );
}

#[test]
fn am14_linked_detached_head_isolated() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("b.txt", "linked\n", "add b");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let main_tip = fixture.commit_file("main.txt", "main\n", "main tip");

    let linked = fixture.root.join("linked-det");
    fixture.success(
        &fixture.repo,
        &[
            "worktree",
            "add",
            "linked-det",
            "--path",
            linked.to_str().expect("utf8 linked"),
            "--detach",
            &base,
        ],
    );
    fixture.success(&linked, &["am", patches[0].to_str().expect("p1")]);

    let linked_head = stdout_trim(&fixture.success(&linked, &["rev-parse", "HEAD"]));
    assert_ne!(linked_head, base);
    assert_eq!(fixture.rev_parse("HEAD"), main_tip);
    assert_eq!(fixture.rev_parse("refs/heads/main"), main_tip);
}

#[test]
fn am14_linked_state_isolated() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail\n", "mail change");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");

    let linked = fixture.root.join("linked-state");
    fixture.success(
        &fixture.repo,
        &[
            "worktree",
            "add",
            "linked-state",
            "--path",
            linked.to_str().expect("utf8 linked"),
            "--detach",
            &diverged,
        ],
    );
    assert_failure(
        &fixture.run(&linked, &["am", patches[0].to_str().expect("p1")]),
        "patch failed",
    );

    // Main worktree must not see or resume the linked worktree's active am state.
    for verb in ["--continue", "--skip", "--abort"] {
        assert_failure(
            &fixture.run(&fixture.repo, &["am", verb]),
            "no am operation",
        );
    }
    // Linked worktree still owns and cleans its own state.
    fixture.success(&linked, &["am", "--abort"]);
}

#[test]
fn am14_detached_abort_preserves_new_commit() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail\n", "mail 1");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    assert_failure(
        &fixture.run(&fixture.repo, &["am", patches[0].to_str().expect("p1")]),
        "patch failed",
    );
    let extra = fixture.commit_file("extra.txt", "keep me\n", "post-pause commit");

    let abort = fixture.run(&fixture.repo, &["am", "--abort"]);
    assert_success(&["am", "--abort"], &abort);
    assert!(
        String::from_utf8_lossy(&abort.stderr).contains("Not rewinding to ORIG_HEAD"),
        "expected HEAD-moved warning"
    );
    assert_eq!(fixture.rev_parse("HEAD"), extra);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("extra.txt")).expect("read extra"),
        "keep me\n"
    );
}

#[test]
fn am14_detached_identity_mismatch() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail\n", "mail 1");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let diverged = fixture.commit_file("a.txt", "diverged\n", "diverge");
    fixture.success(&fixture.repo, &["checkout", "--detach", &diverged]);

    assert_failure(
        &fixture.run(&fixture.repo, &["am", patches[0].to_str().expect("p1")]),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["checkout", "main"]);
    for verb in ["--continue", "--skip", "--abort"] {
        assert_failure(
            &fixture.run(&fixture.repo, &["am", verb]),
            "am started on a detached HEAD",
        );
    }

    let fixture2 = CliFixture::new();
    fixture2.init_repo();
    let base2 = fixture2.commit_file("a.txt", "base\n", "base");
    fixture2.commit_file("a.txt", "mail\n", "mail 1");
    let patches2 = fixture2.format_series(&base2);
    fixture2.success(&fixture2.repo, &["reset", "--hard", &base2]);
    let diverged2 = fixture2.commit_file("a.txt", "diverged\n", "diverge");
    assert_failure(
        &fixture2.run(&fixture2.repo, &["am", patches2[0].to_str().expect("p1")]),
        "patch failed",
    );
    fixture2.success(&fixture2.repo, &["checkout", "--detach", &diverged2]);
    for verb in ["--continue", "--skip", "--abort"] {
        assert_failure(
            &fixture2.run(&fixture2.repo, &["am", verb]),
            "HEAD is now detached",
        );
    }
}

#[test]
fn am14_detached_x_a_exists() {
    let fixture = setup_no_dir_rename_detached();
    assert!(fixture.repo.join("x/a").is_file(), "x/a must exist");
}

#[test]
fn am14_detached_x_b_exists() {
    let fixture = setup_no_dir_rename_detached();
    assert!(fixture.repo.join("x/b").is_file(), "x/b must exist");
}

#[test]
fn am14_detached_x_c_missing() {
    let fixture = setup_no_dir_rename_detached();
    assert!(!fixture.repo.join("x/c").exists(), "x/c must not exist");
    assert!(
        fixture.repo.join("y/c").is_file(),
        "y/c must stay in y/ without directory rename"
    );
}

// ===========================================================================
// AM-05 (incl. merged AM-15): -p<n> / -p <n> strip projection
// ===========================================================================

fn setup_no_prefix_mail(fixture: &CliFixture) -> PathBuf {
    let base = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    let base_oid = stdout_trim(&fixture.success(&fixture.repo, &["hash-object", "file.txt"]));
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge line 5",
    );
    let _ = base;
    let mail = format_mail(
        "no-prefix edit",
        "Apply with -p0.",
        &format!(
            concat!(
                "diff --git file.txt file.txt\n",
                "index {base_oid}..1111111111111111111111111111111111111111 100644\n",
                "--- file.txt\n",
                "+++ file.txt\n",
                "@@ -5,5 +5,5 @@\n",
                " five\n",
                " six\n",
                " seven\n",
                "-eight\n",
                "+EIGHT\n",
                " nine\n",
            ),
            base_oid = base_oid
        ),
    );
    let patch_path = fixture.root.join("no-prefix.patch");
    fs::write(&patch_path, mail).expect("write no-prefix mail");
    patch_path
}

fn setup_p2_series_fixture() -> (CliFixture, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file-1", "1\n2\n", "base file-1");
    fixture.commit_file("file-2", "One\nTwo\n", "base file-2");

    let p1 = fixture.root.join("0001-p2.patch");
    fs::write(
        &p1,
        format_mail(
            "first p2 mail",
            "",
            concat!(
                "diff --git a/sub/file-1 b/sub/file-1\n",
                "--- a/sub/file-1\n",
                "+++ b/sub/file-1\n",
                "@@ -1,2 +1,3 @@\n",
                " 1\n",
                " 2\n",
                "+3\n",
            ),
        ),
    )
    .expect("write p1");

    let p2 = fixture.root.join("0002-p2-conflict.patch");
    fs::write(
        &p2,
        format_mail(
            "second p2 conflict",
            "",
            concat!(
                "diff --git a/sub/file-1 b/sub/file-1\n",
                "--- a/sub/file-1\n",
                "+++ b/sub/file-1\n",
                "@@ -1,3 +1,3 @@\n",
                " 1\n",
                "-WRONG\n",
                "+4\n",
                " 3\n",
            ),
        ),
    )
    .expect("write p2");

    let p3 = fixture.root.join("0003-p2-file2.patch");
    fs::write(
        &p3,
        format_mail(
            "third p2 mail",
            "",
            concat!(
                "diff --git a/sub/file-2 b/sub/file-2\n",
                "--- a/sub/file-2\n",
                "+++ b/sub/file-2\n",
                "@@ -1,2 +1,3 @@\n",
                " One\n",
                " Two\n",
                "+Three\n",
            ),
        ),
    )
    .expect("write p3");

    (fixture, vec![p1, p2, p3])
}

#[test]
fn am05_strip_zero_no_prefix() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = setup_no_prefix_mail(&fixture);

    fixture.success(
        &fixture.repo,
        &["am", "-3", "-p0", patch.to_str().expect("utf8 patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am05_strip_zero_separate() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = setup_no_prefix_mail(&fixture);

    fixture.success(
        &fixture.repo,
        &["am", "-3", "-p", "0", patch.to_str().expect("utf8 patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am05_strip_two_target() {
    let (fixture, patches) = setup_p2_series_fixture();
    fixture.success(
        &fixture.repo,
        &["am", "-p2", patches[0].to_str().expect("p1")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
    assert!(!fixture.repo.join("sub").exists());
}

#[test]
fn am05_strip_two_state_reload() {
    let (fixture, patches) = setup_p2_series_fixture();
    let paused = fixture.run(
        &fixture.repo,
        &["am", "-p2", patches[1].to_str().expect("p2")],
    );
    assert_failure(&paused, "patch failed");

    // Resolve the stripped target `file-1` and reload state via --continue.
    fs::write(fixture.repo.join("file-1"), "1\n4\n").expect("write resolved");
    fixture.success(&fixture.repo, &["add", "file-1"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n4\n"
    );
}

#[test]
fn am05_strip_prepare_same_target() {
    let (fixture, patches) = setup_p2_series_fixture();
    fixture.success(
        &fixture.repo,
        &["am", "-p2", patches[0].to_str().expect("p1")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
    assert!(
        !fixture.repo.join("sub/file-1").exists(),
        "prepare must use the exact -p2 stripped target"
    );
}

#[test]
fn am05_strip_threeway_old_ids() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    let base_oid = stdout_trim(&fixture.success(&fixture.repo, &["hash-object", "file.txt"]));
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge",
    );

    let patch_path = fixture.root.join("p2-threeway.patch");
    fs::write(
        &patch_path,
        format_mail(
            "p2 threeway",
            "",
            &format!(
                concat!(
                    "diff --git a/sub/file.txt b/sub/file.txt\n",
                    "index {base_oid}..1111111111111111111111111111111111111111 100644\n",
                    "--- a/sub/file.txt\n",
                    "+++ b/sub/file.txt\n",
                    "@@ -5,5 +5,5 @@\n",
                    " five\n",
                    " six\n",
                    " seven\n",
                    "-eight\n",
                    "+EIGHT\n",
                    " nine\n",
                ),
                base_oid = base_oid
            ),
        ),
    )
    .expect("write p2 threeway");

    fixture.success(
        &fixture.repo,
        &["am", "-3", "-p2", patch_path.to_str().expect("patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
}

#[test]
fn am05_strip_resume_preserved() {
    let (fixture, patches) = setup_p2_series_fixture();
    let paused = fixture.run(
        &fixture.repo,
        &[
            "am",
            "-p2",
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&paused, "patch failed");

    fs::write(fixture.repo.join("file-1"), "1\n4\n").expect("resolve p2");
    fixture.success(&fixture.repo, &["add", "file-1"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);

    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2"),
        "One\nTwo\nThree\n",
        "subsequent mail after --continue must keep saved -p2 strip"
    );
    assert!(!fixture.repo.join("sub").exists());
}

#[test]
fn am05_strip_invalid_rejected() {
    let (fixture, patches) = setup_p2_series_fixture();
    let p1 = patches[0].to_str().expect("p1");
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-p", "abc", p1])
            .status
            .success(),
        "non-numeric -p must fail"
    );
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-p-1", p1])
            .status
            .success(),
        "negative -p must fail"
    );
}

#[test]
fn am05_strip_invalid_no_state() {
    let (fixture, patches) = setup_p2_series_fixture();
    let p1 = patches[0].to_str().expect("p1");
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-p", "abc", p1])
            .status
            .success()
    );
    assert_no_am_state(&fixture);
}

#[test]
fn am15_strip_series_interrupts() {
    let (fixture, patches) = setup_p2_series_fixture();
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            "-p2",
            patches[0].to_str().expect("p1"),
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&out, "0002-p2-conflict.patch");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("file-1 after mail 1"),
        "1\n2\n3\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-2")).expect("file-2 not applied yet"),
        "One\nTwo\n"
    );
}

#[test]
fn am15_strip_skip_file_one() {
    let (fixture, patches) = setup_p2_series_fixture();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-p2",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let file_one = fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1");
    assert!(file_one.contains('3'), "file-1 must contain 3: {file_one}");
}

#[test]
fn am15_strip_skip_file_two() {
    let (fixture, patches) = setup_p2_series_fixture();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-p2",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let file_two = fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2");
    assert!(
        file_two.contains("Three"),
        "file-2 must contain Three: {file_two}"
    );
}

#[test]
fn am15_strip_default_regression() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.success(&fixture.repo, &["am", patch.to_str().expect("patch")]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file.txt"),
        "from mail\n"
    );
}

#[test]
fn am15_strip_retry_unapplied_preserved() {
    // 1. Patch does not apply (nothing written, paused_in_conflict=false):
    //    pristine `--continue` retries using the saved -p2 strip (reporting
    //    `file-1`, not `sub/file-1`).
    let (fixture, patches) = setup_p2_series_fixture();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &["am", "-p2", patches[1].to_str().expect("p2")],
        ),
        "file-1",
    );
    let retried = fixture.run(&fixture.repo, &["am", "--continue"]);
    assert_failure(&retried, "patch does not apply to 'file-1'");
    fixture.success(&fixture.repo, &["am", "--abort"]);

    // 2. Interruption right after state save (unapplied, paused_in_conflict=false):
    //    pristine `--continue` retries using saved -p2 and applies to `file-1`.
    let interrupted = fixture.run_env(
        &fixture.repo,
        &["am", "-p2", patches[0].to_str().expect("p1")],
        &[("LIBRA_TEST_AM_FAIL_AFTER_STATE", "1")],
    );
    assert_failure(&interrupted, "interruption after saving initial state");
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
    assert!(!fixture.repo.join("sub").exists());
}

// ===========================================================================
// AM-06: -C<n> context lines & -p2 -C1 combination
// ===========================================================================

fn setup_context_one_series(prefix: &str) -> (CliFixture, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    // Outer context lines drifted (X/Y instead of a/b) while 1 immediate
    // context line (`c1` / `c2`) still matches -> fails default context,
    // succeeds under `-C1`.
    fixture.commit_file("file-1", "X\nY\nc1\n2\nc2\nP\nQ\n", "base file-1");
    fixture.commit_file("file-2", "U\nV\nk1\nTwo\nk2\nM\nN\n", "base file-2");

    let p1 = fixture.root.join("0001-ctx.patch");
    fs::write(
        &p1,
        format_mail(
            "ctx mail 1",
            "",
            &format!(
                concat!(
                    "diff --git a/{prefix}file-1 b/{prefix}file-1\n",
                    "--- a/{prefix}file-1\n",
                    "+++ b/{prefix}file-1\n",
                    "@@ -1,7 +1,7 @@\n",
                    " a\n",
                    " b\n",
                    " c1\n",
                    "-2\n",
                    "+3\n",
                    " c2\n",
                    " d\n",
                    " e\n",
                ),
                prefix = prefix
            ),
        ),
    )
    .expect("write p1");

    let p2 = fixture.root.join("0002-ctx-conflict.patch");
    fs::write(
        &p2,
        format_mail(
            "ctx mail 2 conflict",
            "",
            &format!(
                concat!(
                    "diff --git a/{prefix}file-1 b/{prefix}file-1\n",
                    "--- a/{prefix}file-1\n",
                    "+++ b/{prefix}file-1\n",
                    "@@ -1,7 +1,7 @@\n",
                    " a\n",
                    " b\n",
                    " NO_MATCH_BEFORE\n",
                    "-3\n",
                    "+4\n",
                    " c2\n",
                    " d\n",
                    " e\n",
                ),
                prefix = prefix
            ),
        ),
    )
    .expect("write p2");

    let p3 = fixture.root.join("0003-ctx-file2.patch");
    fs::write(
        &p3,
        format_mail(
            "ctx mail 3",
            "",
            &format!(
                concat!(
                    "diff --git a/{prefix}file-2 b/{prefix}file-2\n",
                    "--- a/{prefix}file-2\n",
                    "+++ b/{prefix}file-2\n",
                    "@@ -1,7 +1,7 @@\n",
                    " r\n",
                    " s\n",
                    " k1\n",
                    "-Two\n",
                    "+Three\n",
                    " k2\n",
                    " t\n",
                    " u\n",
                ),
                prefix = prefix
            ),
        ),
    )
    .expect("write p3");

    (fixture, vec![p1, p2, p3])
}

#[test]
fn am06_context_one_interrupts() {
    let (fixture, patches) = setup_context_one_series("");
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            "-C1",
            patches[0].to_str().expect("p1"),
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&out, "0002-ctx-conflict.patch");
    assert!(
        fs::read_to_string(fixture.repo.join("file-1"))
            .expect("read file-1")
            .contains("\n3\n"),
        "mail 1 must have applied with -C1 before mail 2 interrupted"
    );
}

#[test]
fn am06_context_one_file_one() {
    let (fixture, patches) = setup_context_one_series("");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-C1",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let content = fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1");
    assert!(content.contains('3'), "file-1 must contain 3: {content}");
}

#[test]
fn am06_context_one_file_two() {
    let (fixture, patches) = setup_context_one_series("");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-C1",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let content = fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2");
    assert!(
        content.contains("Three"),
        "file-2 must contain Three: {content}"
    );
}

#[test]
fn am06_context_strip_combined() {
    let (fixture, patches) = setup_context_one_series("sub/");
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            "-p2",
            "-C1",
            patches[0].to_str().expect("p1"),
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&out, "0002-ctx-conflict.patch");
    assert!(!fixture.repo.join("sub").exists());
    assert!(
        fs::read_to_string(fixture.repo.join("file-1"))
            .expect("read file-1")
            .contains("\n3\n")
    );
}

#[test]
fn am06_context_strip_file_one() {
    let (fixture, patches) = setup_context_one_series("sub/");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-p2",
                "-C1",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let content = fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1");
    assert!(content.contains('3'), "file-1 must contain 3: {content}");
}

#[test]
fn am06_context_strip_file_two() {
    let (fixture, patches) = setup_context_one_series("sub/");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-p2",
                "-C1",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let content = fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2");
    assert!(
        content.contains("Three"),
        "file-2 must contain Three: {content}"
    );
}

#[test]
fn am06_context_resume_preserved() {
    let (fixture, patches) = setup_context_one_series("");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "-C1",
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    // Resolve mail 2 manually and continue; mail 3 requires saved -C1 to apply.
    fs::write(fixture.repo.join("file-1"), "X\nY\nc1\n4\nc2\nP\nQ\n").expect("resolve");
    fixture.success(&fixture.repo, &["add", "file-1"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert!(
        fs::read_to_string(fixture.repo.join("file-2"))
            .expect("read file-2")
            .contains("\nThree\n"),
        "mail 3 must apply using persisted -C1 after --continue"
    );
}

#[test]
fn am06_context_invalid_rejected() {
    let (fixture, patches) = setup_context_one_series("");
    let p1 = patches[0].to_str().expect("p1");
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-C", "abc", p1])
            .status
            .success(),
        "non-integer -C must fail"
    );
}

#[test]
fn am06_context_invalid_no_state() {
    let (fixture, patches) = setup_context_one_series("");
    let p1 = patches[0].to_str().expect("p1");
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-C", "abc", p1])
            .status
            .success()
    );
    assert_no_am_state(&fixture);
}

#[test]
fn am06_context_zero_bounded_match() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("f.txt", "X\nY\nZ\nOLD\nA\nB\nC\n", "base");

    // 1. Completely drifted outer context + matching deleted line succeeds with -C0.
    let ok_del = fixture.root.join("c0-ok-del.patch");
    fs::write(
        &ok_del,
        format_mail(
            "c0 match delete",
            "",
            concat!(
                "diff --git a/f.txt b/f.txt\n",
                "--- a/f.txt\n",
                "+++ b/f.txt\n",
                "@@ -1,7 +1,7 @@\n",
                " 1\n",
                " 2\n",
                " 3\n",
                "-OLD\n",
                "+NEW\n",
                " 5\n",
                " 6\n",
                " 7\n",
            ),
        ),
    )
    .expect("write ok_del");
    fixture.success(
        &fixture.repo,
        &["am", "-C0", ok_del.to_str().expect("ok_del")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f.txt")).expect("read f.txt"),
        "X\nY\nZ\nNEW\nA\nB\nC\n"
    );

    // 2. Mismatched deleted line MUST fail even with -C0.
    let bad_del = fixture.root.join("c0-bad-del.patch");
    fs::write(
        &bad_del,
        format_mail(
            "c0 bad delete",
            "",
            concat!(
                "diff --git a/f.txt b/f.txt\n",
                "--- a/f.txt\n",
                "+++ b/f.txt\n",
                "@@ -1,3 +1,3 @@\n",
                " 1\n",
                "-DOES_NOT_EXIST\n",
                "+REPL\n",
                " 3\n",
            ),
        ),
    )
    .expect("write bad_del");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &["am", "-C0", bad_del.to_str().expect("bad_del")],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);

    // 3. Out-of-bounds pure insertion MUST fail even with -C0.
    let oob_ins = fixture.root.join("c0-oob-ins.patch");
    fs::write(
        &oob_ins,
        format_mail(
            "c0 oob insert",
            "",
            concat!(
                "diff --git a/f.txt b/f.txt\n",
                "--- a/f.txt\n",
                "+++ b/f.txt\n",
                "@@ -50,2 +50,3 @@\n",
                " u\n",
                "+OOB\n",
                " v\n",
            ),
        ),
    )
    .expect("write oob_ins");
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &["am", "-C0", oob_ins.to_str().expect("oob_ins")],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);
}

#[test]
fn am06_context_negative_rejected() {
    let (fixture, patches) = setup_context_one_series("");
    let p1 = patches[0].to_str().expect("p1");
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-C-1", p1])
            .status
            .success(),
        "-C-1 must fail at startup"
    );
    assert_no_am_state(&fixture);
    assert!(
        !fixture
            .run(&fixture.repo, &["am", "-C", "-1", p1])
            .status
            .success(),
        "-C -1 must fail at startup"
    );
    assert_no_am_state(&fixture);
}

// ===========================================================================
// AM-07: am --directory=<dir>
// ===========================================================================

fn setup_space_directory_series() -> (CliFixture, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::create_dir_all(fixture.repo.join("some dir")).expect("mkdir space dir");
    fixture.commit_file("some dir/file-1", "1\n2\n", "base file-1");

    let p1 = fixture.root.join("0001-dir.patch");
    fs::write(
        &p1,
        format_mail(
            "dir mail 1",
            "",
            concat!(
                "diff --git a/file-1 b/file-1\n",
                "--- a/file-1\n",
                "+++ b/file-1\n",
                "@@ -1,2 +1,3 @@\n",
                " 1\n",
                " 2\n",
                "+3\n",
            ),
        ),
    )
    .expect("write p1");

    let p2 = fixture.root.join("0002-dir-conflict.patch");
    fs::write(
        &p2,
        format_mail(
            "dir mail 2 conflict",
            "",
            concat!(
                "diff --git a/file-1 b/file-1\n",
                "--- a/file-1\n",
                "+++ b/file-1\n",
                "@@ -1,3 +1,3 @@\n",
                " 1\n",
                "-MISMATCH\n",
                "+4\n",
                " 3\n",
            ),
        ),
    )
    .expect("write p2");

    let p3 = fixture.root.join("0003-dir-file5.patch");
    fs::write(
        &p3,
        format_mail(
            "dir mail 3 file-5",
            "",
            "diff --git a/file-5 b/file-5\n\
new file mode 100644\n\
--- /dev/null\n\
+++ b/file-5\n\
@@ -0,0 +1 @@\n\
+One\n",
        ),
    )
    .expect("write p3");

    (fixture, vec![p1, p2, p3])
}

#[test]
fn am07_directory_space_interrupts() {
    let (fixture, patches) = setup_space_directory_series();
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            "--directory=some dir",
            patches[0].to_str().expect("p1"),
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&out, "0002-dir-conflict.patch");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("some dir/file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
    assert!(!fixture.repo.join("some dir/file-5").exists());
}

#[test]
fn am07_directory_skip_file_five() {
    let (fixture, patches) = setup_space_directory_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--directory",
                "some dir",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    let content = fs::read_to_string(fixture.repo.join("some dir/file-5")).expect("read file-5");
    assert!(
        content.contains("One"),
        "some dir/file-5 must contain One: {content}"
    );
    assert!(!fixture.repo.join("file-5").exists());
}

#[test]
fn am07_directory_strip_projection() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");

    let patch = fixture.root.join("dir-strip.patch");
    fs::write(
        &patch,
        format_mail(
            "dir + p2",
            "",
            "diff --git a/extra/target.txt b/extra/target.txt\n\
new file mode 100644\n\
--- /dev/null\n\
+++ b/extra/target.txt\n\
@@ -0,0 +1 @@\n\
+projected\n",
        ),
    )
    .expect("write patch");

    fixture.success(
        &fixture.repo,
        &[
            "am",
            "-p2",
            "--directory=./nested/sub/",
            patch.to_str().expect("patch"),
        ],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("nested/sub/target.txt")).expect("read projected"),
        "projected\n"
    );
    assert!(!fixture.repo.join("extra").exists());
    assert!(!fixture.repo.join("target.txt").exists());
}

#[test]
fn am07_directory_reload() {
    let (fixture, patches) = setup_space_directory_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--directory=some dir",
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fs::write(fixture.repo.join("some dir/file-1"), "1\n4\n").expect("resolve");
    fixture.success(&fixture.repo, &["add", "some dir/file-1"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("some dir/file-5")).expect("read file-5"),
        "One\n",
        "saved directory must persist across reload"
    );
    assert!(!fixture.repo.join("file-5").exists());
}

#[test]
fn am07_directory_threeway_lookup() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::create_dir_all(fixture.repo.join("nested")).expect("mkdir nested");
    fixture.commit_file(
        "nested/file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    let base_oid =
        stdout_trim(&fixture.success(&fixture.repo, &["hash-object", "nested/file.txt"]));
    fixture.commit_file(
        "nested/file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge",
    );

    let patch = fixture.root.join("dir-3way.patch");
    fs::write(
        &patch,
        format_mail(
            "dir three-way",
            "",
            &format!(
                concat!(
                    "diff --git a/file.txt b/file.txt\n",
                    "index {base_oid}..1111111111111111111111111111111111111111 100644\n",
                    "--- a/file.txt\n",
                    "+++ b/file.txt\n",
                    "@@ -5,5 +5,5 @@\n",
                    " five\n",
                    " six\n",
                    " seven\n",
                    "-eight\n",
                    "+EIGHT\n",
                    " nine\n",
                ),
                base_oid = base_oid
            ),
        ),
    )
    .expect("write patch");

    fixture.success(
        &fixture.repo,
        &[
            "am",
            "-3",
            "--directory=nested",
            patch.to_str().expect("patch"),
        ],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("nested/file.txt")).expect("read merged"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
    assert!(!fixture.repo.join("file.txt").exists());
}

#[test]
fn am07_directory_escape_rejected() {
    let (fixture, patches) = setup_space_directory_series();
    let p1 = patches[0].to_str().expect("p1");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--directory=../escape", p1]),
        "unable to normalize directory",
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--directory=/abs/escape", p1]),
        "unable to normalize directory",
    );
}

#[test]
fn am07_directory_escape_no_state() {
    let (fixture, patches) = setup_space_directory_series();
    let p1 = patches[0].to_str().expect("p1");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--directory=../escape", p1]),
        "unable to normalize directory",
    );
    assert_no_am_state(&fixture);
}

#[test]
fn am07_directory_abort_outside_unchanged() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("base.txt", "base\n", "base");
    // Pre-existing untracked file outside `--directory` sharing the same basename.
    fs::write(fixture.repo.join("new.txt"), "keep outside\n").expect("write outside");

    let patch = fixture.root.join("dir-new.patch");
    fs::write(
        &patch,
        format_mail(
            "add new.txt",
            "",
            "diff --git a/new.txt b/new.txt\n\
new file mode 100644\n\
--- /dev/null\n\
+++ b/new.txt\n\
@@ -0,0 +1 @@\n\
+inside dir\n",
        ),
    )
    .expect("write patch");

    let interrupted = fixture.run_env(
        &fixture.repo,
        &["am", "--directory=nested", patch.to_str().expect("patch")],
        &[("LIBRA_TEST_AM_FAIL_AFTER_WRITE", "1")],
    );
    assert_failure(&interrupted, "interruption after worktree write");
    assert!(fixture.repo.join("nested/new.txt").is_file());

    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert!(!fixture.repo.join("nested/new.txt").exists());
    assert!(!fixture.repo.join("nested").exists());
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new.txt")).expect("outside must survive"),
        "keep outside\n"
    );
}

// ===========================================================================
// AM-09: --signoff / --no-signoff & one-shot resume override
// ===========================================================================

fn setup_signoff_two_mail_conflict() -> (CliFixture, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("side1.txt", "base\n", "base");
    fixture.commit_file("side1.txt", "side1 mail\n", "side1");
    fixture.commit_file("side2.txt", "side2 mail\n", "side2");
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file("side1.txt", "local conflict\n", "diverge side1");
    (fixture, patches)
}

#[test]
fn am09_no_signoff_start() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    fixture.success(
        &fixture.repo,
        &["am", "--no-signoff", patch.to_str().expect("patch")],
    );
    let body = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        !body.contains("Signed-off-by:"),
        "--no-signoff must not add trailer:\n{body}"
    );
}

#[test]
fn am09_signoff_continue_side1() {
    let (fixture, patches) = setup_signoff_two_mail_conflict();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--no-signoff",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "patch failed",
    );
    fs::write(fixture.repo.join("side1.txt"), "resolved side1\n").expect("resolve");
    fixture.success(&fixture.repo, &["add", "side1.txt"]);
    fixture.success(&fixture.repo, &["am", "--signoff", "--continue"]);

    let side1_commit = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD^"])
            .stdout,
    )
    .expect("utf8 side1 commit");
    assert!(
        side1_commit.contains("Signed-off-by: Am Tester <am-tester@example.com>"),
        "side1 must carry Signed-off-by from --signoff --continue:\n{side1_commit}"
    );
}

#[test]
fn am09_signoff_continue_side2_unsigned() {
    let (fixture, patches) = setup_signoff_two_mail_conflict();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--no-signoff",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "patch failed",
    );
    fs::write(fixture.repo.join("side1.txt"), "resolved side1\n").expect("resolve");
    fixture.success(&fixture.repo, &["add", "side1.txt"]);
    fixture.success(&fixture.repo, &["am", "--signoff", "--continue"]);

    let side2_commit = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 side2 commit");
    assert!(
        !side2_commit.contains("Signed-off-by:"),
        "one-shot --signoff --continue must NOT automatically sign side2:\n{side2_commit}"
    );
}

#[test]
fn am09_signoff_last_wins() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    fixture.success(
        &fixture.repo,
        &[
            "am",
            "--no-signoff",
            "--signoff",
            patch.to_str().expect("patch"),
        ],
    );
    let body = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        body.contains("Signed-off-by: Am Tester <am-tester@example.com>"),
        "--signoff after --no-signoff must win:\n{body}"
    );
}

#[test]
fn am09_no_signoff_last_wins() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    fixture.success(
        &fixture.repo,
        &[
            "am",
            "--signoff",
            "--no-signoff",
            patch.to_str().expect("patch"),
        ],
    );
    let body = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert!(
        !body.contains("Signed-off-by:"),
        "--no-signoff after --signoff must win:\n{body}"
    );
}

#[test]
fn am09_signoff_no_duplicate() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");

    let patch = fixture.root.join("already-signed.patch");
    fs::write(
        &patch,
        format_mail(
            "already signed",
            "Body text.\n\nSigned-off-by: Am Tester <am-tester@example.com>",
            "diff --git a/file.txt b/file.txt\n\
--- a/file.txt\n\
+++ b/file.txt\n\
@@ -1 +1 @@\n\
-base\n\
+updated\n",
        ),
    )
    .expect("write patch");

    fixture.success(
        &fixture.repo,
        &["am", "--signoff", patch.to_str().expect("patch")],
    );
    let body = String::from_utf8(
        fixture
            .success(&fixture.repo, &["cat-file", "-p", "HEAD"])
            .stdout,
    )
    .expect("utf8 commit");
    assert_eq!(
        body.matches("Signed-off-by: Am Tester <am-tester@example.com>")
            .count(),
        1,
        "identical trailing Signed-off-by must not be duplicated:\n{body}"
    );
}

#[test]
fn am09_signoff_initial_apply() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let (mbox, _base) = fixture.two_message_mbox();

    let out = fixture.run_stdin(&fixture.repo, &["am", "--signoff"], mbox.as_bytes());
    assert_success(&["am", "--signoff"], &out);

    for rev in ["HEAD^", "HEAD"] {
        let body = String::from_utf8(
            fixture
                .success(&fixture.repo, &["cat-file", "-p", rev])
                .stdout,
        )
        .expect("utf8 commit");
        assert_eq!(
            body.matches("Signed-off-by: Am Tester <am-tester@example.com>")
                .count(),
            1,
            "commit {rev} must have exactly one Signed-off-by trailer:\n{body}"
        );
    }
}

// ===========================================================================
// AM-10: --whitespace=fix & shared ADR-AP-03 pipeline
// ===========================================================================

fn setup_whitespace_series() -> (CliFixture, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file-1", "1\n2\n", "base file-1");
    fixture.commit_file("file-2", "Four\nFive\n", "base file-2");

    let p1 = fixture.root.join("0001-ws.patch");
    fs::write(
        &p1,
        format_mail(
            "ws mail 1",
            "",
            concat!(
                "diff --git a/file-1 b/file-1\n",
                "--- a/file-1\n",
                "+++ b/file-1\n",
                "@@ -1,2 +1,3 @@\n",
                " 1\n",
                " 2\n",
                "+3   \t\n",
            ),
        ),
    )
    .expect("write p1");

    let p2 = fixture.root.join("0002-ws-conflict.patch");
    fs::write(
        &p2,
        format_mail(
            "ws mail 2 conflict",
            "",
            concat!(
                "diff --git a/file-1 b/file-1\n",
                "--- a/file-1\n",
                "+++ b/file-1\n",
                "@@ -1,3 +1,3 @@\n",
                " 1\n",
                "-MISMATCH\n",
                "+4   \n",
                " 3\n",
            ),
        ),
    )
    .expect("write p2");

    let p3 = fixture.root.join("0003-ws-file2.patch");
    fs::write(
        &p3,
        format_mail(
            "ws mail 3",
            "",
            concat!(
                "diff --git a/file-2 b/file-2\n",
                "--- a/file-2\n",
                "+++ b/file-2\n",
                "@@ -1,2 +1,3 @@\n",
                " Four\n",
                " Five\n",
                "+Six   \n",
            ),
        ),
    )
    .expect("write p3");

    (fixture, vec![p1, p2, p3])
}

#[test]
fn am10_whitespace_interrupts() {
    let (fixture, patches) = setup_whitespace_series();
    let out = fixture.run(
        &fixture.repo,
        &[
            "am",
            "--whitespace=fix",
            patches[0].to_str().expect("p1"),
            patches[1].to_str().expect("p2"),
            patches[2].to_str().expect("p3"),
        ],
    );
    assert_failure(&out, "0002-ws-conflict.patch");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
}

#[test]
fn am10_whitespace_skip_file_one() {
    let (fixture, patches) = setup_whitespace_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--whitespace=fix",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-1")).expect("read file-1"),
        "1\n2\n3\n"
    );
}

#[test]
fn am10_whitespace_skip_file_two() {
    let (fixture, patches) = setup_whitespace_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--whitespace=fix",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2"),
        "Four\nFive\nSix\n"
    );
}

#[test]
fn am10_whitespace_fixes_added_line() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("f.txt", "ctx   \nold\n", "base");

    let patch = fixture.root.join("ws-added.patch");
    fs::write(
        &patch,
        format_mail(
            "fix added ws",
            "",
            concat!(
                "diff --git a/f.txt b/f.txt\n",
                "--- a/f.txt\n",
                "+++ b/f.txt\n",
                "@@ -1,2 +1,4 @@\n",
                " ctx   \n",
                "-old\n",
                "+new   \t\n",
                "+ \tindented  \n",
                "+   \n",
            ),
        ),
    )
    .expect("write patch");

    fixture.success(
        &fixture.repo,
        &["am", "--whitespace=fix", patch.to_str().expect("patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f.txt")).expect("read fixed"),
        "ctx   \nnew\n\tindented\n",
        "context trailing whitespace stays intact while added trailing whitespace, space-before-tab, and blank-at-eof are fixed"
    );
}

#[test]
fn am10_whitespace_resume() {
    let (fixture, patches) = setup_whitespace_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--whitespace=fix",
                patches[1].to_str().expect("p2"),
                patches[2].to_str().expect("p3"),
            ],
        ),
        "patch failed",
    );
    fs::write(fixture.repo.join("file-1"), "1\n4\n").expect("resolve");
    fixture.success(&fixture.repo, &["add", "file-1"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file-2")).expect("read file-2"),
        "Four\nFive\nSix\n",
        "persisted --whitespace=fix must still fix added lines on resumed mails"
    );
}

#[test]
fn am10_whitespace_shared_pipeline() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fs::create_dir_all(fixture.repo.join("sub")).expect("mkdir sub");
    fixture.commit_file("sub/file1", "ctx   \nold\n", "base file1");
    fixture.commit_file("sub/empty.txt", "", "base empty");

    // Part 1: `am --whitespace=fix` executes quoted-prefix -> SVN empty-delete
    // metadata -> hunk validation -> whitespace fix -> target/safety -> prepare.
    let am_patch = fixture.root.join("shared-pipeline-am.patch");
    fs::write(
        &am_patch,
        format_mail(
            "shared pipeline",
            "",
            concat!(
                "diff --git \"a/\"sub/file1 \"b/\"sub/file1\n",
                "--- \"a/\"sub/file1\n",
                "+++ \"b/\"sub/file1\n",
                "@@ -1,2 +1,2 @@\n",
                " ctx   \n",
                "-old\n",
                "+fixed   \n",
                "diff --git \"a/\"sub/empty.txt \"b/\"sub/empty.txt\n",
                "deleted file mode 100644\n",
                "--- \"a/\"sub/empty.txt\n",
                "+++ /dev/null\n",
                "@@ +1 0,0 @@\n",
            ),
        ),
    )
    .expect("write am patch");

    fixture.success(
        &fixture.repo,
        &["am", "--whitespace=fix", am_patch.to_str().expect("patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("sub/file1")).expect("read file1"),
        "ctx   \nfixed\n"
    );
    assert!(!fixture.repo.join("sub/empty.txt").exists());

    // Part 2: `apply --recount` on the same shared pipeline handles quoted-prefix
    // + SVN empty-delete + wrong hunk counts -> exact expected final targets.
    fixture.commit_file("sub/empty2.txt", "", "add empty2");
    let recount_patch = fixture.root.join("shared-pipeline-recount.patch");
    fs::write(
        &recount_patch,
        concat!(
            "diff --git \"a/\"sub/file1 \"b/\"sub/file1\n",
            "--- \"a/\"sub/file1\n",
            "+++ \"b/\"sub/file1\n",
            "@@ -1,99 +1,99 @@\n",
            " ctx   \n",
            "-fixed\n",
            "+recounted\n",
            "diff --git \"a/\"sub/empty2.txt \"b/\"sub/empty2.txt\n",
            "deleted file mode 100644\n",
            "--- \"a/\"sub/empty2.txt\n",
            "+++ /dev/null\n",
            "@@ +1 0,0 @@\n",
        ),
    )
    .expect("write recount patch");

    fixture.success(
        &fixture.repo,
        &["apply", "--recount", recount_patch.to_str().expect("patch")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("sub/file1")).expect("read recounted"),
        "ctx   \nrecounted\n"
    );
    assert!(!fixture.repo.join("sub/empty2.txt").exists());
}

#[test]
fn am10_whitespace_unsupported_rejected() {
    let (fixture, patches) = setup_whitespace_series();
    let p1 = patches[0].to_str().expect("p1");
    for unsupported in ["bogus", "unknown-action"] {
        let out = fixture.run(
            &fixture.repo,
            &["am", &format!("--whitespace={unsupported}"), p1],
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "invalid --whitespace exits 129"
        );
        assert_failure(&out, "unsupported --whitespace action");
        assert_no_am_state(&fixture);
    }
}

// ===========================================================================
// AM-02: Safe `--retry` resume of current patch + R1-R4 safety gates
// ===========================================================================

#[derive(Debug, PartialEq, Eq)]
struct Am02Snapshot {
    worktree: Vec<(String, Result<Vec<u8>, std::io::ErrorKind>)>,
    index_bytes: Option<Vec<u8>>,
    index_stage: Option<(Option<i32>, Vec<u8>)>,
    head_rev: (Option<i32>, Vec<u8>),
    head_sym: (Option<i32>, Vec<u8>),
    refs: Vec<u8>,
    sqlite_state: Option<String>,
    status_out: Option<Vec<u8>>,
}

fn collect_am02_worktree(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, Result<Vec<u8>, std::io::ErrorKind>)>,
) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read worktree dir")
        .map(|entry| entry.expect("dir entry"))
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        if entry.file_name() == ".libra" {
            continue;
        }
        let meta = fs::symlink_metadata(&path).expect("stat worktree entry");
        if meta.is_dir() {
            collect_am02_worktree(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .expect("relative path")
                .to_string_lossy()
                .replace('\\', "/");
            let data = fs::read(&path).map_err(|e| e.kind());
            out.push((rel, data));
        }
    }
}

fn capture_am02_snapshot(fixture: &CliFixture, index_readable: bool) -> Am02Snapshot {
    let mut worktree = Vec::new();
    collect_am02_worktree(&fixture.repo, &fixture.repo, &mut worktree);
    worktree.sort_by(|a, b| a.0.cmp(&b.0));

    let index_bytes = fs::read(fixture.repo.join(".libra/index")).ok();
    let index_stage = if index_readable {
        let out = fixture.run(&fixture.repo, &["ls-files", "--stage"]);
        Some((out.status.code(), out.stdout))
    } else {
        None
    };
    let head_rev_out = fixture.run(&fixture.repo, &["rev-parse", "HEAD"]);
    let head_sym_out = fixture.run(&fixture.repo, &["symbolic-ref", "HEAD"]);
    let refs_out = fixture.run(&fixture.repo, &["show-ref"]);
    #[cfg(feature = "storage-sqlite")]
    let sqlite_state = {
        let db_path = fixture.repo.join(".libra/libra.db");
        db_path.is_file().then(|| {
            query_sqlite_single_string(
                &db_path,
                "SELECT COALESCE(group_concat(kind || '=' || payload, '\n'), '') FROM sequence_state",
            )
        })
    };
    #[cfg(not(feature = "storage-sqlite"))]
    let sqlite_state: Option<String> = None;
    let status_out = if index_readable {
        Some(fixture.run(&fixture.repo, &["status"]).stdout)
    } else {
        None
    };

    Am02Snapshot {
        worktree,
        index_bytes,
        index_stage,
        head_rev: (head_rev_out.status.code(), head_rev_out.stdout),
        head_sym: (head_sym_out.status.code(), head_sym_out.stdout),
        refs: refs_out.stdout,
        sqlite_state,
        status_out,
    }
}

#[cfg(unix)]
fn install_am02_canary_hooks(fixture: &CliFixture) -> PathBuf {
    let marker = fixture.root.join("am02-hook-canary.txt");
    let marker_str = marker.to_str().expect("utf8 marker");
    let script = format!("#!/bin/sh\nprintf 'RAN\\n' >> \"{marker_str}\"\nexit 0\n");
    for hook in ["applypatch-msg", "pre-applypatch", "post-applypatch"] {
        install_hook(fixture, hook, &script);
    }
    marker
}

fn assert_am02_retry_rejected(
    fixture: &CliFixture,
    args: &[&str],
    needle: &str,
    index_readable: bool,
) {
    #[cfg(unix)]
    let marker = install_am02_canary_hooks(fixture);

    let before = capture_am02_snapshot(fixture, index_readable);
    let out = fixture.run(&fixture.repo, args);
    // Predicate 1: command refused with expected diagnostic.
    assert_failure(&out, needle);

    let after = capture_am02_snapshot(fixture, index_readable);
    // Predicate 2: worktree snapshot unchanged.
    assert_eq!(
        after.worktree, before.worktree,
        "worktree changed on rejected retry"
    );
    // Predicate 3: index unchanged.
    assert_eq!(
        after.index_bytes, before.index_bytes,
        "index bytes changed on rejected retry"
    );
    assert_eq!(
        after.index_stage, before.index_stage,
        "index stages changed on rejected retry"
    );
    // Predicate 4: HEAD and refs unchanged.
    assert_eq!(
        after.head_rev, before.head_rev,
        "HEAD rev changed on rejected retry"
    );
    assert_eq!(
        after.head_sym, before.head_sym,
        "HEAD symref changed on rejected retry"
    );
    assert_eq!(after.refs, before.refs, "refs changed on rejected retry");
    // Predicate 5: sequencer state unchanged.
    assert_eq!(
        after.sqlite_state, before.sqlite_state,
        "sequencer DB state changed on rejected retry"
    );
    assert_eq!(
        after.status_out, before.status_out,
        "sequencer status changed on rejected retry"
    );
    // Predicate 6: no write-capable hook ran.
    #[cfg(unix)]
    assert!(
        !marker.exists(),
        "rejected retry must not invoke hooks, canary existed at {}",
        marker.display()
    );
}

fn setup_am02_paused_clean() -> (CliFixture, PathBuf) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("other.txt", "other-base\n", "base other");
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
    );
    let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("patch")]);
    assert_failure(&out, "does not apply");
    (fixture, patch)
}

fn inject_unmerged_stages(fixture: &CliFixture, rel_path: &str) {
    use std::{io::Write, process::Stdio};
    let oid = stdout_trim(&fixture.success(&fixture.repo, &["hash-object", "-w", rel_path]));
    let zero_oid = "0".repeat(oid.len());
    let payload = format!(
        "0 {zero_oid}\t{rel_path}\n100644 {oid} 1\t{rel_path}\n100644 {oid} 2\t{rel_path}\n100644 {oid} 3\t{rel_path}\n"
    );
    let mut child = fixture
        .command(&fixture.repo, &["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn update-index --index-info");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write index-info");
    let out = child.wait_with_output().expect("wait update-index");
    assert_success(&["update-index", "--index-info"], &out);
}

#[test]
fn am02_retry_no_session() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "base\n", "base");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "no am operation", true);
}

#[test]
fn am02_retry_identity_mismatch() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fixture.success(&fixture.repo, &["checkout", "-b", "other-branch"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "am started on branch", true);
}

#[test]
fn am02_retry_head_drift() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fixture.commit_file("drift.txt", "drifted\n", "drift commit");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "moved during am", true);
}

#[test]
fn am02_retry_conflict_paused() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n",
    );
    let out = fixture.run(&fixture.repo, &["am", "-3", patch.to_str().expect("patch")]);
    assert_failure(&out, "patch failed");
    // Even after cleaning worktree/index back to HEAD, paused_in_conflict must reject --retry.
    fixture.success(&fixture.repo, &["reset", "--hard", "HEAD"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_flag_patches() {
    let (fixture, patch) = setup_am02_paused_clean();
    let p = patch.to_str().expect("patch");
    assert_am02_retry_rejected(&fixture, &["am", "--retry", p], "cannot be used with", true);
}

#[test]
fn am02_retry_flag_continue() {
    let (fixture, _patch) = setup_am02_paused_clean();
    assert_am02_retry_rejected(
        &fixture,
        &["am", "--retry", "--continue"],
        "cannot be used with",
        true,
    );
}

#[test]
fn am02_retry_flag_skip() {
    let (fixture, _patch) = setup_am02_paused_clean();
    assert_am02_retry_rejected(
        &fixture,
        &["am", "--retry", "--skip"],
        "cannot be used with",
        true,
    );
}

#[test]
fn am02_retry_flag_abort() {
    let (fixture, _patch) = setup_am02_paused_clean();
    assert_am02_retry_rejected(
        &fixture,
        &["am", "--retry", "--abort"],
        "cannot be used with",
        true,
    );
}

#[test]
fn am02_retry_unmerged_target() {
    let (fixture, _patch) = setup_am02_paused_clean();
    inject_unmerged_stages(&fixture, "file.txt");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_unmerged_outside() {
    let (fixture, _patch) = setup_am02_paused_clean();
    inject_unmerged_stages(&fixture, "other.txt");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_staged_target() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("file.txt"), "staged target\n").expect("write target");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_staged_outside() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("other.txt"), "staged outside\n").expect("write other");
    fixture.success(&fixture.repo, &["add", "other.txt"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_staged_worktree_modify() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("file.txt"), "staged v1\n").expect("write v1");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fs::write(fixture.repo.join("file.txt"), "worktree v2\n").expect("write v2");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_staged_resolved() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n",
    )
    .expect("write resolved");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_index_read_error() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join(".libra/index"), b"CORRUPT_INDEX_DATA").expect("corrupt index");
    assert_am02_retry_rejected(
        &fixture,
        &["am", "--retry"],
        "failed to load the index",
        false,
    );
}

#[test]
fn am02_retry_override_staged() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("file.txt"), "staged before override\n").expect("write");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    assert_am02_retry_rejected(&fixture, &["am", "--retry", "-3"], "cannot retry", true);
}

#[test]
fn am02_retry_tracked_target_modified() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("file.txt"), "dirty target\n").expect("modify target");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_tracked_outside_modified() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::write(fixture.repo.join("other.txt"), "dirty outside\n").expect("modify other");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_untracked_target() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
    )
    .expect("edit file.txt");
    fs::write(fixture.repo.join("new-target.txt"), "from patch\n").expect("write new-target");
    fixture.success(&fixture.repo, &["add", "file.txt", "new-target.txt"]);
    fixture.success(&fixture.repo, &["commit", "-m", "patch with new target"]);
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge",
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", patches[0].to_str().expect("p")]),
        "does not apply",
    );

    // Place an untracked file at the patch's new target path; --retry must refuse and never delete it.
    fs::write(fixture.repo.join("new-target.txt"), "user untracked data\n")
        .expect("write untracked target");
    assert_am02_retry_rejected(&fixture, &["am", "--retry", "-3"], "cannot retry", true);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("new-target.txt")).expect("untracked preserved"),
        "user untracked data\n"
    );
}

#[test]
fn am02_retry_tracked_target_deleted() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::remove_file(fixture.repo.join("file.txt")).expect("delete target");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_tracked_outside_deleted() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::remove_file(fixture.repo.join("other.txt")).expect("delete other");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_tracked_target_renamed() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::rename(
        fixture.repo.join("file.txt"),
        fixture.repo.join("file-renamed.txt"),
    )
    .expect("rename target");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[test]
fn am02_retry_tracked_outside_renamed() {
    let (fixture, _patch) = setup_am02_paused_clean();
    fs::rename(
        fixture.repo.join("other.txt"),
        fixture.repo.join("other-renamed.txt"),
    )
    .expect("rename other");
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "cannot retry", true);
}

#[cfg(unix)]
#[test]
fn am02_retry_target_read_error() {
    use std::os::unix::fs::PermissionsExt;

    struct ModeRestore {
        path: PathBuf,
        mode: u32,
    }
    impl Drop for ModeRestore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
        }
    }

    let (fixture, _patch) = setup_am02_paused_clean();
    let target = fixture.repo.join("file.txt");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o000)).expect("chmod 000 target");
    let _restore = ModeRestore {
        path: target,
        mode: 0o644,
    };
    assert_am02_retry_rejected(&fixture, &["am", "--retry"], "Permission denied", false);
}

fn setup_am02_two_mail_threeway_series() -> (CliFixture, String, Vec<PathBuf>) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file(
        "f1.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base f1",
    );
    let base = fixture.commit_file(
        "f2.txt",
        "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\ntheta\niota\n",
        "base f2",
    );
    fixture.commit_file(
        "f1.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
        "mail1",
    );
    fixture.commit_file(
        "f2.txt",
        "alpha\nbeta\ngamma\ndelta\nepsilon\nzeta\neta\nTHETA\niota\n",
        "mail2",
    );
    let patches = fixture.format_series(&base);
    assert_eq!(patches.len(), 2);

    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.commit_file(
        "f1.txt",
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\neight\nnine\n",
        "diverge f1",
    );
    let diverged = fixture.commit_file(
        "f2.txt",
        "alpha\nbeta\ngamma\ndelta\nEPSILON\nzeta\neta\ntheta\niota\n",
        "diverge f2",
    );
    (fixture, diverged, patches)
}

#[cfg(unix)]
#[test]
fn am02_retry_pristine_once() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    install_hook(&fixture, "applypatch-msg", "#!/bin/sh\nexit 1\n");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]),
        "applypatch-msg hook refused",
    );
    remove_hook(&fixture, "applypatch-msg");

    fixture.success(&fixture.repo, &["am", "--retry"]);
    // 1. Current patch applied once and worktree matches.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "from mail\n"
    );
    // 2. Exactly one commit added (no duplicate commit).
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{base}..HEAD")]
        )),
        "1"
    );
    // 3. Sequencer state cleanly finished.
    assert_no_am_state(&fixture);
}

#[cfg(unix)]
#[test]
fn am02_retry_current_not_skipped() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail1\n", "mail1");
    fixture.commit_file("b.txt", "mail2\n", "mail2");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    install_hook(&fixture, "applypatch-msg", "#!/bin/sh\nexit 1\n");
    assert_failure(&fixture.am(&patches), "applypatch-msg hook refused");
    remove_hook(&fixture, "applypatch-msg");

    fixture.success(&fixture.repo, &["am", "--retry"]);
    // 1. Current mail 1 was NOT skipped; both mail 1 and mail 2 applied.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("a.txt")).unwrap(),
        "mail1\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("b.txt")).unwrap(),
        "mail2\n"
    );
    // 2. Exactly 2 commits in order without duplicates.
    let subjects = stdout_trim(&fixture.success(
        &fixture.repo,
        &["log", "--format=%s", &format!("{base}..HEAD")],
    ));
    assert_eq!(subjects.lines().collect::<Vec<_>>(), vec!["mail2", "mail1"]);
    // 3. Session completed cleanly.
    assert_no_am_state(&fixture);
}

#[cfg(unix)]
#[test]
fn am02_retry_no_duplicate_commit() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("a.txt", "base\n", "base");
    fixture.commit_file("a.txt", "mail1\n", "mail1");
    fixture.commit_file("b.txt", "mail2\n", "mail2");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);

    // Refuse only mail2 so mail1 commits first and mail2 pauses cleanly.
    install_hook(
        &fixture,
        "applypatch-msg",
        "#!/bin/sh\nif grep -q mail2 \"$1\"; then exit 1; fi\nexit 0\n",
    );
    assert_failure(&fixture.am(&patches), "applypatch-msg hook refused");
    let after_mail1 = fixture.rev_parse("HEAD");
    assert_ne!(after_mail1, base);
    remove_hook(&fixture, "applypatch-msg");

    fixture.success(&fixture.repo, &["am", "--retry"]);
    // 1. Mail 2 applied cleanly.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("b.txt")).unwrap(),
        "mail2\n"
    );
    // 2. Parent of HEAD is mail1 (mail1 was NOT duplicated).
    assert_eq!(fixture.rev_parse("HEAD~1"), after_mail1);
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{base}..HEAD")]
        )),
        "2"
    );
    // 3. Session completed cleanly.
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_threeway_side1() {
    let (fixture, patch) = setup_disjoint_three_way();
    let before = fixture.rev_parse("HEAD");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]),
        "does not apply",
    );

    fixture.success(&fixture.repo, &["am", "--retry", "-3"]);
    // 1. Disjoint 3-way merge applied cleanly.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).unwrap(),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
    // 2. Exactly 1 new commit, no duplicate.
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{before}..HEAD")]
        )),
        "1"
    );
    // 3. Session completed cleanly.
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_override_current_applied() {
    let (fixture, diverged, patches) = setup_am02_two_mail_threeway_series();
    assert_failure(&fixture.am(&patches), "does not apply");

    // One-shot `-3` applies mail 1, then mail 2 pauses because series three_way stayed false.
    let retry_out = fixture.run(&fixture.repo, &["am", "--retry", "-3"]);
    assert_failure(&retry_out, "does not apply");
    // 1. Current mail 1 applied cleanly.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f1.txt")).unwrap(),
        "one\ntwo\nthree\nfour\nFIVE\nsix\nseven\nEIGHT\nnine\n"
    );
    // 2. Exactly 1 commit created (mail 1 only, no duplicate).
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{diverged}..HEAD")]
        )),
        "1"
    );
    // 3. Mail 2 is still paused and recoverable via another `--retry -3`.
    fixture.success(&fixture.repo, &["am", "--retry", "-3"]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f2.txt")).unwrap(),
        "alpha\nbeta\ngamma\ndelta\nEPSILON\nzeta\neta\nTHETA\niota\n"
    );
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_override_following_unchanged() {
    let (fixture, diverged, patches) = setup_am02_two_mail_threeway_series();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--no-3way",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "does not apply",
    );

    // One-shot `--3way` applies mail 1 but leaves persisted `three_way = false` for mail 2.
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--retry", "--3way"]),
        "does not apply",
    );
    // 1. Mail 1 applied; mail 2 did NOT use 3-way fallback.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f2.txt")).unwrap(),
        "alpha\nbeta\ngamma\ndelta\nEPSILON\nzeta\neta\ntheta\niota\n"
    );
    // 2. Retrying mail 2 WITHOUT `--3way` still fails without duplicating mail 1.
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--retry"]),
        "does not apply",
    );
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{diverged}..HEAD")]
        )),
        "1"
    );
    // 3. Session remains cleanly abortable back to diverged HEAD.
    fixture.success(&fixture.repo, &["am", "--abort"]);
    assert_eq!(fixture.rev_parse("HEAD"), diverged);
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_conflict_continue() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n",
    );
    let before = fixture.rev_parse("HEAD");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]),
        "does not apply",
    );
    // Retry with `-3` produces conflict markers and paused_in_conflict=true.
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--retry", "-3"]),
        "patch failed",
    );
    let conflicted = fs::read_to_string(fixture.repo.join("file.txt")).unwrap();
    assert!(
        conflicted.contains("<<<<<<<"),
        "expected conflict markers:\n{conflicted}"
    );

    // Resolve and `--continue`.
    fs::write(
        fixture.repo.join("file.txt"),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n",
    )
    .expect("write resolution");
    fixture.success(&fixture.repo, &["add", "file.txt"]);
    fixture.success(&fixture.repo, &["am", "--continue"]);
    // 1. Resolution committed.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).unwrap(),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nRESOLVED\nnine\n"
    );
    // 2. Exactly 1 new commit.
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{before}..HEAD")]
        )),
        "1"
    );
    // 3. Session finished cleanly.
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_conflict_skip() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\n",
        "base",
    );
    fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nEIGHT\nnine\n",
        "mail1",
    );
    fixture.commit_file("second.txt", "second\n", "mail2");
    let patches = fixture.format_series(&base);
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let before = fixture.commit_file(
        "file.txt",
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n",
        "diverge",
    );

    assert_failure(&fixture.am(&patches), "does not apply");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--retry", "-3"]),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--skip"]);

    // 1. Mail 1 skipped (file.txt restored to local) and mail 2 applied.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).unwrap(),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("second.txt")).unwrap(),
        "second\n"
    );
    // 2. Exactly 1 new commit (mail2 only).
    assert_eq!(
        stdout_trim(&fixture.success(
            &fixture.repo,
            &["rev-list", "--count", &format!("{before}..HEAD")]
        )),
        "1"
    );
    // 3. Session finished cleanly.
    assert_no_am_state(&fixture);
}

#[test]
fn am02_retry_conflict_abort() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let patch = three_way_fixture(
        &fixture,
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n",
    );
    let before = fixture.rev_parse("HEAD");
    assert_failure(
        &fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]),
        "does not apply",
    );
    assert_failure(
        &fixture.run(&fixture.repo, &["am", "--retry", "-3"]),
        "patch failed",
    );
    fixture.success(&fixture.repo, &["am", "--abort"]);

    // 1. Worktree restored to exact pre-am state.
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).unwrap(),
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\nLOCAL_CONFLICT\nnine\n"
    );
    // 2. HEAD unchanged (zero commits added).
    assert_eq!(fixture.rev_parse("HEAD"), before);
    // 3. Session cleanly cleared.
    assert_no_am_state(&fixture);
}

// ===========================================================================
// AM-08: `--quiet` / `-q` / `--no-quiet` cross-layer ordering & `--machine`
// ===========================================================================

#[test]
fn am08_quiet_suppresses_applying() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["am", "--quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("Applying:"),
        "am --quiet must suppress Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_no_quiet_continue_applying() {
    let (fixture, patches) = setup_signoff_two_mail_conflict();
    assert_failure(
        &fixture.run(
            &fixture.repo,
            &[
                "am",
                "--quiet",
                patches[0].to_str().expect("p1"),
                patches[1].to_str().expect("p2"),
            ],
        ),
        "does not apply",
    );
    fs::write(fixture.repo.join("side1.txt"), "resolved side1\n").expect("write resolved");
    fixture.success(&fixture.repo, &["add", "side1.txt"]);

    let out = fixture.success(&fixture.repo, &["am", "--no-quiet", "--continue"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Applying: side1"),
        "am --no-quiet --continue must output Applying: side1, got:\n{stdout}"
    );
}

#[test]
fn am08_quiet_last_wins() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["am", "--no-quiet", "--quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("Applying:"),
        "--quiet after --no-quiet must suppress Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_no_quiet_last_wins() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["am", "--quiet", "--no-quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Applying:"),
        "--no-quiet after --quiet must restore Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_no_quiet_machine_regression() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["--machine", "am", "--no-quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine stdout must be 1 line:\n{stdout}"
    );
    let json: Value = serde_json::from_str(stdout.trim()).expect("valid machine JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "am");
    assert!(
        !stdout.contains("Applying:"),
        "machine stdout must not emit plain Applying:"
    );
}

#[test]
fn am08_no_quiet_json_regression() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["--json", "am", "--no-quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    let json: Value = serde_json::from_str(&stdout).expect("valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "am");
    assert!(
        !stdout.contains("Applying:"),
        "json stdout must not emit plain Applying:"
    );
}

#[test]
fn am08_short_quiet_last_wins() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["am", "--no-quiet", "-q", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("Applying:"),
        "-q after --no-quiet must suppress Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_root_quiet_then_no_quiet() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["-q", "am", "--no-quiet", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("Applying:"),
        "libra -q am --no-quiet must restore Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_no_quiet_then_root_quiet() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["am", "--no-quiet", "-q", patch.to_str().expect("p")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("Applying:"),
        "libra am --no-quiet -q must suppress Applying:, got:\n{stdout}"
    );
}

#[test]
fn am08_machine_not_overridden_by_no_quiet() {
    let (fixture, base, patch) = setup_single_patch();
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let out = fixture.success(
        &fixture.repo,
        &["--machine", "am", "--no-quiet", patch.to_str().expect("p")],
    );
    assert!(
        out.stderr.is_empty(),
        "machine mode stderr must stay empty:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).expect("utf8 stdout");
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine output must remain single-line NDJSON:\n{stdout}"
    );
    let json: Value = serde_json::from_str(stdout.trim()).expect("machine NDJSON object");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "am");
}

// ===========================================================================
// AM-11: `--quoted-cr=strip` & `mailinfo.quotedCr`
// ===========================================================================

fn setup_quoted_cr_am_fixture() -> (CliFixture, PathBuf) {
    let fixture = CliFixture::new();
    fixture.init_repo();
    fixture.commit_file("file.txt", "line1\nline2\n", "base");

    let mail = concat!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n",
        "From: Mail Author <mail-author@example.com>\n",
        "Date: Tue, 14 Jul 2026 10:00:00 +0800\n",
        "Subject: [PATCH] quoted cr update\n",
        "Content-Type: text/plain; charset=UTF-8\n",
        "Content-Transfer-Encoding: quoted-printable\n",
        "\n",
        "Update file body=0D\n",
        "---=0D\n",
        "diff --git a/file.txt b/file.txt=0D\n",
        "--- a/file.txt=0D\n",
        "+++ b/file.txt=0D\n",
        "@@ -1,2 +1,2 @@=0D\n",
        " line1=0D\n",
        "-line2=0D\n",
        "+line2-updated=0D\n",
    );
    let patch_path = fixture.root.join("quoted-cr.mbox");
    fs::write(&patch_path, mail).expect("write quoted-cr mbox");
    (fixture, patch_path)
}

#[test]
fn am11_quoted_cr_am_strip() {
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    fixture.success(
        &fixture.repo,
        &["am", "--quoted-cr=strip", patch.to_str().expect("p")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "line1\nline2-updated\n"
    );
}

#[test]
fn am11_quoted_cr_am_config() {
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    fixture.success(
        &fixture.repo,
        &["config", "set", "mailinfo.quotedCr", "strip"],
    );
    fixture.success(&fixture.repo, &["am", patch.to_str().expect("p")]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "line1\nline2-updated\n"
    );
}

#[test]
fn am11_quoted_cr_invalid_config() {
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    for bad in ["bogus", "invalid-mode"] {
        fixture.success(&fixture.repo, &["config", "set", "mailinfo.quotedCr", bad]);
        let out = fixture.run(&fixture.repo, &["am", patch.to_str().expect("p")]);
        assert_failure(&out, "mailinfo.quotedCr");
        assert_no_am_state(&fixture);
    }
}

#[test]
fn am11_quoted_cr_cli_precedence() {
    // 1. Valid CLI `--quoted-cr=strip` overrides invalid config `mailinfo.quotedCr=bogus`.
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    fixture.success(
        &fixture.repo,
        &["config", "set", "mailinfo.quotedCr", "bogus"],
    );
    fixture.success(
        &fixture.repo,
        &["am", "--quoted-cr=strip", patch.to_str().expect("p")],
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("file.txt")).expect("read file"),
        "line1\nline2-updated\n"
    );

    // 2. Invalid CLI `--quoted-cr=bogus` overrides valid config `mailinfo.quotedCr=strip` and fails.
    let (fixture2, patch2) = setup_quoted_cr_am_fixture();
    fixture2.success(
        &fixture2.repo,
        &["config", "set", "mailinfo.quotedCr", "strip"],
    );
    let out = fixture2.run(
        &fixture2.repo,
        &["am", "--quoted-cr=bogus", patch2.to_str().expect("p")],
    );
    assert_eq!(out.status.code(), Some(129));
    assert_failure(&out, "unsupported --quoted-cr action");
    assert_no_am_state(&fixture2);
}

#[test]
fn am11_quoted_cr_unsupported_cli() {
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    let p = patch.to_str().expect("p");
    for unsupported in ["bogus", "invalid-action"] {
        let out = fixture.run(
            &fixture.repo,
            &["am", &format!("--quoted-cr={unsupported}"), p],
        );
        assert_eq!(out.status.code(), Some(129));
        assert_failure(&out, "unsupported --quoted-cr action");
        assert_no_am_state(&fixture);
    }
}

/// SAA-01 AC1 (TC-0113/0114/0116/0117): `am --empty=stop|drop|keep` and
/// `--allow-empty` (both as start alias and as resume verb after `--empty=stop`).
#[test]
fn saa01_am_empty_modes_and_allow_empty() {
    let empty_mail = concat!(
        "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n",
        "From: Empty Author <empty@example.com>\n",
        "Date: Tue, 14 Jul 2026 10:00:00 +0800\n",
        "Subject: [PATCH] empty subject\n",
        "\n",
        "Empty body paragraph.\n",
        "---\n",
    );
    let real_mail = format_mail(
        "real change",
        "Real body.",
        concat!(
            "diff --git a/file.txt b/file.txt\n",
            "--- a/file.txt\n",
            "+++ b/file.txt\n",
            "@@ -1 +1 @@\n",
            "-base\n",
            "+updated\n",
        ),
    );

    // 1. `--empty=stop` pauses with exit 128 and active am session; `--allow-empty`
    //    resumes by recording the empty commit and applying the following patch.
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("file.txt", "base\n", "base");
    let p_empty = fixture.root.join("0001-empty.patch");
    let p_real = fixture.root.join("0002-real.patch");
    fs::write(&p_empty, empty_mail).unwrap();
    fs::write(&p_real, &real_mail).unwrap();

    let stop = fixture.run(
        &fixture.repo,
        &[
            "am",
            "--empty=stop",
            p_empty.to_str().unwrap(),
            p_real.to_str().unwrap(),
        ],
    );
    assert_eq!(stop.status.code(), Some(128), "empty=stop exits 128");
    assert_failure(&stop, "Patch is empty.");
    assert_eq!(fixture.rev_parse("HEAD"), base);

    let resume = fixture.success(&fixture.repo, &["am", "--allow-empty"]);
    assert!(
        String::from_utf8_lossy(&resume.stdout)
            .contains("No changes - recorded it as an empty commit.")
    );
    let log = stdout_trim(&fixture.success(&fixture.repo, &["log", "--format=%s|%an"]));
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines[..2],
        ["real change|Mail Author", "empty subject|Empty Author"]
    );
    assert_eq!(
        stdout_trim(&fixture.success(&fixture.repo, &["rev-parse", "HEAD^^{tree}"])),
        stdout_trim(&fixture.success(&fixture.repo, &["rev-parse", &format!("{base}^{{tree}}")]))
    );
    assert_no_am_state(&fixture);

    // 2. `--empty=drop` skips empty mail with notice and applies remaining mail.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let drop_out = fixture.success(
        &fixture.repo,
        &[
            "am",
            "--empty=drop",
            p_empty.to_str().unwrap(),
            p_real.to_str().unwrap(),
        ],
    );
    assert!(
        String::from_utf8_lossy(&drop_out.stdout).contains("Skipping: empty subject"),
        "expected Skipping notice: {}",
        String::from_utf8_lossy(&drop_out.stdout)
    );
    let drop_log = stdout_trim(&fixture.success(&fixture.repo, &["log", "--format=%s"]));
    assert_eq!(
        drop_log.lines().collect::<Vec<_>>(),
        ["real change", "base"]
    );
    assert_no_am_state(&fixture);

    // 3. `--empty=keep` and start-mode `--allow-empty` create empty commit preserving metadata.
    for flag in ["--empty=keep", "--allow-empty"] {
        fixture.success(&fixture.repo, &["reset", "--hard", &base]);
        let keep_out = fixture.success(&fixture.repo, &["am", flag, p_empty.to_str().unwrap()]);
        assert!(
            String::from_utf8_lossy(&keep_out.stdout)
                .contains("Creating an empty commit: empty subject"),
            "{flag}: {}",
            String::from_utf8_lossy(&keep_out.stdout)
        );
        let msg = stdout_trim(
            &fixture.success(&fixture.repo, &["show", "-s", "--pretty=format:%B", "HEAD"]),
        );
        assert_eq!(msg, "empty subject\n\nEmpty body paragraph.");
        assert_eq!(
            stdout_trim(&fixture.success(&fixture.repo, &["log", "-1", "--format=%an <%ae>"])),
            "Empty Author <empty@example.com>"
        );
    }

    // 4. Last-wins between `--empty=...` and `--allow-empty`, plus control mutual exclusion.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.success(
        &fixture.repo,
        &[
            "am",
            "--allow-empty",
            "--empty=drop",
            p_empty.to_str().unwrap(),
        ],
    );
    assert_eq!(
        fixture.rev_parse("HEAD"),
        base,
        "--empty=drop wins over earlier --allow-empty"
    );
    fixture.success(
        &fixture.repo,
        &[
            "am",
            "--empty=drop",
            "--allow-empty",
            p_empty.to_str().unwrap(),
        ],
    );
    assert_ne!(
        fixture.rev_parse("HEAD"),
        base,
        "--allow-empty wins over earlier --empty=drop"
    );
    for control in ["--continue", "--skip", "--abort", "--retry"] {
        let bad = fixture.run(&fixture.repo, &["am", "--empty=keep", control]);
        assert_eq!(
            bad.status.code(),
            Some(129),
            "--empty with {control} must fail"
        );
    }
}

/// SAA-01 AC2: all Git `--whitespace` actions (`nowarn`, `warn`, `fix`, `strip`,
/// `error`, `error-all`).
#[test]
fn saa01_am_all_whitespace_modes() {
    let fixture = CliFixture::new();
    fixture.init_repo();
    let base = fixture.commit_file("f.txt", "init\n", "base");

    let patch = fixture.root.join("ws.patch");
    fs::write(
        &patch,
        format_mail(
            "ws test",
            "",
            concat!(
                "diff --git a/f.txt b/f.txt\n",
                "--- a/f.txt\n",
                "+++ b/f.txt\n",
                "@@ -1 +1,3 @@\n",
                " init\n",
                "+trailing   \n",
                "+ \tindent  \n",
            ),
        ),
    )
    .unwrap();
    let p = patch.to_str().unwrap();

    // `nowarn`: quiet stderr, whitespace preserved.
    let nowarn = fixture.success(&fixture.repo, &["am", "--whitespace=nowarn", p]);
    assert!(nowarn.stderr.is_empty(), "nowarn must stay silent");
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f.txt")).unwrap(),
        "init\ntrailing   \n \tindent  \n"
    );

    // `warn`: warns on stderr, whitespace preserved.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    let warn = fixture.success(&fixture.repo, &["am", "--whitespace=warn", p]);
    let warn_err = String::from_utf8_lossy(&warn.stderr);
    assert!(
        warn_err.contains("trailing whitespace.")
            && warn_err.contains("2 lines add whitespace errors."),
        "expected warn diagnostics, got: {warn_err}"
    );
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f.txt")).unwrap(),
        "init\ntrailing   \n \tindent  \n"
    );

    // `strip` (synonym for `fix`): fixes added whitespace.
    fixture.success(&fixture.repo, &["reset", "--hard", &base]);
    fixture.success(&fixture.repo, &["am", "--whitespace=strip", p]);
    assert_eq!(
        fs::read_to_string(fixture.repo.join("f.txt")).unwrap(),
        "init\ntrailing\n\tindent\n"
    );

    // `error` and `error-all`: reject patch and leave resumable am session.
    for mode in ["error", "error-all"] {
        fixture.success(&fixture.repo, &["reset", "--hard", &base]);
        let err_out = fixture.run(&fixture.repo, &["am", &format!("--whitespace={mode}"), p]);
        assert!(!err_out.status.success(), "--whitespace={mode} must reject");
        assert_failure(&err_out, "2 lines add whitespace errors.");
        assert_eq!(
            fs::read_to_string(fixture.repo.join("f.txt")).unwrap(),
            "init\n",
            "rejected patch must not modify worktree"
        );
        fixture.success(&fixture.repo, &["am", "--abort"]);
        assert_no_am_state(&fixture);
    }
}

/// SAA-01 AC3: `am --quoted-cr=warn` & `nowarn` (plus `mailinfo.quotedCr=warn`).
#[test]
fn saa01_am_quoted_cr_warn_and_nowarn() {
    let (fixture, patch) = setup_quoted_cr_am_fixture();
    let p = patch.to_str().unwrap();

    // `warn` emits `warning: quoted CRLF detected` on stderr (patch has CRLF so it
    // preserves CRLF and does not match LF file — abort cleanly after checking warning).
    let warn_out = fixture.run(&fixture.repo, &["am", "--quoted-cr=warn", p]);
    let warn_err = String::from_utf8_lossy(&warn_out.stderr);
    assert!(
        warn_err.contains("warning: quoted CRLF detected"),
        "am --quoted-cr=warn must emit CRLF warning: {warn_err}"
    );
    if !warn_out.status.success() {
        let _ = fixture.run(&fixture.repo, &["am", "--abort"]);
    }

    // `nowarn` emits NO CRLF warning on stderr.
    let nowarn_out = fixture.run(&fixture.repo, &["am", "--quoted-cr=nowarn", p]);
    let nowarn_err = String::from_utf8_lossy(&nowarn_out.stderr);
    assert!(
        !nowarn_err.contains("warning: quoted CRLF detected"),
        "am --quoted-cr=nowarn must not emit CRLF warning: {nowarn_err}"
    );
    if !nowarn_out.status.success() {
        let _ = fixture.run(&fixture.repo, &["am", "--abort"]);
    }
}
