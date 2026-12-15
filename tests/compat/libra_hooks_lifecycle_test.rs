//! Sandboxed `.libra/hooks` lifecycle contract for plan-20260708 P1-10.

#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::{TempDir, tempdir};

struct Fixture {
    _temp: TempDir,
    root: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempdir().expect("create hook fixture");
        let root = temp.path().to_path_buf();
        let home = root.join("home");
        fs::create_dir_all(&home).expect("create isolated home");
        Self {
            _temp: temp,
            root,
            home,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("LIBRA_CONFIG_GLOBAL_DB", self.home.join(".libra/config.db"))
            .env("LIBRA_TEST", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        if let Some(profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            command.env("LLVM_PROFILE_FILE", profile_file);
        }
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().expect("spawn libra")
    }

    fn run_with_env(&self, cwd: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut command = self.command(cwd, args);
        for (key, value) in env {
            command.env(key, value);
        }
        command.output().expect("spawn libra")
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "{} failed\nstdout:\n{}\nstderr:\n{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn init_repo(&self, name: &str) -> PathBuf {
        let repo = self.root.join(name);
        fs::create_dir_all(&repo).expect("create repository");
        let repo_text = repo.to_str().expect("utf8 repository path");
        self.success(&self.root, &["init", repo_text]);
        self.success(&repo, &["config", "set", "user.name", "Hook Test"]);
        self.success(&repo, &["config", "set", "user.email", "hooks@example.com"]);
        repo
    }

    fn stage(&self, repo: &Path, path: &str, contents: &str) {
        fs::write(repo.join(path), contents).expect("write staged fixture");
        self.success(repo, &["add", path]);
    }

    fn oid(&self, repo: &Path, revision: &str) -> String {
        String::from_utf8(self.success(repo, &["rev-parse", revision]).stdout)
            .expect("revision output is utf8")
            .trim()
            .to_string()
    }
}

fn write_hook(repo: &Path, name: &str, body: &str) -> PathBuf {
    let path = repo.join(".libra/hooks").join(name);
    fs::write(&path, body).expect("write repository hook");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("make repository hook executable");
    path
}

#[test]
fn commit_hooks_run_in_order_modify_the_message_and_honor_escape_valves() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("commit-lifecycle");
    fixture.stage(&repo, "one.txt", "one\n");

    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\nprintf 'pre-commit\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );
    write_hook(
        &repo,
        "prepare-commit-msg",
        "#!/bin/sh\nprintf 'prepare:%s:%s:%s\\n' \"$1\" \"$2\" \"$3\" >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf '\\nPrepared-by: prepare-commit-msg\\n' >> \"$1\"\n",
    );
    write_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\nprintf 'commit-msg:%s\\n' \"$1\" >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf '\\nHooked-by: commit-msg\\n' >> \"$1\"\n",
    );
    write_hook(
        &repo,
        "post-commit",
        "#!/bin/sh\nprintf 'post-commit\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );

    fixture.success(&repo, &["commit", "--no-gpg-sign", "-m", "subject"]);
    // Message-editing hooks receive a private staged copy outside `.libra/`
    // whose basename is `COMMIT_EDITMSG`, allowing atomic `mv "$1.tmp" "$1"`
    // rewrites without exposing `.libra/` for writes.
    let hook_log = fs::read_to_string(repo.join("hook.log")).expect("read hook order");
    let lines: Vec<&str> = hook_log.lines().collect();
    assert_eq!(lines.len(), 4, "unexpected hook log: {hook_log}");
    assert_eq!(lines[0], "pre-commit");
    assert!(
        lines[1].starts_with("prepare:") && lines[1].ends_with("/COMMIT_EDITMSG:message:"),
        "unexpected prepare-commit-msg line: {}",
        lines[1]
    );
    assert!(
        lines[2].starts_with("commit-msg:") && lines[2].ends_with("/COMMIT_EDITMSG"),
        "unexpected commit-msg line: {}",
        lines[2]
    );
    assert_eq!(lines[3], "post-commit");
    let message = String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%B"]).stdout)
        .expect("commit message is utf8");
    assert!(
        message.contains("Prepared-by: prepare-commit-msg"),
        "{message}"
    );
    assert!(message.contains("Hooked-by: commit-msg"), "{message}");

    fixture.stage(&repo, "two.txt", "two\n");
    write_hook(&repo, "commit-msg", "#!/bin/sh\nexit 43\n");
    let head_before_block = fixture.oid(&repo, "HEAD");
    let blocked = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "blocked"]);
    assert!(!blocked.status.success());
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before_block);
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("commit-msg hook failed"),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let before_no_verify = fs::read_to_string(repo.join("hook.log")).expect("read hook log");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "no hooks"],
    );
    let after_no_verify =
        fs::read_to_string(repo.join("hook.log")).expect("read no-verify hook log");
    let no_verify_delta = after_no_verify
        .strip_prefix(&before_no_verify)
        .expect("hook log only appends");
    let no_verify_lines: Vec<&str> = no_verify_delta.lines().collect();
    assert_eq!(
        no_verify_lines.len(),
        2,
        "--no-verify must skip pre-commit and commit-msg while still running prepare-commit-msg and post-commit: {no_verify_delta}"
    );
    assert!(
        no_verify_lines[0].starts_with("prepare:")
            && no_verify_lines[0].ends_with("/COMMIT_EDITMSG:message:"),
        "expected prepare-commit-msg under --no-verify: {no_verify_delta}"
    );
    assert_eq!(no_verify_lines[1], "post-commit");

    // `LIBRA_NO_HOOKS=1` remains the full zero-hook escape valve.
    fixture.stage(&repo, "no-hooks.txt", "zero\n");
    let before_env_disable = fs::read_to_string(repo.join("hook.log")).expect("read hook log");
    let no_hooks_out = fixture.run_with_env(
        &repo,
        &["commit", "--no-gpg-sign", "-m", "zero hooks"],
        &[("LIBRA_NO_HOOKS", "1")],
    );
    assert!(
        no_hooks_out.status.success(),
        "LIBRA_NO_HOOKS=1 must bypass all hooks: {}",
        String::from_utf8_lossy(&no_hooks_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read LIBRA_NO_HOOKS hook log"),
        before_env_disable,
        "LIBRA_NO_HOOKS=1 must not run any repository hook"
    );

    write_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\nprintf 'commit-msg:%s\\n' \"$1\" >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf '\\nHooked-by: commit-msg\\n' >> \"$1\"\n",
    );
    fixture.stage(&repo, "three.txt", "three\n");
    let before_disable_pre = fs::read_to_string(repo.join("hook.log")).expect("read hook log");
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--disable-pre",
            "-m",
            "skip pre only",
        ],
    );
    let after_disable_pre =
        fs::read_to_string(repo.join("hook.log")).expect("read disable-pre hook log");
    let disable_pre_delta = after_disable_pre
        .strip_prefix(&before_disable_pre)
        .expect("hook log only appends");
    let disable_pre_lines: Vec<&str> = disable_pre_delta.lines().collect();
    assert_eq!(
        disable_pre_lines.len(),
        3,
        "--disable-pre must skip only pre-commit: {disable_pre_delta}"
    );
    assert!(
        disable_pre_lines[0].starts_with("prepare:")
            && disable_pre_lines[0].ends_with("/COMMIT_EDITMSG:message:"),
        "--disable-pre must still run prepare-commit-msg: {disable_pre_delta}"
    );
    assert!(
        disable_pre_lines[1].starts_with("commit-msg:")
            && disable_pre_lines[1].ends_with("/COMMIT_EDITMSG"),
        "--disable-pre must still run commit-msg: {disable_pre_delta}"
    );
    assert_eq!(disable_pre_lines[2], "post-commit");
}

#[test]
fn amend_post_rewrite_receives_stdin_and_failure_is_advisory() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("post-rewrite");
    fixture.stage(&repo, "base.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );
    let old = fixture.oid(&repo, "HEAD");

    write_hook(
        &repo,
        "post-rewrite",
        "#!/bin/sh\nread -r old new\nprintf 'rewrite:%s:%s:%s\\n' \"$1\" \"$old\" \"$new\" >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf 'rewrite-stderr\\n' >&2\nexit 17\n",
    );
    write_hook(
        &repo,
        "post-commit",
        "#!/bin/sh\nprintf 'post-commit\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );

    let amended = fixture.run(
        &repo,
        &[
            "commit",
            "--amend",
            "--no-edit",
            "--allow-empty",
            "--no-gpg-sign",
        ],
    );
    assert!(
        amended.status.success(),
        "advisory hook failure must not roll back the amended commit: {}",
        String::from_utf8_lossy(&amended.stderr)
    );
    let new = fixture.oid(&repo, "HEAD");
    assert_ne!(new, old);
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read rewrite log"),
        format!("post-commit\nrewrite:amend:{old}:{new}\n")
    );
    let stderr = String::from_utf8_lossy(&amended.stderr);
    assert!(stderr.contains("rewrite-stderr"), "{stderr}");
    assert!(stderr.contains("post-rewrite hook"), "{stderr}");
    assert!(stderr.contains("code 17"), "{stderr}");

    let before_warning_exit = fixture.oid(&repo, "HEAD");
    let warning_exit = fixture.run(
        &repo,
        &[
            "--exit-code-on-warning",
            "commit",
            "--amend",
            "--no-edit",
            "--allow-empty",
            "--no-gpg-sign",
        ],
    );
    assert_eq!(
        warning_exit.status.code(),
        Some(9),
        "advisory hook warning must honor the global warning-exit contract"
    );
    assert_ne!(
        fixture.oid(&repo, "HEAD"),
        before_warning_exit,
        "warning exit 9 must not imply the completed amend was rolled back"
    );
}

#[test]
fn hooks_fail_closed_on_unsafe_files_and_cannot_escape_or_rewrite_metadata() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("hook-safety");
    fixture.stage(&repo, "base.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );

    fixture.stage(&repo, "blocked.txt", "blocked\n");
    let canonical = repo.join(".libra/hooks/pre-commit");
    fs::write(&canonical, "#!/bin/sh\nexit 0\n").expect("write non-executable canonical hook");
    fs::set_permissions(&canonical, fs::Permissions::from_mode(0o644))
        .expect("keep canonical hook non-executable");
    write_hook(
        &repo,
        "pre-commit.sh",
        "#!/bin/sh\ntouch \"$LIBRA_WORK_TREE/legacy-ran\"\n",
    );
    let before = fixture.oid(&repo, "HEAD");
    let rejected = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "blocked"]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("not executable"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), before);
    assert!(!repo.join("legacy-ran").exists());

    fs::remove_file(&canonical).expect("remove non-executable canonical hook");
    fs::remove_file(repo.join(".libra/hooks/pre-commit.sh")).expect("remove legacy hook");
    // Keep the environment-allowlist probe platform-neutral: the escape-write
    // outcome differs between bubblewrap (contained-and-discarded) and
    // seatbelt (EPERM -> hook fails), so it lives in the platform-gated
    // `hooks_sandbox_escape_*` tests below instead.
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\ntest -z \"${LIBRA_HOOK_SECRET_TEST+x}\" || exit 41\ntest -n \"$PATH\" || exit 42\ntouch \"$LIBRA_WORK_TREE/inside\"\n",
    );
    let sandboxed = fixture
        .command(&repo, &["commit", "--no-gpg-sign", "-m", "sandboxed"])
        .env("LIBRA_HOOK_SECRET_TEST", "must-not-reach-repository-code")
        .output()
        .expect("run commit with a secret-bearing caller environment");
    assert!(
        sandboxed.status.success(),
        "hook must receive the safe environment allowlist but not caller secrets: {}",
        String::from_utf8_lossy(&sandboxed.stderr)
    );
    assert!(repo.join("inside").exists());
    for absent_metadata in [".git", ".codex", ".agents"] {
        assert!(
            !repo.join(absent_metadata).exists(),
            "sandbox mount setup must not create absent {absent_metadata} metadata"
        );
    }

    fixture.stage(&repo, "metadata.txt", "metadata\n");
    let index = repo.join(".libra/index");
    let index_before = fs::read(&index).expect("read index before metadata attack");
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\nprintf 'corrupt' > \"$LIBRA_DIR/index\"\n",
    );
    let head_before = fixture.oid(&repo, "HEAD");
    let rejected = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "metadata attack"]);
    assert!(!rejected.status.success());
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before);
    assert_eq!(
        fs::read(&index).expect("read protected index"),
        index_before
    );

    fs::remove_file(repo.join(".libra/hooks/pre-commit")).expect("remove metadata hook");
    let target = fixture.root.join("symlink-target");
    fs::write(&target, "#!/bin/sh\nexit 0\n").expect("write symlink hook target");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
        .expect("make symlink target executable");
    symlink(&target, repo.join(".libra/hooks/pre-commit")).expect("create symlink hook");
    let rejected = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "symlink attack"]);
    assert!(!rejected.status.success());
    assert!(
        String::from_utf8_lossy(&rejected.stderr).contains("must be a regular file"),
        "{}",
        String::from_utf8_lossy(&rejected.stderr)
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before);
}

/// Shared setup for the platform-gated escape tests: a staged repo whose
/// pre-commit hook tries to write outside the worktree.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn setup_escape_attempt(fixture: &Fixture, name: &str) -> (PathBuf, String) {
    let repo = fixture.init_repo(name);
    fixture.stage(&repo, "base.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\ntouch \"$LIBRA_WORK_TREE/../outside\"\n",
    );
    let head_before = fixture.oid(&repo, "HEAD");
    (repo, head_before)
}

/// Linux/bubblewrap: the worktree's parent directory exists only as
/// sandbox-private mount scaffolding, so the escape write is contained
/// inside the namespace and discarded — the hook succeeds while the host
/// stays untouched. When the system sandbox cannot start (restricted
/// containers), required enforcement fails the hook closed instead. Both
/// outcomes satisfy the security invariant.
#[test]
#[cfg(target_os = "linux")]
fn hooks_sandbox_escape_write_is_contained_or_fails_closed() {
    let fixture = Fixture::new();
    let (repo, head_before) = setup_escape_attempt(&fixture, "hook-escape-linux");

    let outcome = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "escape"]);
    assert!(
        !fixture.root.join("outside").exists(),
        "the hook sandbox must not mutate the host outside its worktree"
    );
    if !outcome.status.success() {
        assert_eq!(
            fixture.oid(&repo, "HEAD"),
            head_before,
            "a blocked hook must not let the commit through"
        );
    }
}

/// macOS/seatbelt: the escape write is denied with EPERM, so the hook exits
/// non-zero and the commit is rejected fail-closed; the host stays
/// untouched and HEAD does not move.
#[test]
#[cfg(target_os = "macos")]
fn hooks_sandbox_escape_write_fails_closed() {
    let fixture = Fixture::new();
    let (repo, head_before) = setup_escape_attempt(&fixture, "hook-escape-macos");

    let outcome = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "escape"]);
    assert!(
        !outcome.status.success(),
        "seatbelt must deny the escape write, failing the hook: {}",
        String::from_utf8_lossy(&outcome.stdout)
    );
    assert!(
        !fixture.root.join("outside").exists(),
        "the hook sandbox must not mutate the host outside its worktree"
    );
    assert_eq!(
        fixture.oid(&repo, "HEAD"),
        head_before,
        "a blocked hook must not let the commit through"
    );
}

#[test]
fn post_checkout_reports_old_new_and_branch_or_path_mode() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("post-checkout");
    fixture.stage(&repo, "tracked.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );
    fixture.success(&repo, &["branch", "feature"]);
    fixture.success(&repo, &["switch", "feature"]);
    fixture.stage(&repo, "feature.txt", "feature\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "feature"],
    );
    let feature = fixture.oid(&repo, "HEAD");
    fixture.success(&repo, &["switch", "main"]);
    let main = fixture.oid(&repo, "HEAD");

    write_hook(
        &repo,
        "post-checkout",
        "#!/bin/sh\nprintf '%s:%s:%s\\n' \"$1\" \"$2\" \"$3\" >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );
    fixture.success(&repo, &["switch", "main"]);
    fixture.success(&repo, &["checkout", "main"]);
    assert!(
        !repo.join("hook.log").exists(),
        "already-on checkout/switch operations must not invoke post-checkout"
    );
    fixture.success(&repo, &["switch", "feature"]);
    fixture.success(&repo, &["checkout", "main"]);
    fs::write(repo.join("tracked.txt"), "dirty\n").expect("modify tracked path");
    fixture.success(&repo, &["checkout", "--", "tracked.txt"]);

    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read checkout hook log"),
        format!("{main}:{feature}:1\n{feature}:{main}:1\n{main}:{main}:0\n")
    );

    let before_show = fs::read_to_string(repo.join("hook.log")).expect("read hook log");
    fixture.success(&repo, &["checkout"]);
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read show-current hook log"),
        before_show,
        "checkout with no state transition must not invoke post-checkout"
    );

    let skipped = fixture
        .command(&repo, &["switch", "feature"])
        .env("LIBRA_NO_HOOKS", "1")
        .output()
        .expect("switch with global hook escape");
    assert!(skipped.status.success());
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read escaped hook log"),
        before_show,
        "LIBRA_NO_HOOKS must disable post-operation hooks"
    );
}

#[test]
fn merge_hooks_block_before_ref_update_and_post_merge_is_advisory() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("merge-lifecycle");
    fixture.stage(&repo, "base.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );
    fixture.success(&repo, &["branch", "feature"]);
    fixture.success(&repo, &["switch", "feature"]);
    fixture.stage(&repo, "feature.txt", "feature\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "feature"],
    );
    fixture.success(&repo, &["switch", "main"]);
    fixture.stage(&repo, "main.txt", "main\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "main"],
    );

    write_hook(
        &repo,
        "pre-merge-commit",
        "#!/bin/sh\nprintf 'pre-collision\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf 'hook-owned\\n' > \"$LIBRA_WORK_TREE/feature.txt\"\n",
    );
    write_hook(
        &repo,
        "post-merge",
        "#!/bin/sh\nprintf 'post-merge:%s\\n' \"$1\" >> \"$LIBRA_WORK_TREE/hook.log\"\nexit 19\n",
    );
    let before_collision = fixture.oid(&repo, "HEAD");
    let collision = fixture.run(&repo, &["merge", "--no-ff", "feature"]);
    assert!(
        !collision.status.success(),
        "a hook-created untracked collision must abort before ref update"
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), before_collision);
    assert_eq!(
        fs::read_to_string(repo.join("feature.txt")).expect("read hook-created file"),
        "hook-owned\n"
    );
    fs::remove_file(repo.join("feature.txt")).expect("remove collision fixture");
    write_hook(
        &repo,
        "pre-merge-commit",
        "#!/bin/sh\nprintf 'pre-merge\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );
    write_hook(
        &repo,
        "prepare-commit-msg",
        "#!/bin/sh\nprintf 'prepare:%s\\n' \"$2\" >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf '\\nPrepared-merge: yes\\n' >> \"$1\"\n",
    );
    write_hook(
        &repo,
        "commit-msg",
        "#!/bin/sh\nprintf 'commit-msg\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\nprintf '\\nChecked-merge: yes\\n' >> \"$1\"\n",
    );
    write_hook(
        &repo,
        "post-commit",
        "#!/bin/sh\nprintf 'post-commit\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );
    let merged = fixture.run(&repo, &["merge", "--no-ff", "feature"]);
    assert!(
        merged.status.success(),
        "post-merge failure is advisory: {}",
        String::from_utf8_lossy(&merged.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read merge hook log"),
        "pre-collision\npre-merge\nprepare:merge\ncommit-msg\npost-commit\npost-merge:0\n"
    );
    let merge_message =
        String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%B"]).stdout)
            .expect("merge commit message is utf8");
    assert!(
        merge_message.contains("Prepared-merge: yes"),
        "{merge_message}"
    );
    assert!(
        merge_message.contains("Checked-merge: yes"),
        "{merge_message}"
    );
    assert!(
        String::from_utf8_lossy(&merged.stderr).contains("post-merge hook"),
        "{}",
        String::from_utf8_lossy(&merged.stderr)
    );

    fixture.success(&repo, &["branch", "topic"]);
    fixture.success(&repo, &["switch", "topic"]);
    fixture.stage(&repo, "topic.txt", "topic\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "topic"],
    );
    fixture.success(&repo, &["switch", "main"]);
    fixture.stage(&repo, "later.txt", "later\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "later"],
    );
    write_hook(&repo, "pre-merge-commit", "#!/bin/sh\nexit 0\n");
    write_hook(&repo, "commit-msg", "#!/bin/sh\nexit 31\n");
    let before_message_block = fixture.oid(&repo, "HEAD");
    let message_blocked = fixture.run(&repo, &["merge", "--no-ff", "topic"]);
    assert!(!message_blocked.status.success());
    assert_eq!(fixture.oid(&repo, "HEAD"), before_message_block);
    assert!(
        String::from_utf8_lossy(&message_blocked.stderr).contains("commit-msg hook failed"),
        "{}",
        String::from_utf8_lossy(&message_blocked.stderr)
    );
    write_hook(
        &repo,
        "pre-merge-commit",
        "#!/bin/sh\nprintf 'pre-block\\n' >> \"$LIBRA_WORK_TREE/hook.log\"\nexit 9\n",
    );
    let before = fixture.oid(&repo, "HEAD");
    let blocked = fixture.run(&repo, &["merge", "--no-ff", "topic"]);
    assert!(!blocked.status.success());
    assert_eq!(fixture.oid(&repo, "HEAD"), before);
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("pre-merge-commit hook failed"),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let before_bypass = fs::read_to_string(repo.join("hook.log")).expect("read blocked hook log");
    fixture.success(&repo, &["merge", "--no-ff", "--no-verify", "topic"]);
    let after_bypass = fs::read_to_string(repo.join("hook.log")).expect("read bypassed hook log");
    let bypass_delta = after_bypass
        .strip_prefix(&before_bypass)
        .expect("hook log only appends");
    assert_eq!(
        bypass_delta, "prepare:merge\npost-commit\npost-merge:0\n",
        "merge --no-verify must skip pre-merge-commit and commit-msg while still running prepare-commit-msg and advisory hooks"
    );
}

#[test]
fn rebase_hooks_receive_upstream_and_complete_rewrite_map() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("rebase-lifecycle");
    fixture.stage(&repo, "base.txt", "base\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
    );
    fixture.success(&repo, &["branch", "feature"]);
    fixture.success(&repo, &["switch", "feature"]);
    fixture.stage(&repo, "feature.txt", "feature\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "feature"],
    );
    let old_feature = fixture.oid(&repo, "HEAD");
    fixture.success(&repo, &["switch", "main"]);
    fixture.stage(&repo, "main.txt", "main\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "main"],
    );
    fixture.success(&repo, &["switch", "feature"]);

    write_hook(
        &repo,
        "pre-rebase",
        "#!/bin/sh\nprintf 'pre-rebase:%s:%s\\n' \"$1\" \"$2\" >> \"$LIBRA_WORK_TREE/hook.log\"\n",
    );
    write_hook(
        &repo,
        "post-rewrite",
        "#!/bin/sh\nwhile read -r old new; do printf 'post-rewrite:%s:%s:%s\\n' \"$1\" \"$old\" \"$new\" >> \"$LIBRA_WORK_TREE/hook.log\"; done\nexit 21\n",
    );
    let rebased = fixture.run(&repo, &["rebase", "main"]);
    assert!(
        rebased.status.success(),
        "post-rewrite failure is advisory: {}",
        String::from_utf8_lossy(&rebased.stderr)
    );
    let new_feature = fixture.oid(&repo, "HEAD");
    assert_ne!(new_feature, old_feature);
    assert_eq!(
        fs::read_to_string(repo.join("hook.log")).expect("read rebase hook log"),
        format!("pre-rebase:main:\npost-rewrite:rebase:{old_feature}:{new_feature}\n")
    );
    assert!(
        String::from_utf8_lossy(&rebased.stderr).contains("post-rewrite hook"),
        "{}",
        String::from_utf8_lossy(&rebased.stderr)
    );

    fixture.success(&repo, &["branch", "topic"]);
    fixture.success(&repo, &["switch", "topic"]);
    fixture.stage(&repo, "topic.txt", "topic\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "topic"],
    );
    fixture.success(&repo, &["switch", "feature"]);
    fixture.stage(&repo, "feature-later.txt", "later\n");
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            "feature later",
        ],
    );
    fixture.success(&repo, &["switch", "topic"]);
    write_hook(&repo, "pre-rebase", "#!/bin/sh\nexit 7\n");
    let before = fixture.oid(&repo, "HEAD");
    let blocked = fixture.run(&repo, &["rebase", "feature"]);
    assert!(!blocked.status.success());
    assert_eq!(fixture.oid(&repo, "HEAD"), before);

    let bypassed = fixture
        .command(&repo, &["rebase", "feature"])
        .env("LIBRA_NO_HOOKS", "1")
        .output()
        .expect("run rebase with hook escape");
    assert!(
        bypassed.status.success(),
        "LIBRA_NO_HOOKS must bypass pre-rebase: {}",
        String::from_utf8_lossy(&bypassed.stderr)
    );
}

#[test]
fn hooks_resolution_honors_core_hooks_path_libra_hooks_and_git_hooks_sandboxed() {
    // CSN-06 (#767 / DEFER-CS-01): Hook lookup follows Git's precedence:
    // 1) cascaded `core.hooksPath` (repo-relative, absolute, or `~`; empty
    //    disables hooks without falling back),
    // 2) `.libra/hooks`,
    // 3) `.git/hooks` compatibility fallback when `.libra/hooks` has no hook.
    // All resolved hooks still run inside Libra's required sandbox.
    let fixture = Fixture::new();
    let repo = fixture.init_repo("hooks-resolution-order");

    let git_sentinel = repo.join("git-hook-ran");
    let git_hooks = repo.join(".git/hooks");
    fs::create_dir_all(&git_hooks).expect("create .git/hooks");
    let git_hook = git_hooks.join("pre-commit");
    fs::write(
        &git_hook,
        "#!/bin/sh\nprintf 'git\\n' >> \"$LIBRA_WORK_TREE/git-hook-ran\"\nexit 1\n",
    )
    .expect("write .git/hooks/pre-commit");
    fs::set_permissions(&git_hook, fs::Permissions::from_mode(0o755))
        .expect("make .git hook executable");

    // Step 1: With `core.hooksPath` unset and no active `.libra/hooks/pre-commit`
    // (only the shipped no-op template, if any), `.git/hooks/pre-commit` runs
    // inside the sandbox and blocks the commit.
    fixture.stage(&repo, "step1.txt", "step1\n");
    let blocked_by_git = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "git hook blocks"]);
    assert!(
        !blocked_by_git.status.success(),
        ".git/hooks/pre-commit fallback must block commits when no .libra/hooks override exists"
    );
    assert!(
        git_sentinel.exists(),
        ".git/hooks/pre-commit fallback must run inside the sandbox"
    );
    fs::remove_file(&git_sentinel).expect("clean git sentinel");

    // Step 2: Installing a `.libra/hooks/pre-commit` takes precedence over
    // `.git/hooks/pre-commit` when `core.hooksPath` is unset.
    write_hook(
        &repo,
        "pre-commit",
        "#!/bin/sh\nprintf 'libra\\n' >> \"$LIBRA_WORK_TREE/libra-hook-ran\"\n",
    );
    fixture.success(&repo, &["commit", "--no-gpg-sign", "-m", "libra hook wins"]);
    assert!(
        repo.join("libra-hook-ran").exists(),
        ".libra/hooks/pre-commit must run when present"
    );
    assert!(
        !git_sentinel.exists(),
        ".git/hooks/pre-commit must not run when .libra/hooks/pre-commit exists"
    );
    fs::remove_file(repo.join("libra-hook-ran")).expect("clean libra sentinel");

    // Step 3: `core.hooksPath` takes precedence over both `.libra/hooks` and
    // `.git/hooks`.
    let custom_sentinel = repo.join("custom-hook-ran");
    let custom_dir = repo.join("custom-hooks");
    fs::create_dir_all(&custom_dir).expect("create core.hooksPath dir");
    let custom_hook = custom_dir.join("pre-commit");
    fs::write(
        &custom_hook,
        "#!/bin/sh\nprintf 'custom\\n' >> \"$LIBRA_WORK_TREE/custom-hook-ran\"\nexit 1\n",
    )
    .expect("write core.hooksPath pre-commit");
    fs::set_permissions(&custom_hook, fs::Permissions::from_mode(0o755))
        .expect("make core.hooksPath hook executable");

    fixture.success(&repo, &["config", "set", "core.hooksPath", "custom-hooks"]);
    let hooks_path = String::from_utf8(
        fixture
            .success(&repo, &["config", "get", "core.hooksPath"])
            .stdout,
    )
    .expect("core.hooksPath value is utf8");
    assert_eq!(hooks_path.trim(), "custom-hooks");

    fixture.stage(&repo, "step3.txt", "step3\n");
    let blocked_by_custom = fixture.run(
        &repo,
        &["commit", "--no-gpg-sign", "-m", "custom hooksPath blocks"],
    );
    assert!(
        !blocked_by_custom.status.success(),
        "core.hooksPath pre-commit must block commits"
    );
    assert!(
        custom_sentinel.exists(),
        "core.hooksPath pre-commit must execute"
    );
    assert!(
        !repo.join("libra-hook-ran").exists() && !git_sentinel.exists(),
        "core.hooksPath must override .libra/hooks and .git/hooks without fallback"
    );
    fs::remove_file(&custom_sentinel).expect("clean custom sentinel");

    // Step 4: `LIBRA_NO_HOOKS=1` still bypasses `core.hooksPath`.
    let bypassed = fixture.run_with_env(
        &repo,
        &["commit", "--no-gpg-sign", "-m", "libra no hooks"],
        &[("LIBRA_NO_HOOKS", "1")],
    );
    assert!(
        bypassed.status.success(),
        "LIBRA_NO_HOOKS=1 must disable core.hooksPath hooks: {}",
        String::from_utf8_lossy(&bypassed.stderr)
    );
    assert!(!custom_sentinel.exists());

    // Step 5: Empty `core.hooksPath` disables hooks without falling back.
    fixture.success(&repo, &["config", "set", "core.hooksPath", ""]);
    fixture.stage(&repo, "step5.txt", "step5\n");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "-m", "empty hooksPath disables"],
    );
    assert!(
        !custom_sentinel.exists()
            && !repo.join("libra-hook-ran").exists()
            && !git_sentinel.exists(),
        "empty core.hooksPath must disable hook lookup without fallback"
    );
}

#[test]
fn csn09_git_hooks_and_core_hooks_path_commit_msg_abort_rewrite_and_no_verify() {
    // CSN-09 (#778 / DEFER-CS-01):
    // - t7504#11 (TC-0888): failing `.git/hooks/commit-msg` aborts with zero HEAD/index mutations
    // - t7504#16/#17 (TC-0891/0892): `--no-verify` bypasses failing `commit-msg`
    // - t7504#24 (TC-0896): editing `.git/hooks/commit-msg` (in-place and `mv "$1.tmp" "$1"`)
    //   rewrites commit message (and `-S` signs the rewritten message)
    // - t7504#28 (TC-0898): `merge --allow-unrelated-histories` invokes `commit-msg` (abort &
    //   rewrite), bypassed by `merge --no-verify`
    // - AC4: `commit-msg` emptying the message or failing after an editor aborts cleanly
    let fixture = Fixture::new();
    let repo = fixture.init_repo("csn09-commit-msg");
    fixture.stage(&repo, "init.txt", "init\n");
    fixture.success(&repo, &["commit", "--no-gpg-sign", "-m", "initial"]);

    let git_hooks = repo.join(".git/hooks");
    fs::create_dir_all(&git_hooks).expect("create .git/hooks");
    let git_commit_msg = git_hooks.join("commit-msg");

    // 1. Failing `.git/hooks/commit-msg` aborts `commit -m "another"` with zero mutations.
    fs::write(
        &git_commit_msg,
        "#!/bin/sh\necho 'rejected by git hook' >&2\nexit 1\n",
    )
    .expect("write failing .git/hooks/commit-msg");
    fs::set_permissions(&git_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod failing commit-msg");

    fixture.stage(&repo, "file1.txt", "one\n");
    let head_before = fixture.oid(&repo, "HEAD");
    let index_before = fs::read(repo.join(".libra/index")).expect("read index before abort");
    let blocked = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "another"]);
    assert!(
        !blocked.status.success(),
        "failing .git/hooks/commit-msg must abort commit"
    );
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("rejected by git hook"),
        "expected hook stderr, got: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before);
    assert_eq!(
        fs::read(repo.join(".libra/index")).expect("read index after abort"),
        index_before
    );

    // 2. `--no-verify` bypasses failing `.git/hooks/commit-msg` (t7504#16/#17).
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "bypassed"],
    );
    let msg = String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
        .expect("utf8 subject");
    assert_eq!(msg.trim(), "bypassed");

    // 3. Editing `.git/hooks/commit-msg` via atomic rename `mv "$1.tmp" "$1"` rewrites message (TC-0896).
    fs::write(
        &git_commit_msg,
        "#!/bin/sh\nprintf 'new message\\n' > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write atomic-rename editing commit-msg");
    fs::set_permissions(&git_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod editing commit-msg");

    fixture.stage(&repo, "file2.txt", "two\n");
    fixture.success(&repo, &["commit", "--no-gpg-sign", "-m", "additional"]);
    let rewritten = String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
        .expect("utf8 rewritten subject");
    assert_eq!(rewritten.trim(), "new message");

    // Also verify `-F`, `-t`, `--amend`, and in-place rewrite via `core.hooksPath`.
    let custom_hooks = repo.join("my-hooks");
    fs::create_dir_all(&custom_hooks).expect("create custom hooksPath dir");
    let custom_commit_msg = custom_hooks.join("commit-msg");
    fs::write(
        &custom_commit_msg,
        "#!/bin/sh\nprintf 'from core.hooksPath\\n' > \"$1\"\n",
    )
    .expect("write core.hooksPath commit-msg");
    fs::set_permissions(&custom_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod core.hooksPath commit-msg");
    fixture.success(&repo, &["config", "set", "core.hooksPath", "my-hooks"]);

    let msg_file = fixture.root.join("msg-input.txt");
    fs::write(&msg_file, "from -F\n").expect("write -F file");
    fixture.stage(&repo, "file3.txt", "three\n");
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "-F",
            msg_file.to_str().expect("utf8 msg path"),
        ],
    );
    assert_eq!(
        String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
            .expect("utf8")
            .trim(),
        "from core.hooksPath"
    );

    // `--amend --no-edit` invokes `commit-msg` and honors rewrite.
    fs::write(
        &custom_commit_msg,
        "#!/bin/sh\nprintf 'amended by commit-msg\\n' > \"$1\"\n",
    )
    .expect("update custom commit-msg for amend");
    fs::set_permissions(&custom_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod amend commit-msg");
    fixture.success(&repo, &["commit", "--no-gpg-sign", "--amend", "--no-edit"]);
    assert_eq!(
        String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
            .expect("utf8")
            .trim(),
        "amended by commit-msg"
    );

    // 4. Signed commit (`-S` via fake `gpg.program`) signs the POST-`commit-msg` rewritten message.
    let fake_gpg = fixture.root.join("fake-gpg.sh");
    let signed_payload_capture = fixture.root.join("signed-payload.txt");
    fs::write(
        &fake_gpg,
        format!(
            "#!/bin/sh\ncat > \"{}\"\nprintf '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 0123456789ABCDEF0123456789ABCDEF01234567\\n' >&2\nprintf '%s\\n' '-----BEGIN PGP SIGNATURE-----' 'fake' '-----END PGP SIGNATURE-----'\n",
            signed_payload_capture.display()
        ),
    )
    .expect("write fake gpg");
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).expect("chmod fake gpg");
    fixture.success(
        &repo,
        &[
            "config",
            "set",
            "gpg.program",
            fake_gpg.to_str().expect("utf8 fake gpg"),
        ],
    );
    fixture.success(&repo, &["config", "set", "gpg.format", "openpgp"]);
    fs::write(
        &custom_commit_msg,
        "#!/bin/sh\nprintf 'signed post-hook message\\n' > \"$1\"\n",
    )
    .expect("write post-hook sign commit-msg");
    fs::set_permissions(&custom_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod sign commit-msg");
    fixture.stage(&repo, "file4.txt", "four\n");
    fixture.success(&repo, &["commit", "-S", "-m", "pre-hook message"]);
    let captured_payload =
        fs::read_to_string(&signed_payload_capture).expect("read signed payload");
    assert!(
        captured_payload.contains("signed post-hook message")
            && !captured_payload.contains("pre-hook message"),
        "commit -S must sign the post-commit-msg rewritten message:\n{captured_payload}"
    );
    fixture.success(&repo, &["config", "unset", "gpg.program"]);

    // 5. AC4: `commit-msg` emptying the message or failing after editor aborts cleanly.
    let editor = fixture.root.join("ok-editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'edited in editor\\n' > \"$1\"\n",
    )
    .expect("write ok editor");
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod ok editor");
    let editor_str = editor.to_str().expect("utf8 editor");

    fs::write(&custom_commit_msg, "#!/bin/sh\n: > \"$1\"\n").expect("write emptying commit-msg");
    fs::set_permissions(&custom_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod emptying commit-msg");
    fixture.stage(&repo, "file5.txt", "five\n");
    let head_before_empty = fixture.oid(&repo, "HEAD");
    let emptied = fixture.run_with_env(
        &repo,
        &["commit", "--no-gpg-sign"],
        &[("GIT_EDITOR", editor_str)],
    );
    assert!(
        !emptied.status.success(),
        "commit-msg emptying the message after editor must abort"
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before_empty);

    fs::write(&custom_commit_msg, "#!/bin/sh\nexit 12\n")
        .expect("write failing after-editor commit-msg");
    fs::set_permissions(&custom_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod failing after-editor commit-msg");
    let failed_after_editor = fixture.run_with_env(
        &repo,
        &["commit", "--no-gpg-sign"],
        &[("GIT_EDITOR", editor_str)],
    );
    assert!(
        !failed_after_editor.status.success(),
        "commit-msg failing after editor must abort"
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before_empty);

    // 6. Unset `core.hooksPath` to test `.git/hooks/commit-msg` on `merge --allow-unrelated-histories` (t7504#28).
    fixture.success(&repo, &["config", "unset", "core.hooksPath"]);
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            "finish main",
        ],
    );
    fixture.success(&repo, &["switch", "--orphan", "unrelated"]);
    fixture.stage(&repo, "unrelated.txt", "unrelated\n");
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            "unrelated root",
        ],
    );
    fixture.success(&repo, &["switch", "main"]);

    // Failing `.git/hooks/commit-msg` aborts `merge --allow-unrelated-histories`.
    fs::write(&git_commit_msg, "#!/bin/sh\nexit 19\n").expect("write failing merge commit-msg");
    fs::set_permissions(&git_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod failing merge commit-msg");
    let head_before_merge = fixture.oid(&repo, "HEAD");
    let merge_blocked = fixture.run(
        &repo,
        &["merge", "--allow-unrelated-histories", "unrelated"],
    );
    assert!(
        !merge_blocked.status.success(),
        "merge --allow-unrelated-histories must invoke .git/hooks/commit-msg and abort on failure"
    );
    assert_eq!(fixture.oid(&repo, "HEAD"), head_before_merge);

    // Editing `.git/hooks/commit-msg` rewrites `merge --allow-unrelated-histories` message.
    fs::write(
        &git_commit_msg,
        "#!/bin/sh\nprintf 'rewritten unrelated merge\\n' > \"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .expect("write rewriting merge commit-msg");
    fs::set_permissions(&git_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod rewriting merge commit-msg");
    fixture.success(
        &repo,
        &["merge", "--allow-unrelated-histories", "unrelated"],
    );
    assert_eq!(
        String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
            .expect("utf8 merge subject")
            .trim(),
        "rewritten unrelated merge"
    );

    // `merge --no-verify` bypasses failing `.git/hooks/commit-msg`.
    fixture.success(&repo, &["switch", "--orphan", "unrelated2"]);
    fixture.stage(&repo, "unrelated2.txt", "unrelated2\n");
    fixture.success(
        &repo,
        &[
            "commit",
            "--no-gpg-sign",
            "--no-verify",
            "-m",
            "unrelated2 root",
        ],
    );
    fixture.success(&repo, &["switch", "main"]);
    fs::write(&git_commit_msg, "#!/bin/sh\nexit 23\n")
        .expect("write failing commit-msg for merge --no-verify");
    fs::set_permissions(&git_commit_msg, fs::Permissions::from_mode(0o755))
        .expect("chmod failing commit-msg for merge --no-verify");
    fixture.success(
        &repo,
        &[
            "merge",
            "--allow-unrelated-histories",
            "--no-verify",
            "unrelated2",
        ],
    );
}

#[test]
fn csn09_hooks_skip_unreadable_global_config_but_fail_closed_on_corrupt_local_config() {
    let fixture = Fixture::new();
    let repo = fixture.init_repo("csn09-config-fallback");
    let custom_hooks = repo.join("local-hooks");
    fs::create_dir_all(&custom_hooks).expect("create local-hooks");
    let commit_msg_hook = custom_hooks.join("commit-msg");
    fs::write(
        &commit_msg_hook,
        "#!/bin/sh\nprintf 'hook ran with local config\\n' > \"$1\"\n",
    )
    .expect("write local commit-msg hook");
    fs::set_permissions(&commit_msg_hook, fs::Permissions::from_mode(0o755))
        .expect("chmod local commit-msg hook");
    fixture.success(&repo, &["config", "set", "core.hooksPath", "local-hooks"]);
    fixture.stage(&repo, "a.txt", "a\n");

    // Replacing outer `~/.libra/config.db` and `~/.libra/config.redb` with
    // directories makes global config unreadable on both SQLite and pure-Redb;
    // optional hook lookup must gracefully skip outer scope while still
    // honoring local repo `core.hooksPath`.
    let bad_global_db = fixture.home.join(".libra/config.db");
    let bad_global_redb = fixture.home.join(".libra/config.redb");
    fs::create_dir_all(&bad_global_db).expect("make outer global sqlite config unreadable");
    fs::create_dir_all(&bad_global_redb).expect("make outer global redb config unreadable");
    fixture.success(
        &repo,
        &["commit", "--no-gpg-sign", "-m", "ok with bad global"],
    );

    // Restore clean global config before inspecting log & staging `b.txt`,
    // then verify the hook ran and corrupting the local repo database fails closed.
    fs::remove_dir_all(&bad_global_db).expect("remove unreadable global sqlite config dir");
    fs::remove_dir_all(&bad_global_redb).expect("remove unreadable global redb config dir");
    assert_eq!(
        String::from_utf8(fixture.success(&repo, &["log", "-1", "--format=%s"]).stdout)
            .expect("utf8 subject")
            .trim(),
        "hook ran with local config",
        "local core.hooksPath hook must execute even when outer global config is unreadable"
    );
    fixture.stage(&repo, "b.txt", "b\n");
    let sqlite_db = repo.join(".libra/libra.db");
    let redb_dir = repo.join(".libra/redb");
    if sqlite_db.exists() {
        fs::write(&sqlite_db, b"not-a-valid-sqlite-database").expect("corrupt local sqlite db");
    } else if redb_dir.is_dir() {
        let mut corrupted_redb = false;
        for entry in fs::read_dir(&redb_dir).expect("read .libra/redb") {
            let path = entry.expect("redb dir entry").path();
            if path.extension().and_then(|e| e.to_str()) == Some("redb") {
                fs::write(&path, b"not-a-valid-redb-database").expect("corrupt local redb db");
                corrupted_redb = true;
            }
        }
        assert!(
            corrupted_redb,
            "expected at least one .redb file in {}",
            redb_dir.display()
        );
    } else {
        panic!(
            "expected either .libra/libra.db or .libra/redb/*.redb to exist in {}",
            repo.display()
        );
    }
    let failed = fixture.run(&repo, &["commit", "--no-gpg-sign", "-m", "corrupt local"]);
    assert!(
        !failed.status.success(),
        "corrupt local repo config must fail closed"
    );
}
