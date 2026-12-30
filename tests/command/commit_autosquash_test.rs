//! Autosquash (`--fixup`/`--squash`), `--dry-run`/`--porcelain`, and `--verbose`
//! behavior for `libra commit`.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, path::Path, process::Command};

use serial_test::serial;
use tempfile::tempdir;

fn run_libra(args: &[&str], cwd: &Path) -> std::process::Output {
    run_libra_env(args, cwd, &[])
}

fn run_libra_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", &config_home)
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("EDITOR")
        .env_remove("VISUAL")
        .env_remove("GIT_EDITOR");
    for (k, v) in env {
        command.env(k, v);
    }
    // Private HOME must be restored after any dynamic `env` key.
    command.env("HOME", &home).env("USERPROFILE", &home);
    command.output().unwrap()
}

fn init_repo(repo: &Path) {
    fs::create_dir_all(repo).unwrap();
    assert!(run_libra(&["init"], repo).status.success(), "init failed");
    assert!(
        run_libra(&["config", "user.name", "Test User"], repo)
            .status
            .success()
    );
    assert!(
        run_libra(&["config", "user.email", "test@example.com"], repo)
            .status
            .success()
    );
}

fn write_and_add(repo: &Path, name: &str, content: &str) {
    fs::write(repo.join(name), content).unwrap();
    assert!(run_libra(&["add", name], repo).status.success(), "add");
}

fn commit(repo: &Path, message: &str) {
    let out = run_libra(&["commit", "--no-verify", "-m", message], repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn last_commit_message(repo: &Path) -> String {
    String::from_utf8_lossy(&run_libra(&["log", "-1"], repo).stdout).into_owned()
}

fn head_commit(repo: &Path) -> String {
    String::from_utf8_lossy(&run_libra(&["rev-parse", "HEAD"], repo).stdout)
        .trim()
        .to_string()
}

#[cfg(unix)]
fn write_editor_script(dir: &Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// Autosquash: --fixup / --squash
// ---------------------------------------------------------------------------

#[test]
fn fixup_generates_fixup_subject() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base subject");

    write_and_add(&repo, "a.txt", "y\n");
    let out = run_libra(&["commit", "--fixup", "HEAD"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "fixup commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("fixup! base subject"),
        "expected fixup! subject, got: {}",
        last_commit_message(&repo)
    );
}

#[test]
fn squash_generates_squash_subject() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base subject");

    write_and_add(&repo, "a.txt", "y\n");
    // Libra derives the `squash!` subject and commits directly — unlike Git, it
    // does not seed an editor for `--squash`, so no message source is required.
    let out = run_libra(&["commit", "--squash", "HEAD"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "squash commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("squash! base subject"),
        "expected squash! subject, got: {}",
        last_commit_message(&repo)
    );
}

#[test]
fn fixup_unknown_target_returns_repo_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    write_and_add(&repo, "a.txt", "y\n");
    // An unresolvable --fixup target fails when the parent commit cannot be
    // loaded (a repository error, exit 128), not as a CLI usage error.
    let out = run_libra(&["commit", "--fixup", "no-such-ref"], &repo);
    assert_eq!(
        out.status.code(),
        Some(128),
        "unknown --fixup target should fail to resolve (128): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no-such-ref"),
        "error should name the unresolvable target: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Dry-run / porcelain
// ---------------------------------------------------------------------------

#[test]
fn dry_run_leaves_head_unchanged() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    write_and_add(&repo, "a.txt", "y\n");
    let before = head_commit(&repo);
    let out = run_libra(&["commit", "--dry-run", "-m", "preview"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "dry-run with staged changes should exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(before, head_commit(&repo), "dry-run must not move HEAD");
}

#[test]
fn dry_run_exit_code_matches_committability() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    // Nothing staged -> 1 (nothing to commit).
    let clean = run_libra(&["commit", "--dry-run", "-m", "preview"], &repo);
    assert_eq!(
        clean.status.code(),
        Some(1),
        "dry-run with nothing to commit should exit 1"
    );

    // Staged change → 0.
    write_and_add(&repo, "a.txt", "y\n");
    let dirty = run_libra(&["commit", "--dry-run", "-m", "preview"], &repo);
    assert_eq!(
        dirty.status.code(),
        Some(0),
        "dry-run with a staged change should exit 0"
    );
}

#[test]
fn dry_run_porcelain_matches_status_format() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    write_and_add(&repo, "a.txt", "y\n");
    let dry = run_libra(
        &["commit", "--dry-run", "--porcelain", "-m", "preview"],
        &repo,
    );
    assert_eq!(dry.status.code(), Some(0));
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    let status = run_libra(&["status", "--porcelain"], &repo);
    let status_out = String::from_utf8_lossy(&status.stdout);
    assert!(
        dry_out
            .lines()
            .any(|l| l.contains("a.txt") && l.starts_with('M')),
        "dry-run porcelain should report a modified a.txt: {dry_out}"
    );
    // The would-commit line should appear verbatim in `status --porcelain`.
    let dry_line = dry_out.lines().find(|l| l.contains("a.txt")).unwrap();
    assert!(
        status_out.lines().any(|l| l == dry_line),
        "dry-run porcelain line `{dry_line}` should match status --porcelain `{status_out}`"
    );
}

#[test]
fn dry_run_with_all_does_not_mutate_index() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    // Modify a tracked file WITHOUT staging it.
    fs::write(repo.join("a.txt"), "modified\n").unwrap();
    let index_path = repo.join(".libra").join("index");
    let before = fs::read(&index_path).unwrap();

    let out = run_libra(&["commit", "--dry-run", "-a", "-m", "preview"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "dry-run -a with a tracked modification should exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = fs::read(&index_path).unwrap();
    assert_eq!(before, after, "dry-run -a must not persist the index");
}

#[test]
fn dry_run_all_excludes_untracked_from_would_commit() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "x\n");
    commit(&repo, "base");

    // An untracked file is advisory only; `-a` never stages it.
    fs::write(repo.join("untracked.txt"), "u\n").unwrap();
    let index_path = repo.join(".libra/index");
    let before_index = fs::read(&index_path).unwrap();
    let before_head = head_commit(&repo);
    let out = run_libra(&["commit", "--dry-run", "-a", "-m", "preview"], &repo);
    assert_eq!(
        out.status.code(),
        Some(1),
        "untracked-only with --dry-run -a should be nothing to commit (1): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The long status snapshot still reports advisory untracked files. The
    // porcelain preview distinguishes them from files auto-staged by `-a`.
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Untracked files:"), "{stdout}");
    assert!(stdout.contains("untracked.txt"), "{stdout}");
    assert_eq!(fs::read(&index_path).unwrap(), before_index);
    assert_eq!(head_commit(&repo), before_head);

    fs::write(repo.join("a.txt"), "modified\n").unwrap();
    let preview = run_libra(&["commit", "--porcelain", "-a", "-m", "preview"], &repo);
    assert!(
        preview.status.success(),
        "{}",
        String::from_utf8_lossy(&preview.stderr)
    );
    let porcelain = String::from_utf8_lossy(&preview.stdout);
    assert!(
        porcelain.lines().any(|line| line == "M  a.txt"),
        "tracked modifications must be auto-staged in the preview: {porcelain}"
    );
    assert!(
        porcelain.lines().any(|line| line == "?? untracked.txt"),
        "untracked files must remain advisory in the preview: {porcelain}"
    );
    assert_eq!(fs::read(&index_path).unwrap(), before_index);
    assert_eq!(head_commit(&repo), before_head);
}

// ---------------------------------------------------------------------------
// Verbose
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn verbose_appends_diff_below_scissors_and_strips_it() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "a.txt", "first\n");
    commit(&repo, "base");

    write_and_add(&repo, "a.txt", "second\n");
    let capture = temp.path().join("captured.txt");
    // The editor records what it was shown, then writes a clean final message.
    let editor = write_editor_script(
        temp.path(),
        "ed.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" \"{}\"\nprintf 'verbose subject\\n' > \"$1\"\n",
            capture.display()
        ),
    );

    let out = run_libra_env(&["commit", "-v"], &repo, &[("EDITOR", &editor)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "verbose commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let seen = fs::read_to_string(&capture).unwrap();
    assert!(
        seen.contains(">8"),
        "editor should see the scissors cut line, saw: {seen}"
    );
    assert!(
        seen.contains("second") || seen.contains("a.txt"),
        "editor should see the staged diff below the scissors line, saw: {seen}"
    );

    let committed = last_commit_message(&repo);
    assert!(committed.contains("verbose subject"));
    assert!(
        !committed.contains(">8"),
        "the scissors block must be stripped from the committed message: {committed}"
    );
}

#[cfg(unix)]
#[test]
fn commit_verbose_config_default_on() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    assert!(
        run_libra(&["config", "commit.verbose", "true"], &repo)
            .status
            .success()
    );
    write_and_add(&repo, "a.txt", "first\n");
    commit(&repo, "base");

    write_and_add(&repo, "a.txt", "second\n");
    let capture = temp.path().join("captured.txt");
    let editor = write_editor_script(
        temp.path(),
        "ed.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" \"{}\"\nprintf 'cfg verbose\\n' > \"$1\"\n",
            capture.display()
        ),
    );

    // No -v flag; commit.verbose=true should enable the diff block.
    let out = run_libra_env(&["commit"], &repo, &[("EDITOR", &editor)]);
    assert_eq!(out.status.code(), Some(0));
    let seen = fs::read_to_string(&capture).unwrap();
    assert!(
        seen.contains(">8"),
        "commit.verbose=true should append the scissors block, saw: {seen}"
    );
}

/// M-RI Q3 (HF-24): `commit --squash=<A>` then `rebase -i --autosquash`.
#[cfg(unix)]
#[test]
fn test_commit_squash_then_rebase_i_autosquash() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "init.txt", "init\n");
    commit(&repo, "init");
    write_and_add(&repo, "a.txt", "A body\n");
    commit(&repo, "A");
    let a = head_commit(&repo);

    write_and_add(&repo, "a.txt", "A body\nsquash extra\n");
    let squash = run_libra(&["commit", "--squash", &a], &repo);
    assert_eq!(
        squash.status.code(),
        Some(0),
        "commit --squash: {}",
        String::from_utf8_lossy(&squash.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("squash! A"),
        "expected squash! subject: {}",
        last_commit_message(&repo)
    );

    let captured = repo.join(".q3.todo");
    let editor = write_editor_script(
        &repo,
        "q3-capture.sh",
        &format!("#!/bin/sh\ncp \"$1\" '{}'\n", captured.display()),
    );
    let rebase = run_libra_env(
        &["rebase", "-i", "--autosquash", "HEAD~2"],
        &repo,
        &[("GIT_SEQUENCE_EDITOR", &editor)],
    );
    assert_eq!(
        rebase.status.code(),
        Some(0),
        "Q3 rebase -i --autosquash: {}",
        String::from_utf8_lossy(&rebase.stderr)
    );
    let todo = fs::read_to_string(&captured).expect("Q3 todo");
    assert!(
        todo.contains("squash ") && todo.contains(&a[..7.min(a.len())]),
        "Q3 todo must mark the squash commit: {todo}"
    );
    let message = last_commit_message(&repo);
    assert!(
        message.contains("A") && (message.contains("squash") || message.contains("A body")),
        "Q3 final message must keep A and the squash body: {message}"
    );
    let log_out = run_libra(&["log", "--oneline"], &repo);
    let log = String::from_utf8_lossy(&log_out.stdout);
    assert!(
        !log.contains("squash!"),
        "Q3 must fold the squash commit: {log}"
    );
}

#[test]
#[serial(cwd)]
fn commit_fixup_message_and_prefix_errors() {
    let repo = tempdir().unwrap();
    init_repo(repo.path());
    write_and_add(repo.path(), "a", "a\n");
    commit(repo.path(), "target subject");
    let target = head_commit(repo.path());
    write_and_add(repo.path(), "s", "s\n");

    for prefix in ["amend", "reword"] {
        let out = run_libra(
            &["commit", "-m", "x", &format!("--fixup={prefix}:{target}")],
            repo.path(),
        );
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!(
                "options '-m' and '--fixup:{prefix}' cannot be used together"
            )),
            "{stderr}"
        );
    }
    let unknown = run_libra(&["commit", &format!("--fixup=bogus:{target}")], repo.path());
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("unknown option: --fixup=bogus:"));
}

/// CS-06 AC1–AC8 (#764, #791): `--squash` combined with `-F`, `-m`, bare editor,
/// `-C <d>`, `-C <c>` (identical raw arg string), `-c <d>` (editor), `--fixup`
/// conflict (`LBR-CLI-002` + SNAP-EQ), and `--squash HEAD -C <HEAD_full_OID>`
/// (same commit, different raw arg strings per Git `builtin/commit.c:790-791`).
///
/// Expected MSG byte constants match upstream Git (`builtin/commit.c:784-801` +
/// `stripspace`) for each combination:
/// - AC1: `git commit --squash <c> -F <file>` -> `"squash! target subject\n\n<file>"`
/// - AC2: `git commit --squash <c> -m a -m b` -> `"squash! target subject\n\na\n\nb"`
/// - AC3: `GIT_EDITOR=... git commit --squash <c>` -> `"squash! target subject\n\nextra"`
/// - AC4: `git commit --squash <c> -C <d>` -> `"squash! target subject\n\nd subject\n\nd body"`
/// - AC5: `git commit --squash <c> -C <c>` -> `"squash! target subject\n\ntarget body"`
/// - AC6: `GIT_EDITOR=... git commit --squash <c> -c <d>` -> `"squash! target subject\n\nd subject\n\nd body\n\nextra"`
/// - AC8: `git commit --squash HEAD -C <HEAD_OID>` -> `"squash! d subject\n\nd subject\n\nd body"`
#[cfg(unix)]
#[tokio::test]
async fn commit_squash_message_sources_and_editor() {
    fn head_msg_exact(repo: &Path, base_env: &[(&str, &str)]) -> String {
        let out = run_libra_env(&["cat-file", "commit", "HEAD"], repo, base_env);
        assert_eq!(
            out.status.code(),
            Some(0),
            "cat-file commit HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = String::from_utf8(out.stdout).expect("utf8 commit object");
        let (_, body) = raw
            .split_once("\n\n")
            .expect("commit object contains header/body separator");
        body.strip_suffix('\n').unwrap_or(body).to_string()
    }

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    let global_db = temp.path().join("global.db");
    let system_db = temp.path().join("system.db");
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let base_env: Vec<(&str, &str)> = vec![
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];

    fs::create_dir_all(&repo).unwrap();
    assert!(run_libra_env(&["init"], &repo, &base_env).status.success());
    assert!(
        run_libra_env(&["config", "user.name", "Test User"], &repo, &base_env)
            .status
            .success()
    );
    assert!(
        run_libra_env(
            &["config", "user.email", "test@example.com"],
            &repo,
            &base_env
        )
        .status
        .success()
    );

    // Seed target commit `c` (multiline) and second commit `d` (multiline).
    fs::write(repo.join("f.txt"), "v1\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    assert!(
        run_libra_env(
            &[
                "commit",
                "--no-verify",
                "-m",
                "target subject\n\ntarget body"
            ],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    let c_oid =
        String::from_utf8_lossy(&run_libra_env(&["rev-parse", "HEAD"], &repo, &base_env).stdout)
            .trim()
            .to_string();

    fs::write(repo.join("f.txt"), "v2\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    assert!(
        run_libra_env(
            &["commit", "--no-verify", "-m", "d subject\n\nd body"],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    let d_oid =
        String::from_utf8_lossy(&run_libra_env(&["rev-parse", "HEAD"], &repo, &base_env).stdout)
            .trim()
            .to_string();

    let append_editor = write_editor_script(
        temp.path(),
        "append-extra.sh",
        "#!/bin/sh\nprintf 'extra\\n' >> \"$1\"\n",
    );

    // AC8 first while HEAD is `d`: `--squash HEAD -C <d_oid>` (same commit, different raw strings).
    fs::write(repo.join("f.txt"), "ac8\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let out_ac8 = run_libra_env(
        &["commit", "--no-verify", "--squash", "HEAD", "-C", &d_oid],
        &repo,
        &base_env,
    );
    assert_eq!(
        out_ac8.status.code(),
        Some(0),
        "AC8 failed: {}",
        String::from_utf8_lossy(&out_ac8.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! d subject\n\nd subject\n\nd body",
        "AC8: different raw arg strings for same commit must take full squash! <subject> branch"
    );

    // AC1: `--squash <c> -F <file>`
    let msg_file = temp.path().join("squash-msg.txt");
    fs::write(&msg_file, "from file line 1\nfrom file line 2\n").unwrap();
    let msg_file_s = msg_file.to_string_lossy().into_owned();
    fs::write(repo.join("f.txt"), "ac1\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let out_ac1 = run_libra_env(
        &[
            "commit",
            "--no-verify",
            "--squash",
            &c_oid,
            "-F",
            &msg_file_s,
        ],
        &repo,
        &base_env,
    );
    assert_eq!(
        out_ac1.status.code(),
        Some(0),
        "AC1 failed: {}",
        String::from_utf8_lossy(&out_ac1.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\nfrom file line 1\nfrom file line 2",
        "AC1 mismatch"
    );

    // AC2: `--squash <c> -m a -m b`
    fs::write(repo.join("f.txt"), "ac2\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let out_ac2 = run_libra_env(
        &[
            "commit",
            "--no-verify",
            "--squash",
            &c_oid,
            "-m",
            "a",
            "-m",
            "b",
        ],
        &repo,
        &base_env,
    );
    assert_eq!(
        out_ac2.status.code(),
        Some(0),
        "AC2 failed: {}",
        String::from_utf8_lossy(&out_ac2.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\na\n\nb",
        "AC2 mismatch"
    );

    // AC3: bare `--squash <c>` opens editor and writes back edited body.
    fs::write(repo.join("f.txt"), "ac3\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let mut env_ac3 = base_env.clone();
    env_ac3.push(("GIT_EDITOR", &append_editor));
    let out_ac3 = run_libra_env(
        &["commit", "--no-verify", "--squash", &c_oid],
        &repo,
        &env_ac3,
    );
    assert_eq!(
        out_ac3.status.code(),
        Some(0),
        "AC3 failed: {}",
        String::from_utf8_lossy(&out_ac3.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\nextra",
        "AC3 mismatch"
    );

    // AC4: `--squash <c> -C <d>`
    fs::write(repo.join("f.txt"), "ac4\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let out_ac4 = run_libra_env(
        &["commit", "--no-verify", "--squash", &c_oid, "-C", &d_oid],
        &repo,
        &base_env,
    );
    assert_eq!(
        out_ac4.status.code(),
        Some(0),
        "AC4 failed: {}",
        String::from_utf8_lossy(&out_ac4.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\nd subject\n\nd body",
        "AC4 mismatch"
    );

    // AC5: `--squash <c> -C <c>` (identical raw arg string -> does not duplicate subject).
    fs::write(repo.join("f.txt"), "ac5\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let out_ac5 = run_libra_env(
        &["commit", "--no-verify", "--squash", &c_oid, "-C", &c_oid],
        &repo,
        &base_env,
    );
    assert_eq!(
        out_ac5.status.code(),
        Some(0),
        "AC5 failed: {}",
        String::from_utf8_lossy(&out_ac5.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\ntarget body",
        "AC5 mismatch"
    );

    // AC6: `--squash <c> -c <d>` opens editor and writes back edited body.
    fs::write(repo.join("f.txt"), "ac6\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let mut env_ac6 = base_env.clone();
    env_ac6.push(("GIT_EDITOR", &append_editor));
    let out_ac6 = run_libra_env(
        &["commit", "--no-verify", "--squash", &c_oid, "-c", &d_oid],
        &repo,
        &env_ac6,
    );
    assert_eq!(
        out_ac6.status.code(),
        Some(0),
        "AC6 failed: {}",
        String::from_utf8_lossy(&out_ac6.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo, &base_env),
        "squash! target subject\n\nd subject\n\nd body\n\nextra",
        "AC6 mismatch"
    );

    // AC7: `--squash` + `--fixup` fails with `LBR-CLI-002` and V-6 SNAP-EQ.
    fs::write(repo.join("f.txt"), "ac7\n").unwrap();
    assert!(
        run_libra_env(&["add", "f.txt"], &repo, &base_env)
            .status
            .success()
    );
    let head_before =
        String::from_utf8_lossy(&run_libra_env(&["rev-parse", "HEAD"], &repo, &base_env).stdout)
            .trim()
            .to_string();
    #[cfg(feature = "storage-sqlite")]
    let snap_before = if repo.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo)
                .await
                .expect("capture snap before AC7"),
        )
    } else {
        None
    };
    let mut env_ac7 = base_env.clone();
    env_ac7.push(("LIBRA_ERROR_JSON", "1"));
    let out_ac7 = run_libra_env(
        &["commit", "--squash", &c_oid, "--fixup", &c_oid],
        &repo,
        &env_ac7,
    );
    assert!(!out_ac7.status.success(), "AC7 must fail");
    let stderr_ac7 = String::from_utf8_lossy(&out_ac7.stderr);
    assert!(
        stderr_ac7.contains("LBR-CLI-002"),
        "AC7 expected LBR-CLI-002, got:\n{stderr_ac7}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_env(&["rev-parse", "HEAD"], &repo, &base_env).stdout)
            .trim(),
        head_before,
        "AC7 must not move HEAD"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(&repo)
            .await
            .expect("capture snap after AC7");
        super::snapshot::assert_snap_eq(
            &before,
            &after,
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        );
    }
}

/// CS-07 (`--fixup=amend:<t>` and `--fixup=reword:<t>`).
///
/// Expected MSG byte constants match upstream Git (`builtin/commit.c:739-751,825-855,1378-1410`
/// @ `6de20f6092`, `prepare_amend_commit` `%B` vs `%b` branches, plus `stripspace` after editor
/// appends `edited\n` to `COMMIT_EDITMSG`):
/// - AC1 / AC3 (`t` = `"target subject\n\nbody"`):
///   `"amend! target subject\n\ntarget subject\n\nbody\n\nedited"`
/// - AC6 (`t2` = `"amend! target subject\n\ntarget subject\n\nbody"`, `%b` branch skips `amend! ` line):
///   `"amend! amend! target subject\n\ntarget subject\n\nbody\n\nedited"`
#[cfg(unix)]
#[tokio::test]
async fn commit_fixup_amend_and_reword() {
    fn run_isolated(
        args: &[&str],
        repo: &Path,
        home: &Path,
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let config_home = home.join(".config");
        fs::create_dir_all(&config_home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(repo)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home.join(".libra/system-config.db"),
            )
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .env_remove("EDITOR")
            .env_remove("VISUAL")
            .env_remove("GIT_EDITOR");
        for (k, v) in extra_env {
            command.env(k, v);
        }
        // Private HOME must be restored after any dynamic `extra_env` key.
        command.env("HOME", home).env("USERPROFILE", home);
        command.output().unwrap()
    }

    fn head_msg_exact(repo: &Path, home: &Path) -> String {
        let out = run_isolated(&["cat-file", "commit", "HEAD"], repo, home, &[]);
        assert!(
            out.status.success(),
            "cat-file commit HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = String::from_utf8(out.stdout).expect("utf8 commit object");
        let (_, body) = raw
            .split_once("\n\n")
            .expect("commit object contains header/body separator");
        body.strip_suffix('\n').unwrap_or(body).to_string()
    }

    fn setup_fixup_repo(
        stage_s: bool,
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        std::path::PathBuf,
        String,
        String,
    ) {
        let temp = tempdir().unwrap();
        let home = temp.path().join("home");
        let repo = temp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            run_isolated(&["init", "--vault", "false"], &repo, &home, &[])
                .status
                .success()
        );
        assert!(
            run_isolated(&["config", "user.name", "Test User"], &repo, &home, &[])
                .status
                .success()
        );
        assert!(
            run_isolated(
                &["config", "user.email", "test@example.com"],
                &repo,
                &home,
                &[],
            )
            .status
            .success()
        );
        fs::write(repo.join("s"), "S0\n").unwrap();
        fs::write(repo.join("w"), "W0\n").unwrap();
        assert!(
            run_isolated(&["add", "s", "w"], &repo, &home, &[])
                .status
                .success()
        );
        assert!(
            run_isolated(
                &["commit", "--no-verify", "-m", "target subject\n\nbody"],
                &repo,
                &home,
                &[],
            )
            .status
            .success()
        );
        let t_oid = String::from_utf8_lossy(
            &run_isolated(&["rev-parse", "HEAD"], &repo, &home, &[]).stdout,
        )
        .trim()
        .to_string();
        if stage_s {
            fs::write(repo.join("s"), "S_STAGED\n").unwrap();
            assert!(
                run_isolated(&["add", "s"], &repo, &home, &[])
                    .status
                    .success()
            );
            fs::write(repo.join("w"), "W_UNSTAGED\n").unwrap();
        }
        let editor = write_editor_script(
            temp.path(),
            "append-edited.sh",
            "#!/bin/sh\nprintf 'edited\\n' >> \"$1\"\n",
        );
        (temp, repo, home, t_oid, editor)
    }

    const EXPECTED_AMEND_MSG: &str = "amend! target subject\n\ntarget subject\n\nbody\n\nedited";
    const EXPECTED_AMEND_OF_AMEND_MSG: &str =
        "amend! amend! target subject\n\ntarget subject\n\nbody\n\nedited";

    // AC1 & AC2: `--fixup=amend:<t>` commits staged `s` with expected amend! message.
    let (_tmp1, repo1, home1, t1, editor1) = setup_fixup_repo(true);
    let amend_flag1 = format!("--fixup=amend:{t1}");
    let ac1 = run_isolated(
        &["commit", "--no-verify", &amend_flag1],
        &repo1,
        &home1,
        &[("GIT_EDITOR", &editor1)],
    );
    assert!(
        ac1.status.success(),
        "AC1 failed: {}",
        String::from_utf8_lossy(&ac1.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo1, &home1),
        EXPECTED_AMEND_MSG,
        "AC1 MSG mismatch"
    );
    let head_s = run_isolated(&["cat-file", "-p", "HEAD:s"], &repo1, &home1, &[]);
    assert!(head_s.status.success());
    assert_eq!(
        String::from_utf8_lossy(&head_s.stdout),
        "S_STAGED\n",
        "AC2: amend: commit tree must contain staged `s`"
    );

    // AC3, AC4, AC5: `--fixup=reword:<t>` commits HEAD tree with expected amend! message and SNAP-Δ.
    let (_tmp2, repo2, home2, t2_target, editor2) = setup_fixup_repo(true);
    let head_tree_before = String::from_utf8_lossy(
        &run_isolated(&["rev-parse", "HEAD^{tree}"], &repo2, &home2, &[]).stdout,
    )
    .trim()
    .to_string();
    #[cfg(feature = "storage-sqlite")]
    let snap_before = if repo2.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo2)
                .await
                .expect("capture snap before AC5"),
        )
    } else {
        None
    };

    let reword_flag = format!("--fixup=reword:{t2_target}");
    let ac3 = run_isolated(
        &["commit", "--no-verify", &reword_flag],
        &repo2,
        &home2,
        &[("GIT_EDITOR", &editor2)],
    );
    assert!(
        ac3.status.success(),
        "AC3 failed: {}",
        String::from_utf8_lossy(&ac3.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo2, &home2),
        EXPECTED_AMEND_MSG,
        "AC3 MSG mismatch"
    );
    let head_tree_after = String::from_utf8_lossy(
        &run_isolated(&["rev-parse", "HEAD^{tree}"], &repo2, &home2, &[]).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        head_tree_after, head_tree_before,
        "AC4: reword: commit tree must equal original HEAD tree"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_before {
        let after = super::snapshot::capture_snapshot(&repo2)
            .await
            .expect("capture snap after AC5");
        assert_eq!(
            after.index, before.index,
            "AC5: index must be completely unchanged"
        );
        assert_eq!(
            after.worktree, before.worktree,
            "AC5: worktree must be completely unchanged"
        );
        assert_eq!(
            after.config_kv, before.config_kv,
            "AC5: config_kv unchanged"
        );
        assert_eq!(after.notes, before.notes, "AC5: notes unchanged");
        assert_eq!(
            after.pack_files, before.pack_files,
            "AC5: pack_files unchanged"
        );
    }

    // AC6: target `t2` whose subject already starts with `amend! ` uses `%b` branch.
    let (_tmp3, repo3, home3, _t3, editor3) = setup_fixup_repo(false);
    assert!(
        run_isolated(
            &[
                "commit",
                "--no-verify",
                "--allow-empty",
                "-m",
                "amend! target subject\n\ntarget subject\n\nbody",
            ],
            &repo3,
            &home3,
            &[],
        )
        .status
        .success()
    );
    let amend_target_oid =
        String::from_utf8_lossy(&run_isolated(&["rev-parse", "HEAD"], &repo3, &home3, &[]).stdout)
            .trim()
            .to_string();
    let amend_t2_flag = format!("--fixup=amend:{amend_target_oid}");
    let ac6 = run_isolated(
        &["commit", "--no-verify", &amend_t2_flag],
        &repo3,
        &home3,
        &[("GIT_EDITOR", &editor3)],
    );
    assert!(
        ac6.status.success(),
        "AC6 failed: {}",
        String::from_utf8_lossy(&ac6.stderr)
    );
    assert_eq!(
        head_msg_exact(&repo3, &home3),
        EXPECTED_AMEND_OF_AMEND_MSG,
        "AC6: amend! target must use %b branch without duplicating amend! subject"
    );

    // AC7: `--fixup=amend:<t>` in repo with NO staged changes succeeds (allow_empty) with HEAD tree.
    let (_tmp4, repo4, home4, t4, editor4) = setup_fixup_repo(false);
    let tree_before4 = String::from_utf8_lossy(
        &run_isolated(&["rev-parse", "HEAD^{tree}"], &repo4, &home4, &[]).stdout,
    )
    .trim()
    .to_string();
    let amend_flag4 = format!("--fixup=amend:{t4}");
    let ac7 = run_isolated(
        &["commit", "--no-verify", &amend_flag4],
        &repo4,
        &home4,
        &[("GIT_EDITOR", &editor4)],
    );
    assert!(
        ac7.status.success(),
        "AC7 failed: {}",
        String::from_utf8_lossy(&ac7.stderr)
    );
    let tree_after4 = String::from_utf8_lossy(
        &run_isolated(&["rev-parse", "HEAD^{tree}"], &repo4, &home4, &[]).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        tree_after4, tree_before4,
        "AC7: empty amend: commit tree must equal original HEAD tree"
    );
}

#[tokio::test]
async fn commit_fixup_reword_conflicts() {
    fn run_isolated(args: &[&str], repo: &Path, home: &Path) -> std::process::Output {
        let config_home = home.join(".config");
        fs::create_dir_all(&config_home).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(repo)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
            .env(
                "LIBRA_CONFIG_SYSTEM_DB",
                home.join(".libra/system-config.db"),
            )
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .env_remove("EDITOR")
            .env_remove("VISUAL")
            .env_remove("GIT_EDITOR");
        command.output().unwrap()
    }

    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert!(
        run_isolated(&["init", "--vault", "false"], &repo, &home)
            .status
            .success()
    );
    assert!(
        run_isolated(&["config", "user.name", "Test User"], &repo, &home)
            .status
            .success()
    );
    assert!(
        run_isolated(&["config", "user.email", "test@example.com"], &repo, &home)
            .status
            .success()
    );
    fs::write(repo.join("a"), "A0\n").unwrap();
    fs::write(repo.join("s"), "S0\n").unwrap();
    assert!(
        run_isolated(&["add", "a", "s"], &repo, &home)
            .status
            .success()
    );
    assert!(
        run_isolated(
            &["commit", "--no-verify", "-m", "target subject\n\nbody"],
            &repo,
            &home,
        )
        .status
        .success()
    );
    let t_oid = String::from_utf8_lossy(&run_isolated(&["rev-parse", "HEAD"], &repo, &home).stdout)
        .trim()
        .to_string();
    fs::write(repo.join("s"), "S1\n").unwrap();
    assert!(run_isolated(&["add", "s"], &repo, &home).status.success());

    let reword_flag = format!("--fixup=reword:{t_oid}");
    const STAGING_CONFLICT: &str = "reword option of '--fixup' and '--patch/--interactive/--all/--include/--only' cannot be used together";
    const PATH_CONFLICT: &str = "reword option of '--fixup' and path 'a' cannot be used together";

    for (label, args, expected_stderr) in [
        (
            "AC1 --all",
            vec!["commit", &reword_flag, "--all"],
            STAGING_CONFLICT,
        ),
        (
            "AC2 --include",
            vec!["commit", &reword_flag, "--include"],
            STAGING_CONFLICT,
        ),
        (
            "AC3 --only",
            vec!["commit", &reword_flag, "--only"],
            STAGING_CONFLICT,
        ),
        (
            "AC4 --interactive",
            vec!["commit", &reword_flag, "--interactive"],
            STAGING_CONFLICT,
        ),
        (
            "AC5 --patch",
            vec!["commit", &reword_flag, "--patch"],
            STAGING_CONFLICT,
        ),
        (
            "AC6 -- a",
            vec!["commit", &reword_flag, "--", "a"],
            PATH_CONFLICT,
        ),
        // AC7: Git checks pathspecs BEFORE staging flags (`builtin/commit.c:1302-1303`).
        (
            "AC7 --all -- a",
            vec!["commit", &reword_flag, "--all", "--", "a"],
            PATH_CONFLICT,
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_pre = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap pre"),
            )
        } else {
            None
        };
        let out = run_isolated(&args, &repo, &home);
        assert!(!out.status.success(), "{label} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_stderr),
            "{label}: expected stderr containing {expected_stderr:?}, got:\n{stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        if let Some(before) = snap_pre {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap post");
            super::snapshot::assert_snap_eq(
                &before,
                &after,
                &super::snapshot::SnapCompareOptions::failed_command("commit"),
            );
        }
    }

    // AC8: in-progress conflict merge refuses `--fixup=reword:<t>`.
    let temp_m = tempdir().unwrap();
    let home_m = temp_m.path().join("home");
    let repo_m = temp_m.path().join("repo");
    fs::create_dir_all(&repo_m).unwrap();
    assert!(
        run_isolated(&["init", "--vault", "false"], &repo_m, &home_m)
            .status
            .success()
    );
    assert!(
        run_isolated(&["config", "user.name", "Test User"], &repo_m, &home_m)
            .status
            .success()
    );
    assert!(
        run_isolated(
            &["config", "user.email", "test@example.com"],
            &repo_m,
            &home_m
        )
        .status
        .success()
    );
    fs::write(repo_m.join("c.txt"), "base\n").unwrap();
    assert!(
        run_isolated(&["add", "c.txt"], &repo_m, &home_m)
            .status
            .success()
    );
    assert!(
        run_isolated(&["commit", "--no-verify", "-m", "base"], &repo_m, &home_m)
            .status
            .success()
    );
    let base_oid =
        String::from_utf8_lossy(&run_isolated(&["rev-parse", "HEAD"], &repo_m, &home_m).stdout)
            .trim()
            .to_string();
    assert!(
        run_isolated(&["branch", "side"], &repo_m, &home_m)
            .status
            .success()
    );
    fs::write(repo_m.join("c.txt"), "main-side\n").unwrap();
    assert!(
        run_isolated(&["add", "c.txt"], &repo_m, &home_m)
            .status
            .success()
    );
    assert!(
        run_isolated(
            &["commit", "--no-verify", "-m", "main edit"],
            &repo_m,
            &home_m
        )
        .status
        .success()
    );
    assert!(
        run_isolated(&["switch", "side"], &repo_m, &home_m)
            .status
            .success()
    );
    fs::write(repo_m.join("c.txt"), "branch-side\n").unwrap();
    assert!(
        run_isolated(&["add", "c.txt"], &repo_m, &home_m)
            .status
            .success()
    );
    assert!(
        run_isolated(
            &["commit", "--no-verify", "-m", "side edit"],
            &repo_m,
            &home_m
        )
        .status
        .success()
    );
    assert!(
        run_isolated(&["switch", "main"], &repo_m, &home_m)
            .status
            .success()
    );
    let merge_out = run_isolated(&["merge", "side"], &repo_m, &home_m);
    assert!(!merge_out.status.success(), "expected merge conflict");
    // Resolve conflict and stage so index is clean while MERGE_HEAD / merge-state remains active.
    fs::write(repo_m.join("c.txt"), "resolved\n").unwrap();
    assert!(
        run_isolated(&["add", "c.txt"], &repo_m, &home_m)
            .status
            .success()
    );

    #[cfg(feature = "storage-sqlite")]
    let snap_m = if repo_m.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo_m)
                .await
                .expect("snap pre AC8"),
        )
    } else {
        None
    };
    let reword_base = format!("--fixup=reword:{base_oid}");
    let ac8 = run_isolated(&["commit", &reword_base], &repo_m, &home_m);
    assert!(!ac8.status.success(), "AC8 must fail during merge");
    let stderr_ac8 = String::from_utf8_lossy(&ac8.stderr);
    assert!(
        stderr_ac8.contains("You are in the middle of a merge -- cannot reword."),
        "AC8 unexpected stderr:\n{stderr_ac8}"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_m {
        let after = super::snapshot::capture_snapshot(&repo_m)
            .await
            .expect("snap post AC8");
        super::snapshot::assert_snap_eq(
            &before,
            &after,
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        );
    }
}

/// CSN-11 (#789 / `TC-0966` & `TC-0967`, `t/t7500-commit-template-squash-signoff.sh#37-#38`):
/// `--fixup=amend:<c>` and `--fixup=reword:<c>` abort with
/// `Aborting commit due to empty commit message body.` when only the
/// `amend! <subject>` line remains (or body is whitespace / `Signed-off-by:` only),
/// succeed when `--allow-empty-message` is provided, and keep plain `--fixup=<c>`
/// working with one-line `fixup! <subject>`.
#[cfg(unix)]
#[tokio::test]
async fn commit_fixup_amend_empty_body_rejected_unless_allow_empty_message_tc0966_tc0967() {
    fn head_msg_exact(repo: &Path) -> String {
        let out = run_libra(&["cat-file", "commit", "HEAD"], repo);
        assert!(
            out.status.success(),
            "cat-file commit HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = String::from_utf8(out.stdout).expect("utf8 commit object");
        let (_, body) = raw
            .split_once("\n\n")
            .expect("commit object contains header/body separator");
        body.strip_suffix('\n').unwrap_or(body).to_string()
    }

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    write_and_add(&repo, "file.txt", "v1\n");
    commit(&repo, "target message subject line\n\noriginal body");
    let target = head_commit(&repo);

    // Stage a change for `--fixup=amend:` tests.
    write_and_add(&repo, "file.txt", "v2\n");
    let head_before = head_commit(&repo);

    let only_amend_ed = write_editor_script(
        temp.path(),
        "only-amend.sh",
        "#!/bin/sh\nprintf 'amend! target message subject line\\n' > \"$1\"\n",
    );
    let whitespace_body_ed = write_editor_script(
        temp.path(),
        "ws-body.sh",
        "#!/bin/sh\nprintf 'amend! target message subject line\\n\\n   \\n' > \"$1\"\n",
    );
    let signoff_only_body_ed = write_editor_script(
        temp.path(),
        "sob-body.sh",
        "#!/bin/sh\nprintf 'amend! target message subject line\\n\\nSigned-off-by: Test User <test@example.com>\\n' > \"$1\"\n",
    );

    let amend_flag = format!("--fixup=amend:{target}");
    let reword_flag = format!("--fixup=reword:{target}");

    // AC1 (`TC-0966`): empty, whitespace-only, and Signed-off-by-only amend!/reword! bodies abort.
    for (label, flag, editor) in [
        (
            "amend empty body",
            amend_flag.as_str(),
            only_amend_ed.as_str(),
        ),
        (
            "amend whitespace body",
            amend_flag.as_str(),
            whitespace_body_ed.as_str(),
        ),
        (
            "amend signoff-only body",
            amend_flag.as_str(),
            signoff_only_body_ed.as_str(),
        ),
        (
            "reword empty body",
            reword_flag.as_str(),
            only_amend_ed.as_str(),
        ),
    ] {
        #[cfg(feature = "storage-sqlite")]
        let snap_before = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap before"),
            )
        } else {
            None
        };

        let out = run_libra_env(
            &["commit", "--no-verify", flag],
            &repo,
            &[("GIT_EDITOR", editor)],
        );
        assert!(
            !out.status.success(),
            "{label} must abort without --allow-empty-message"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Aborting commit due to empty commit message body."),
            "{label}: expected Git empty-body abort message, got:\n{stderr}"
        );
        assert!(
            stderr.contains("LBR-REPO-003"),
            "{label}: expected LBR-REPO-003, got:\n{stderr}"
        );
        assert_eq!(
            head_commit(&repo),
            head_before,
            "{label}: HEAD must remain unchanged"
        );

        #[cfg(feature = "storage-sqlite")]
        if let Some(before) = snap_before {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap after");
            super::snapshot::assert_snap_eq(
                &before,
                &after,
                &super::snapshot::SnapCompareOptions::failed_command("commit"),
            );
        }
    }

    // AC2 (`TC-0967`): `--allow-empty-message` allows one-line `amend! <subject>` for both `amend:` and `reword:`.
    let allow_reword = run_libra_env(
        &[
            "commit",
            "--no-verify",
            &reword_flag,
            "--allow-empty-message",
        ],
        &repo,
        &[("GIT_EDITOR", &only_amend_ed)],
    );
    assert_eq!(
        allow_reword.status.code(),
        Some(0),
        "reword: with --allow-empty-message must succeed: {}",
        String::from_utf8_lossy(&allow_reword.stderr)
    );
    assert_eq!(head_msg_exact(&repo), "amend! target message subject line");

    let allow_amend = run_libra_env(
        &[
            "commit",
            "--no-verify",
            &amend_flag,
            "--allow-empty-message",
        ],
        &repo,
        &[("GIT_EDITOR", &only_amend_ed)],
    );
    assert_eq!(
        allow_amend.status.code(),
        Some(0),
        "TC-0967 amend: with --allow-empty-message must succeed: {}",
        String::from_utf8_lossy(&allow_amend.stderr)
    );
    assert_eq!(head_msg_exact(&repo), "amend! target message subject line");

    // AC4: plain `--fixup=<target>` still commits one-line `fixup! <subject>` without `--allow-empty-message`.
    write_and_add(&repo, "file.txt", "v3\n");
    let plain_fixup = run_libra(&["commit", "--no-verify", "--fixup", &target], &repo);
    assert_eq!(
        plain_fixup.status.code(),
        Some(0),
        "plain --fixup must continue to allow one-line fixup!: {}",
        String::from_utf8_lossy(&plain_fixup.stderr)
    );
    assert_eq!(head_msg_exact(&repo), "fixup! target message subject line");
}
