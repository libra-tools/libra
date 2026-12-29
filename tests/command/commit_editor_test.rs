//! Editor, cleanup-mode, and template behavior for `libra commit` (Batch 0).
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Editor launch is exercised with a tiny script editor (no TTY needed for an
//! *explicitly configured* editor); the `vi` fallback path is exercised by
//! clearing all editor env vars in a non-TTY subprocess.

use std::{fs, path::Path, process::Command};

use tempfile::tempdir;

fn run_libra_env_at(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    env: &[(&str, &str)],
) -> std::process::Output {
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("GIT_EDITOR")
        .env_remove("VISUAL")
        .env_remove("EDITOR");
    for (k, v) in env {
        command.env(k, v);
    }
    // Re-assert the private home after the dynamic keys so no caller can
    // leak the ambient HOME into the isolated launcher.
    command.env("HOME", home).env("USERPROFILE", home);
    command.output().unwrap()
}

fn run_libra_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> std::process::Output {
    run_libra_env_at(args, cwd, &cwd.join(".libra-test-home"), env)
}

fn run_libra(args: &[&str], cwd: &Path) -> std::process::Output {
    run_libra_env(args, cwd, &[])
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

fn stage_file(repo: &Path, name: &str, content: &str) {
    fs::write(repo.join(name), content).unwrap();
    assert!(
        run_libra(&["add", name], repo).status.success(),
        "add failed"
    );
}

/// Write a `#!/bin/sh` editor script that writes `body` to its last argument
/// (the COMMIT_EDITMSG path), make it executable, and return its absolute path.
#[cfg(unix)]
fn write_editor_script(dir: &Path, name: &str, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\nprintf '%s' '{body}' > \"$1\"\n")).unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

fn last_commit_message(repo: &Path) -> String {
    let out = run_libra(&["log", "-1"], repo);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[cfg(unix)]
#[test]
fn editor_launched_when_no_message_and_writes_message() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let editor = write_editor_script(temp.path(), "ed.sh", "editor subject\\n");

    let out = run_libra_env(&["commit"], &repo, &[("EDITOR", &editor)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "editor commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("editor subject"),
        "commit should use the editor-written message"
    );
}

#[cfg(unix)]
#[test]
fn editor_priority_visual_over_editor() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let visual = write_editor_script(temp.path(), "visual.sh", "from-visual\\n");
    let editor = write_editor_script(temp.path(), "editor.sh", "from-editor\\n");

    let out = run_libra_env(
        &["commit"],
        &repo,
        &[("VISUAL", &visual), ("EDITOR", &editor)],
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(
        last_commit_message(&repo).contains("from-visual"),
        "VISUAL should take precedence over EDITOR"
    );
}

#[cfg(unix)]
#[test]
fn edit_flag_uses_message_as_initial_then_edits() {
    // --edit launches the editor even with -m; here the script overwrites it.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let editor = write_editor_script(temp.path(), "ed.sh", "edited-final\\n");

    let out = run_libra_env(
        &["commit", "-e", "-m", "initial"],
        &repo,
        &[("EDITOR", &editor)],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "edit commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(last_commit_message(&repo).contains("edited-final"));
}

#[cfg(unix)]
#[test]
fn editor_nonzero_exit_aborts_with_128() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    // `false` exits non-zero without writing the file.
    let out = run_libra_env(&["commit"], &repo, &[("EDITOR", "false")]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "editor failure must abort with 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn no_edit_coexists_with_message_flag() {
    // --no-edit is now allowed outside --amend and may carry -m.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit", "--no-edit", "-m", "msg via no-edit"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "--no-edit with -m must commit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(last_commit_message(&repo).contains("msg via no-edit"));
}

#[test]
fn bare_no_edit_without_message_source_errors_128() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit", "--no-edit"], &repo);
    assert_eq!(
        out.status.code(),
        Some(128),
        "bare --no-edit with no message must error 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn non_tty_without_editor_errors_no_hang() {
    // No editor env (cleared) + non-TTY subprocess → must error, not hang.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit"], &repo);
    assert_ne!(
        out.status.code(),
        Some(0),
        "must not succeed without a message"
    );
}

#[test]
fn edit_conflicts_with_no_edit_exits_129() {
    // Libra maps clap parse errors to 129 (classify_parse_error), not clap's
    // native 2.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit", "-e", "--no-edit", "-m", "x"], &repo);
    assert_eq!(
        out.status.code(),
        Some(129),
        "--edit conflicts with --no-edit (clap parse error → 129 in Libra)"
    );
}

#[test]
fn invalid_cleanup_mode_exits_129() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit", "--cleanup=bogus", "-m", "x"], &repo);
    assert_eq!(
        out.status.code(),
        Some(129),
        "invalid --cleanup mode → exit 129 (Libra maps clap errors to 129)"
    );
}

#[test]
fn cleanup_verbatim_keeps_comment_lines() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(
        &["commit", "--cleanup=verbatim", "-m", "#issue-1\nkeep me"],
        &repo,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "verbatim commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("#issue-1"),
        "--cleanup=verbatim must keep the # line"
    );
}

#[test]
fn cleanup_strip_drops_comment_lines() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(
        &["commit", "--cleanup=strip", "-m", "subject\n# a comment"],
        &repo,
    );
    assert_eq!(out.status.code(), Some(0));
    let msg = last_commit_message(&repo);
    assert!(msg.contains("subject") && !msg.contains("# a comment"));
}

#[test]
fn cleanup_config_default_strips_comment_lines() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    assert!(
        run_libra(&["config", "commit.cleanup", "strip"], &repo)
            .status
            .success()
    );
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(&["commit", "-m", "subject\n# configured comment"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "configured cleanup commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg = last_commit_message(&repo);
    assert!(
        msg.contains("subject") && !msg.contains("# configured comment"),
        "commit.cleanup=strip should drop comments by default: {msg}"
    );
}

#[test]
fn cleanup_flag_overrides_config() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    assert!(
        run_libra(&["config", "commit.cleanup", "strip"], &repo)
            .status
            .success()
    );
    stage_file(&repo, "a.txt", "x\n");

    let out = run_libra(
        &[
            "commit",
            "--cleanup=verbatim",
            "-m",
            "subject\n# explicit comment",
        ],
        &repo,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "explicit cleanup commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("# explicit comment"),
        "--cleanup=verbatim should override commit.cleanup=strip"
    );
}

#[test]
fn template_t_flag_loads_initial_content() {
    // -t supplies the initial message; with --no-edit it is used directly.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated subject\n").unwrap();

    let out = run_libra(&["commit", "--no-edit", "-t", tpl.to_str().unwrap()], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "template commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(last_commit_message(&repo).contains("templated subject"));
}

#[cfg(unix)]
#[test]
fn template_seeds_editor_and_edited_message_is_committed() {
    // -t seeds the editor buffer; an editor that rewrites the message commits
    // the edited content (and does NOT trigger the unedited-template abort).
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated subject\n").unwrap();
    let editor = write_editor_script(temp.path(), "ed.sh", "brand new message\\n");

    let out = run_libra_env(
        &["commit", "-t", tpl.to_str().unwrap()],
        &repo,
        &[("EDITOR", &editor)],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "templated editor commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let message = last_commit_message(&repo);
    assert!(
        message.contains("brand new message"),
        "the edited message should be committed: {message}"
    );
    assert!(
        !message.contains("templated subject"),
        "the template was replaced by the edit: {message}"
    );
}

#[cfg(unix)]
#[test]
fn template_overrides_amend_parent_message_with_no_edit() {
    // `--amend --no-edit -t` uses the template directly, overriding the amend
    // parent message (matching Git's `-t` precedence over the reused message).
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let first = run_libra(&["commit", "-m", "original parent", "--no-verify"], &repo);
    assert_eq!(first.status.code(), Some(0));
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated amend message\n").unwrap();

    stage_file(&repo, "a.txt", "y\n");
    let out = run_libra(
        &[
            "commit",
            "--amend",
            "--no-edit",
            "-t",
            tpl.to_str().unwrap(),
            "--no-verify",
        ],
        &repo,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "amend with template failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let message = last_commit_message(&repo);
    assert!(
        message.contains("templated amend message"),
        "the template overrides the amend parent message: {message}"
    );
    assert!(
        !message.contains("original parent"),
        "the parent message was replaced by the template: {message}"
    );
}

#[test]
fn amend_no_edit_ignores_bad_commit_template_config() {
    // A bad `commit.template` config must NOT break a bare `--amend --no-edit`
    // (the config template seeds new commits, not the amend parent reuse), so
    // it is never read on this path.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    assert!(
        run_libra(
            &["config", "commit.template", "/nonexistent/template/path"],
            &repo,
        )
        .status
        .success()
    );
    stage_file(&repo, "a.txt", "x\n");
    assert_eq!(
        run_libra(&["commit", "-m", "amend parent", "--no-verify"], &repo)
            .status
            .code(),
        Some(0)
    );

    stage_file(&repo, "a.txt", "y\n");
    let out = run_libra(&["commit", "--amend", "--no-edit", "--no-verify"], &repo);
    assert_eq!(
        out.status.code(),
        Some(0),
        "bare --amend --no-edit must not read/fail on commit.template: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("commit template"),
        "the bad commit.template config must not be read on amend reuse: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("amend parent"),
        "the amend reuses the parent message: {}",
        last_commit_message(&repo)
    );
}

#[cfg(unix)]
#[test]
fn template_requires_editing_when_no_editor_available() {
    // `-t` (without --no-edit) needs the editor; with no editor configured and a
    // non-interactive stdin the template is never edited, so the commit aborts
    // rather than silently committing the unedited template.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated subject\n").unwrap();

    // run_libra strips GIT_EDITOR/EDITOR; with no editor env and a piped stdin,
    // no editor can open.
    let out = run_libra(
        &["commit", "-t", tpl.to_str().unwrap(), "--no-verify"],
        &repo,
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "an unedited template with no editor must abort"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("did not edit the message"),
        "abort names the unedited template: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn template_left_unedited_aborts() {
    // -t seeds the editor; leaving the buffer unchanged (a no-op `true` editor)
    // aborts with Git's "you did not edit the message" message.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated subject\n").unwrap();

    let out = run_libra_env(
        &["commit", "-t", tpl.to_str().unwrap()],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "an unedited template must abort the commit"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("did not edit the message"),
        "abort names the unedited template: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `commit -v`: the editor template must contain the scissors marker and the
/// staged diff, but the committed message must contain neither.
#[cfg(unix)]
#[test]
fn verbose_template_includes_diff_but_message_excludes_it() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    // Establish HEAD so the staged diff has a base to compare against.
    stage_file(&repo, "base.txt", "base\n");
    assert!(
        run_libra(&["commit", "-m", "base"], &repo).status.success(),
        "base commit failed"
    );
    stage_file(&repo, "a.txt", "hello world\n");
    assert!(
        run_libra(&["config", "diff.srcPrefix", "COMMIT-OLD/"], &repo)
            .status
            .success(),
        "setting diff.srcPrefix failed"
    );
    assert!(
        run_libra(&["config", "diff.dstPrefix", "COMMIT-NEW/"], &repo)
            .status
            .success(),
        "setting diff.dstPrefix failed"
    );

    // Git's commit-verbose helper always uses the built-in staged diff. A
    // configured external driver must neither replace nor reformat the template.
    let external_diff = temp.path().join("external_diff.sh");
    fs::write(
        &external_diff,
        "#!/bin/sh\nprintf 'EXTDIFF-SENTINEL\\n\\n'\n",
    )
    .unwrap();
    let mut external_perms = fs::metadata(&external_diff).unwrap().permissions();
    external_perms.set_mode(0o755);
    fs::set_permissions(&external_diff, external_perms).unwrap();
    assert!(
        run_libra(
            &["config", "diff.external", external_diff.to_str().unwrap()],
            &repo,
        )
        .status
        .success(),
        "setting diff.external failed"
    );

    // Editor: capture the template it received, then write the final message.
    let capture = temp.path().join("captured.txt");
    let editor = temp.path().join("capture_ed.sh");
    fs::write(
        &editor,
        format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf 'verbose subject' > \"$1\"\n",
            capture.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&editor).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&editor, perms).unwrap();

    let out = run_libra_env(
        &["commit", "-v"],
        &repo,
        &[("EDITOR", editor.to_str().unwrap())],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit -v failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let template = fs::read_to_string(&capture).unwrap();
    assert!(
        template.contains("------------------------ >8"),
        "template must contain the scissors marker: {template}"
    );
    assert!(
        template.contains("hello world"),
        "template must contain the staged diff: {template}"
    );
    assert!(
        template.contains("diff --git COMMIT-OLD/a.txt COMMIT-NEW/a.txt"),
        "verbose staged diff must honor configured prefixes: {template}"
    );
    assert!(
        !template.contains("EXTDIFF-SENTINEL"),
        "commit -v must ignore diff.external: {template}"
    );

    let msg = last_commit_message(&repo);
    assert!(
        msg.contains("verbose subject"),
        "message must be the edited subject: {msg}"
    );
    assert!(
        !msg.contains(">8"),
        "scissors marker must not enter the message: {msg}"
    );
    assert!(
        !msg.contains("hello world"),
        "staged diff must not enter the message: {msg}"
    );
}

#[test]
fn verbose_without_editor_propagates_invalid_diff_config_before_commit() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "base.txt", "base\n");
    assert!(run_libra(&["commit", "-m", "base"], &repo).status.success());
    stage_file(&repo, "next.txt", "next\n");
    assert!(
        run_libra(&["config", "diff.noPrefix", "sideways"], &repo)
            .status
            .success()
    );

    let out = run_libra(
        &[
            "commit",
            "-v",
            "--no-status",
            "-m",
            "must not commit",
            "--no-gpg-sign",
        ],
        &repo,
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "invalid diff config must abort no-editor commit -v: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");
    assert!(stderr.contains("diff.noPrefix"), "{stderr}");
    assert!(
        last_commit_message(&repo).contains("base"),
        "HEAD must remain on the base commit"
    );
}

#[test]
fn verbose_without_editor_preserves_diff_config_read_error_before_commit() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "base.txt", "base\n");
    assert!(run_libra(&["commit", "-m", "base"], &repo).status.success());
    stage_file(&repo, "next.txt", "next\n");
    for (key, value) in [
        ("diff.context", "3"),
        ("diff.renames", "true"),
        ("diff.noPrefix", "false"),
        ("diff.mnemonicPrefix", "false"),
    ] {
        assert!(run_libra(&["config", key, value], &repo).status.success());
    }
    fs::create_dir_all(
        repo.join(".libra-test-home")
            .join(".libra")
            .join("config.db"),
    )
    .unwrap();

    let out = run_libra_env(
        &[
            "commit",
            "-v",
            "--no-status",
            "-m",
            "must not commit",
            "--no-gpg-sign",
        ],
        &repo,
        &[("LIBRA_NO_HOOKS", "1")],
    );
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-IO-001"), "{stderr}");
    assert!(stderr.contains("diff.srcPrefix"), "{stderr}");
    assert!(!stderr.contains("LBR-REPO-002"), "{stderr}");
    fs::remove_dir(
        repo.join(".libra-test-home")
            .join(".libra")
            .join("config.db"),
    )
    .unwrap();
    assert!(
        last_commit_message(&repo).contains("base"),
        "HEAD must remain on the base commit"
    );
}

/// `-v` only truncates the appended diff; the selected `--cleanup` mode still
/// governs the message. With `--cleanup=verbatim -v`, a `#` comment line above the
/// scissors marker is preserved (verbatim does not strip comments), while the diff
/// below the marker is still dropped.
#[cfg(unix)]
#[test]
fn verbose_with_verbatim_cleanup_keeps_comment_lines() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "base.txt", "base\n");
    assert!(run_libra(&["commit", "-m", "base"], &repo).status.success());
    stage_file(&repo, "a.txt", "hello\n");

    // Editor writes a message with a `#` comment, then a scissors marker and a diff
    // below it (mimicking the `-v` template the user edited).
    let editor = temp.path().join("ed.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'subject line\\n# keep this comment\\n# ------------------------ >8 ------------------------\\nDIFFBODYLINE\\n' > \"$1\"\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&editor).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&editor, perms).unwrap();

    let out = run_libra_env(
        &["commit", "-v", "--cleanup=verbatim"],
        &repo,
        &[("EDITOR", editor.to_str().unwrap())],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit -v --cleanup=verbatim failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg = last_commit_message(&repo);
    assert!(
        msg.contains("# keep this comment"),
        "verbatim keeps `#` comment lines above the scissors even with -v: {msg}"
    );
    assert!(
        !msg.contains("DIFFBODYLINE"),
        "the diff below the scissors marker is still truncated: {msg}"
    );
}

/// Regression: `commit -v --cleanup=verbatim` must not commit Libra's own
/// verbose-template helper comments (`# Please enter ...`). The template omits
/// those `#` helper lines under a non-comment-stripping cleanup, so even an editor
/// that leaves the template intact (here it only prepends a subject) cannot leak
/// them into the message.
#[cfg(unix)]
#[test]
fn verbose_verbatim_does_not_commit_template_helper_comments() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "base.txt", "base\n");
    assert!(run_libra(&["commit", "-m", "base"], &repo).status.success());
    stage_file(&repo, "a.txt", "hello\n");

    // Editor prepends a subject and keeps the rest of the template verbatim.
    let editor = temp.path().join("ed.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'subject line\\n' > \"$1.new\"\ncat \"$1\" >> \"$1.new\"\nmv \"$1.new\" \"$1\"\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&editor).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&editor, perms).unwrap();

    let out = run_libra_env(
        &["commit", "-v", "--cleanup=verbatim"],
        &repo,
        &[("EDITOR", editor.to_str().unwrap())],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg = last_commit_message(&repo);
    assert!(
        msg.contains("subject line"),
        "the edited subject is committed: {msg}"
    );
    assert!(
        !msg.contains("Please enter") && !msg.contains(">8") && !msg.contains("hello"),
        "no template helper comments / scissors / diff leak into the message: {msg}"
    );
}

/// Write an editor script that first copies the template it is handed (the
/// COMMIT_EDITMSG path, `$1`) to `capture`, then overwrites it with `body` so
/// the commit succeeds. Lets a test inspect what was seeded into the template.
#[cfg(unix)]
fn write_capturing_editor_script(dir: &Path, name: &str, capture: &Path, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    fs::write(
        &path,
        format!(
            "#!/bin/sh\ncp \"$1\" '{}'\nprintf '%s' '{body}' > \"$1\"\n",
            capture.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
#[test]
fn status_flag_seeds_commented_status_into_template_and_strips_it() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "tracked.txt", "x\n");

    // `--status`: the editor template carries a commented status section.
    let capture = temp.path().join("with-status.txt");
    let editor = write_capturing_editor_script(temp.path(), "ed.sh", &capture, "status subject\\n");
    let out = run_libra_env(&["commit", "--status"], &repo, &[("EDITOR", &editor)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit --status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let template = fs::read_to_string(&capture).unwrap();
    assert!(
        template
            .lines()
            .any(|l| l.starts_with('#') && l.contains("tracked.txt")),
        "template must include a commented status line naming the staged file:\n{template}"
    );
    // The commented status is stripped from the final commit message.
    let msg = last_commit_message(&repo);
    assert!(
        msg.contains("status subject"),
        "commit uses the editor message"
    );
    assert!(
        !msg.contains("Changes to be committed"),
        "status section must not leak into the final message:\n{msg}"
    );
}

#[cfg(unix)]
#[test]
fn default_includes_status_and_no_status_omits_it() {
    // Git and Libra default to including status; explicit `--no-status` omits it.
    for (flags, includes_status) in [
        (vec!["commit"], true),
        (vec!["commit", "--no-status"], false),
    ] {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        stage_file(&repo, "tracked.txt", "x\n");
        let capture = temp.path().join("no-status.txt");
        let editor =
            write_capturing_editor_script(temp.path(), "ed.sh", &capture, "plain subject\\n");
        let out = run_libra_env(&flags, &repo, &[("EDITOR", &editor)]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{flags:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let template = fs::read_to_string(&capture).unwrap();
        assert_eq!(
            template.contains("tracked.txt"),
            includes_status,
            "{flags:?}: unexpected status-template behavior:\n{template}"
        );
    }
}

#[cfg(unix)]
#[test]
fn status_not_seeded_under_non_comment_stripping_cleanup() {
    // Under `--cleanup=verbatim`/`whitespace`/`scissors` the `#` comment lines
    // above the message are NOT stripped (explicit scissors is whitespace cleanup
    // plus truncation), so `--status` must NOT seed the status block (it would leak
    // into the message). The status section is omitted for those modes.
    for mode in ["verbatim", "whitespace", "scissors"] {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        init_repo(&repo);
        stage_file(&repo, "tracked.txt", "x\n");
        let capture = temp.path().join(format!("tpl-{mode}.txt"));
        let editor =
            write_capturing_editor_script(temp.path(), "ed.sh", &capture, "verbatim subject\\n");
        let cleanup = format!("--cleanup={mode}");
        let out = run_libra_env(
            &["commit", "--status", &cleanup],
            &repo,
            &[("EDITOR", &editor)],
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "commit --status --cleanup={mode} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let template = fs::read_to_string(&capture).unwrap();
        assert!(
            !template.contains("tracked.txt") && !template.contains("Changes to be committed"),
            "--cleanup={mode}: status must NOT be seeded (comments are not stripped):\n{template}"
        );
        // And nothing status-like leaked into the final message.
        assert!(
            !last_commit_message(&repo).contains("Changes to be committed"),
            "--cleanup={mode}: no status in the final message"
        );
    }
}

#[cfg(unix)]
#[test]
fn commit_template_status_section_stays_long_with_status_short_config() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let config = run_libra(&["config", "status.short", "true"], &repo);
    assert!(config.status.success());

    // Editor script that captures the template before writing the message.
    let capture = temp.path().join("template.txt");
    let editor_path = temp.path().join("capture-ed.sh");
    fs::write(
        &editor_path,
        format!(
            "#!/bin/sh\ncat \"$1\" > '{}'\nprintf 'template msg\\n' > \"$1\"\n",
            capture.display()
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&editor_path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&editor_path, perms).unwrap();
    let editor = editor_path.to_string_lossy().into_owned();

    let out = run_libra_env(&["commit", "--status"], &repo, &[("EDITOR", &editor)]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "commit --status failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let template = fs::read_to_string(&capture).unwrap();
    assert!(
        template.contains("Changes to be committed"),
        "the template's status section must stay in the long format even with \
         status.short=true (Git behavior), got:\n{template}"
    );
}

/// M-COMMIT K5–K7 (#477 HF-05): a comment-only `-t` template is an empty
/// message; an unedited non-empty template still reports "did not edit".
#[cfg(unix)]
#[test]
fn test_comment_only_template_reports_empty_message() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let comments = temp.path().join("comments.txt");
    fs::write(&comments, "# only a comment\n").unwrap();
    let empty = run_libra_env(
        &["commit", "-t", comments.to_str().unwrap(), "--no-verify"],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(
        empty.status.code(),
        Some(128),
        "comment-only template must abort: {}",
        String::from_utf8_lossy(&empty.stderr)
    );
    let empty_err = String::from_utf8_lossy(&empty.stderr);
    assert!(
        empty_err.contains("aborting commit due to empty commit message"),
        "K5 empty-message wording: {empty_err}"
    );
    assert!(
        empty_err.contains("LBR-REPO-003"),
        "K7 stable code for K5: {empty_err}"
    );
    assert!(
        !empty_err.contains("did not edit the message"),
        "comment-only must not be reported as unedited: {empty_err}"
    );

    let subject = temp.path().join("subject.txt");
    fs::write(&subject, "templated subject\n").unwrap();
    let unedited = run_libra_env(
        &["commit", "-t", subject.to_str().unwrap(), "--no-verify"],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(
        unedited.status.code(),
        Some(128),
        "unedited template must abort: {}",
        String::from_utf8_lossy(&unedited.stderr)
    );
    let unedited_err = String::from_utf8_lossy(&unedited.stderr);
    assert!(
        unedited_err.contains("did not edit the message"),
        "K6 unedited wording: {unedited_err}"
    );
    assert!(
        unedited_err.contains("LBR-REPO-003"),
        "K7 stable code for K6: {unedited_err}"
    );
}

/// M-EMPTY E4 / E7 (#477 HF-06).
#[cfg(unix)]
#[test]
fn test_allow_empty_message_accepts_unedited_template() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");

    let empty = run_libra_env(
        &["commit", "--allow-empty-message", "--no-verify"],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(
        empty.status.code(),
        Some(0),
        "E4 empty editor: {}",
        String::from_utf8_lossy(&empty.stderr)
    );

    stage_file(&repo, "b.txt", "y\n");
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, "templated subject\n").unwrap();
    let templated = run_libra_env(
        &[
            "commit",
            "-t",
            tpl.to_str().unwrap(),
            "--allow-empty-message",
            "--no-verify",
        ],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(
        templated.status.code(),
        Some(0),
        "E7 unedited template: {}",
        String::from_utf8_lossy(&templated.stderr)
    );
    assert!(
        last_commit_message(&repo).contains("templated subject"),
        "E7 commits the template body"
    );
}

#[cfg(unix)]
#[test]
fn commit_verbatim_unedited_template_commits() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);
    stage_file(&repo, "a.txt", "x\n");
    let template = "verbatim subject\n\nbody line\n# comment\n";
    let tpl = temp.path().join("tpl.txt");
    fs::write(&tpl, template).unwrap();

    let out = run_libra_env(
        &[
            "commit",
            "--cleanup=verbatim",
            "--no-status",
            "-t",
            tpl.to_str().unwrap(),
        ],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "verbatim unedited template must commit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = run_libra(&["cat-file", "commit", "HEAD"], &repo);
    assert!(raw.status.success(), "cat-file commit failed");
    let object = String::from_utf8_lossy(&raw.stdout).into_owned();
    let body = object
        .split_once("\n\n")
        .map(|(_, body)| body.to_string())
        .expect("commit object has a message");
    let without_one_newline = template.strip_suffix('\n').unwrap_or(template);
    assert!(
        body == template || body == without_one_newline,
        "verbatim template must be committed byte-for-byte (at most one trailing newline differs): {body:?}"
    );

    stage_file(&repo, "a.txt", "y\n");
    let default = run_libra_env(
        &["commit", "--no-status", "-t", tpl.to_str().unwrap()],
        &repo,
        &[("EDITOR", "true")],
    );
    assert_eq!(default.status.code(), Some(128), "default cleanup aborts");
    assert!(
        String::from_utf8_lossy(&default.stderr).contains("LBR-REPO-003"),
        "{}",
        String::from_utf8_lossy(&default.stderr)
    );
}

fn head_commit_msg_normalized_at(repo: &Path, home: &Path, extra_env: &[(&str, &str)]) -> String {
    let raw = run_libra_env_at(&["cat-file", "commit", "HEAD"], repo, home, extra_env);
    assert!(
        raw.status.success(),
        "cat-file commit HEAD failed: {}",
        String::from_utf8_lossy(&raw.stderr)
    );
    let object = String::from_utf8_lossy(&raw.stdout).into_owned();
    let body = object
        .split_once("\n\n")
        .map(|(_, body)| body)
        .expect("commit object has a message body");
    body.strip_suffix('\n').unwrap_or(body).to_string()
}

fn head_commit_msg_normalized(repo: &Path, extra_env: &[(&str, &str)]) -> String {
    head_commit_msg_normalized_at(repo, &repo.join(".libra-test-home"), extra_env)
}

/// CS-14 (#794): `--cleanup=whitespace`, `commit.cleanup=whitespace`,
/// `core.commentChar`, and `default` cleanup semantics (strip when edited,
/// whitespace when non-interactive).
///
/// Expected MSG byte constants measured against `git version 2.56.0` on the
/// exact same input (`"\n\n  lead line  \n\n\n# y  \n; x  \n\n\nend line \t \n\n"`):
/// - `git commit --cleanup=whitespace -F msg.txt` -> `b"  lead line\n\n# y\n; x\n\nend line\n"`
/// - `git -c core.commentChar=';' commit --cleanup=strip -F msg.txt` -> `b"  lead line\n\n# y\n\nend line\n"`
/// - `git commit --cleanup=strip -F msg.txt` -> `b"  lead line\n\n; x\n\nend line\n"`
///
/// Normalized to MSG by stripping at most one trailing `\n`.
#[test]
fn commit_cleanup_whitespace_and_comment_char() {
    const INPUT: &str = "\n\n  lead line  \n\n\n# y  \n; x  \n\n\nend line \t \n\n";
    const EXPECTED_WHITESPACE: &str = "  lead line\n\n# y\n; x\n\nend line";
    const EXPECTED_STRIP_SEMICOLON: &str = "  lead line\n\n# y\n\nend line";
    const EXPECTED_STRIP_HASH: &str = "  lead line\n\n; x\n\nend line";

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    let sys_db = temp.path().join("system-config.db");
    let sys_db_str = sys_db.to_string_lossy().into_owned();
    let base_env: Vec<(&str, &str)> = vec![
        ("LIBRA_CONFIG_SYSTEM_DB", &sys_db_str),
        ("LIBRA_COMMITTER_NAME", "Test User"),
        ("LIBRA_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];

    init_repo(&repo);
    let msg_path = temp.path().join("msg.txt");
    fs::write(&msg_path, INPUT).unwrap();
    let msg_arg = msg_path.to_str().unwrap();

    // AC1: `--cleanup=whitespace -F <msg>` keeps `# y` and `; x`, trims
    // leading/trailing blank lines, strips trailing spaces, collapses consecutive blanks.
    stage_file(&repo, "ac1.txt", "1\n");
    let out = run_libra_env(
        &["commit", "--cleanup=whitespace", "-F", msg_arg],
        &repo,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC1 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_WHITESPACE,
        "AC1 MSG mismatch"
    );

    // AC2: `commit.cleanup=whitespace` with `-F <msg>` matches AC1.
    assert!(
        run_libra_env(
            &["config", "commit.cleanup", "whitespace"],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    stage_file(&repo, "ac2.txt", "2\n");
    let out = run_libra_env(&["commit", "-F", msg_arg], &repo, &base_env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC2 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_WHITESPACE,
        "AC2 MSG mismatch"
    );
    assert!(
        run_libra_env(&["config", "--unset", "commit.cleanup"], &repo, &base_env)
            .status
            .success()
    );

    // AC3: `core.commentChar=;` + `--cleanup=strip` removes `; x` and keeps `# y`.
    assert!(
        run_libra_env(&["config", "core.commentChar", ";"], &repo, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "ac3.txt", "3\n");
    let out = run_libra_env(
        &["commit", "--cleanup=strip", "-F", msg_arg],
        &repo,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC3 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_STRIP_SEMICOLON,
        "AC3 MSG mismatch"
    );

    // AC4: `core.commentChar=;` + default cleanup + editor writes back the same content -> matches AC3.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let editor_path = temp.path().join("copy-msg.sh");
        fs::write(
            &editor_path,
            format!("#!/bin/sh\ncp '{}' \"$1\"\n", msg_path.display()),
        )
        .unwrap();
        let mut perms = fs::metadata(&editor_path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&editor_path, perms).unwrap();
        let editor_str = editor_path.to_string_lossy().into_owned();
        let mut ed_env = base_env.clone();
        ed_env.push(("EDITOR", &editor_str));

        stage_file(&repo, "ac4.txt", "4\n");
        let out = run_libra_env(&["commit"], &repo, &ed_env);
        assert_eq!(
            out.status.code(),
            Some(0),
            "AC4 failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            head_commit_msg_normalized(&repo, &base_env),
            EXPECTED_STRIP_SEMICOLON,
            "AC4 MSG mismatch"
        );
    }

    // AC7: `core.commentChar=;` + default cleanup + non-editor (`-F`) keeps both `# y` and `; x`.
    stage_file(&repo, "ac7.txt", "7\n");
    let out = run_libra_env(&["commit", "-F", msg_arg], &repo, &base_env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC7 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_WHITESPACE,
        "AC7 MSG mismatch"
    );

    // Unset `core.commentChar` for AC5 and AC6.
    assert!(
        run_libra_env(&["config", "--unset", "core.commentChar"], &repo, &base_env)
            .status
            .success()
    );

    // AC5: unset `core.commentChar` + default cleanup + non-editor (`-F`) matches AC1.
    stage_file(&repo, "ac5.txt", "5\n");
    let out = run_libra_env(&["commit", "-F", msg_arg], &repo, &base_env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC5 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_WHITESPACE,
        "AC5 MSG mismatch"
    );

    // AC6: unset `core.commentChar` + `--cleanup=strip` removes `# y` and keeps `; x`.
    stage_file(&repo, "ac6.txt", "6\n");
    let out = run_libra_env(
        &["commit", "--cleanup=strip", "-F", msg_arg],
        &repo,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC6 failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_STRIP_HASH,
        "AC6 MSG mismatch"
    );
}

/// CS-14a AC1–AC5 (#982): `--cleanup=scissors` / `commit.cleanup=scissors` with
/// `core.commentChar=;`:
/// - Editor template includes `; ------------------------ >8 ------------------------`.
/// - Editor commits truncate at cut-line and preserve `; keep` above it.
/// - Non-editor commits (`-F`, `--no-edit` with `MERGE_MSG`) degrade to whitespace
///   and retain the cut-line and everything below it.
///
/// Expected MSG byte constants measured with upstream Git 2.56.0 (matching pinned
/// `6de20f6092`) via:
/// - AC2/AC3: `git -c core.commentChar=';' commit --cleanup=scissors` with editor
///   inserting `headline\n\n; keep\n` above cut-line and `\ndrop\n` below -> `"headline\n\n; keep"`
/// - AC4 (CSN-13 / #982): explicit `--cleanup=scissors` on `-F <msg>` truncates at
///   column-0 cut-line while preserving indented cut-lines, whereas config-only
///   `commit.cleanup=scissors` on `-F <msg>` (no explicit flag, no editor) degrades
///   to whitespace and retains the cut-line + `tail`.
/// - AC5: `git -c core.commentChar=';' -c commit.cleanup=scissors commit --no-edit`
///   with `MERGE_MSG` containing `Merge branch 'x'`, blank line, cut-line, and
///   `; Conflicts:\n;\ta` ->
///   `"Merge branch 'x'\n\n; ------------------------ >8 ------------------------\n; Conflicts:\n;\ta"`
#[cfg(unix)]
#[test]
fn commit_cleanup_scissors_editor_and_no_edit() {
    use std::os::unix::fs::PermissionsExt;

    const CUT_LINE: &str = "; ------------------------ >8 ------------------------";
    const INDENTED_CUT_LINE: &str = "  ; ------------------------ >8 ------------------------";
    const EXPECTED_AC2_AC3: &str = "headline\n\n; keep";
    const EXPECTED_AC4_EXPLICIT: &str =
        "body\n  ; ------------------------ >8 ------------------------\nkept indented";
    const EXPECTED_AC4_CONFIG_NO_EDIT: &str =
        "body\n; ------------------------ >8 ------------------------\ntail";
    const EXPECTED_AC5: &str = "Merge branch 'x'\n\n; ------------------------ >8 ------------------------\n; Conflicts:\n;\ta";

    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    let global_db = temp.path().join("global.db");
    let system_db = temp.path().join("system.db");
    fs::create_dir_all(&home).unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);

    let home_s = home.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let base_env: Vec<(&str, &str)> = vec![
        ("XDG_CONFIG_HOME", &home_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
        ("LIBRA_COMMITTER_NAME", "Tester"),
        ("LIBRA_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];

    assert!(
        run_libra_env_at(
            &["config", "core.commentChar", ";"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );

    // Seed initial commit so branches can diverge for AC5 later.
    stage_file(&repo, "a", "base\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "init"],
            &repo,
            &home,
            &base_env,
        )
        .status
        .success()
    );

    // Editor script that captures the template, inserts `headline\n\n; keep\n`
    // above the cut-line and `\ndrop\n` below it.
    let make_editor = |name: &str, capture_path: &Path| -> String {
        let script = temp.path().join(name);
        let body = format!(
            "#!/bin/sh\ncp \"$1\" \"{}\"\npython3 - \"$1\" <<'PYEOF'\nimport sys\np = sys.argv[1]\ntxt = open(p, 'r', encoding='utf-8').read()\ncut = '; ------------------------ >8 ------------------------'\nidx = txt.index(cut)\nopen(p, 'w', encoding='utf-8').write('headline\\n\\n; keep\\n' + txt[idx:] + '\\ndrop\\n')\nPYEOF\n",
            capture_path.display()
        );
        fs::write(&script, body).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        script.to_string_lossy().into_owned()
    };

    // AC1 & AC2: `libra commit --cleanup=scissors` opens editor with cut-line, truncates below.
    let tpl1 = temp.path().join("tpl-ac1.txt");
    let ed1 = make_editor("ed-ac1.sh", &tpl1);
    stage_file(&repo, "a", "ac1\n");
    let mut env_ed1 = base_env.clone();
    env_ed1.push(("GIT_EDITOR", &ed1));
    let out = run_libra_env_at(
        &["commit", "--no-gpg-sign", "--cleanup=scissors"],
        &repo,
        &home,
        &env_ed1,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC1/AC2 commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let template_text = fs::read_to_string(&tpl1).expect("read AC1 template");
    assert!(
        template_text.lines().any(|line| line == CUT_LINE),
        "AC1: template must contain exact cut-line `{CUT_LINE}`:\n{template_text}"
    );
    let msg_ac2 = head_commit_msg_normalized_at(&repo, &home, &base_env);
    assert_eq!(msg_ac2, EXPECTED_AC2_AC3, "AC2 MSG mismatch");

    // AC3: `commit.cleanup=scissors` via editor produces identical MSG byte-for-byte.
    assert!(
        run_libra_env_at(
            &["config", "commit.cleanup", "scissors"],
            &repo,
            &home,
            &base_env,
        )
        .status
        .success()
    );
    let tpl3 = temp.path().join("tpl-ac3.txt");
    let ed3 = make_editor("ed-ac3.sh", &tpl3);
    stage_file(&repo, "a", "ac3\n");
    let mut env_ed3 = base_env.clone();
    env_ed3.push(("GIT_EDITOR", &ed3));
    let out = run_libra_env_at(&["commit", "--no-gpg-sign"], &repo, &home, &env_ed3);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC3 commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg_ac3 = head_commit_msg_normalized_at(&repo, &home, &base_env);
    assert_eq!(msg_ac3, msg_ac2, "AC3 MSG must match AC2 byte-for-byte");

    // AC4a (CSN-13 / #982): explicit `--cleanup=scissors` on `-F <msg>` truncates
    // at column-0 cut-line while preserving indented cut-lines.
    let msg_file_explicit = temp.path().join("ac4-explicit-msg.txt");
    fs::write(
        &msg_file_explicit,
        format!("body\n{INDENTED_CUT_LINE}\nkept indented\n{CUT_LINE}\ntail\n"),
    )
    .unwrap();
    let msg_file_explicit_s = msg_file_explicit.to_string_lossy().into_owned();
    stage_file(&repo, "a", "ac4a\n");
    let out = run_libra_env_at(
        &[
            "commit",
            "--no-gpg-sign",
            "-F",
            &msg_file_explicit_s,
            "--cleanup=scissors",
        ],
        &repo,
        &home,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC4a explicit --cleanup=scissors commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized_at(&repo, &home, &base_env),
        EXPECTED_AC4_EXPLICIT,
        "AC4a explicit --cleanup=scissors must truncate at column-0 cut-line and keep indented cut-line"
    );

    // AC4b: config-only `commit.cleanup=scissors` with `-F <msg>` (no explicit flag,
    // no editor) degrades to whitespace and retains the cut-line and `tail`.
    let msg_file = temp.path().join("ac4-msg.txt");
    fs::write(&msg_file, format!("body\n{CUT_LINE}\ntail\n")).unwrap();
    let msg_file_s = msg_file.to_string_lossy().into_owned();
    stage_file(&repo, "a", "ac4b\n");
    let out = run_libra_env_at(
        &["commit", "--no-gpg-sign", "-F", &msg_file_s],
        &repo,
        &home,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC4b config-only scissors -F commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized_at(&repo, &home, &base_env),
        EXPECTED_AC4_CONFIG_NO_EDIT,
        "AC4b config-only scissors without editor must retain cut-line and tail"
    );

    // AC5: conflicted merge state with `commit.cleanup=scissors` and self-written
    // `MERGE_MSG` containing `Merge branch 'x'`, blank line, cut-line, and `; Conflicts:`.
    assert!(
        run_libra_env_at(&["switch", "-c", "x"], &repo, &home, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "branch x\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "x commit"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );
    assert!(
        run_libra_env_at(&["switch", "main"], &repo, &home, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "branch main\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "main commit"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );
    let merge_out = run_libra_env_at(&["merge", "x"], &repo, &home, &base_env);
    assert!(
        !merge_out.status.success(),
        "expected merge conflict to create stopped merge state"
    );
    stage_file(&repo, "a", "resolved\n");
    fs::write(
        repo.join(".libra/MERGE_MSG"),
        format!("Merge branch 'x'\n\n{CUT_LINE}\n; Conflicts:\n;\ta\n"),
    )
    .unwrap();
    let out = run_libra_env_at(
        &["commit", "--no-gpg-sign", "--no-edit"],
        &repo,
        &home,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC5 commit --no-edit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized_at(&repo, &home, &base_env),
        EXPECTED_AC5,
        "AC5 MSG mismatch"
    );
}

/// CS-14a AC6 (#982): `SQUASH_MSG` produced by `libra merge --squash` (DEP-CS-01 / MP-05)
/// under `core.commentChar=;` and `commit.cleanup=scissors` with `libra commit --no-edit`
/// degrades scissors to whitespace and preserves the full `SQUASH_MSG` (including `; Conflicts:`).
///
/// Expected MSG byte constant matches Git's `git stripspace` (no `-s`, whitespace mode)
/// on the `SQUASH_MSG` written by `merge --squash`.
#[cfg(unix)]
#[test]
fn commit_cleanup_scissors_squash_msg() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("home");
    let global_db = temp.path().join("global.db");
    let system_db = temp.path().join("system.db");
    fs::create_dir_all(&home).unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);

    let home_s = home.to_string_lossy().into_owned();
    let global_s = global_db.to_string_lossy().into_owned();
    let system_s = system_db.to_string_lossy().into_owned();
    let base_env: Vec<(&str, &str)> = vec![
        ("XDG_CONFIG_HOME", &home_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
        ("LIBRA_COMMITTER_NAME", "Tester"),
        ("LIBRA_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];

    assert!(
        run_libra_env_at(
            &["config", "core.commentChar", ";"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );
    assert!(
        run_libra_env_at(
            &["config", "commit.cleanup", "scissors"],
            &repo,
            &home,
            &base_env,
        )
        .status
        .success()
    );

    stage_file(&repo, "a", "base\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "base"],
            &repo,
            &home,
            &base_env,
        )
        .status
        .success()
    );
    assert!(
        run_libra_env_at(&["switch", "-c", "feat"], &repo, &home, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "feat\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "feat change"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );
    assert!(
        run_libra_env_at(&["switch", "main"], &repo, &home, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "main\n");
    assert!(
        run_libra_env_at(
            &["commit", "--no-gpg-sign", "-m", "main change"],
            &repo,
            &home,
            &base_env
        )
        .status
        .success()
    );

    let sq_out = run_libra_env_at(&["merge", "--squash", "feat"], &repo, &home, &base_env);
    assert!(
        !sq_out.status.success(),
        "expected squash merge conflict to generate SQUASH_MSG with Conflicts list"
    );
    let squash_msg_path = repo.join(".libra/SQUASH_MSG");
    assert!(
        squash_msg_path.exists(),
        "SQUASH_MSG must be generated by merge --squash (DEP-CS-01)"
    );
    let raw_squash_msg = fs::read_to_string(&squash_msg_path).expect("read SQUASH_MSG");
    assert!(
        raw_squash_msg.contains(
            "; ------------------------ >8 ------------------------\n\
             ; Do not modify or remove the line above.\n\
             ; Everything below it will be ignored.\n\
             ;\n\
             ; Conflicts:\n\
             ;\ta\n"
        ),
        "SQUASH_MSG must contain scissors block above semicolon-prefixed Conflicts section:\n{raw_squash_msg}"
    );
    let feat_oid_out = run_libra_env_at(&["rev-parse", "feat"], &repo, &home, &base_env);
    assert!(feat_oid_out.status.success());
    let feat_oid = String::from_utf8_lossy(&feat_oid_out.stdout)
        .trim()
        .to_string();
    // Expected MSG under Git `get_cleanup_mode` (scissors -> whitespace when no editor opens)
    // measured with upstream Git 2.56.0 `git stripspace` (no `-s`): trailing whitespace/blank
    // lines are trimmed while `; Conflicts:\n;\ta` is preserved intact.
    let expected_msg = raw_squash_msg
        .lines()
        .map(|l| l.trim_end())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_matches('\n')
        .to_string();
    assert!(
        expected_msg.contains(&format!("commit {feat_oid}"))
            && expected_msg.contains("feat change")
            && expected_msg.contains("; Conflicts:\n;\ta"),
        "expected whitespace-cleaned SQUASH_MSG must contain commit {feat_oid} and `; Conflicts:`:\n{expected_msg}"
    );

    stage_file(&repo, "a", "resolved\n");
    let out = run_libra_env_at(
        &["commit", "--no-gpg-sign", "--no-edit"],
        &repo,
        &home,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC6 commit --no-edit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized_at(&repo, &home, &base_env),
        expected_msg,
        "AC6 MSG mismatch"
    );
}

/// CS-10 AC1–AC5 (#760, #761): `commit -v` / `commit --amend -v` appends the
/// exact staged diff once below the scissors cut-line, strips everything from
/// the scissors line down without introducing trailing blank lines, and
/// truncates at the scissors line even under `--cleanup=verbatim -v` while
/// preserving exact bytes above the cut-line.
#[cfg(unix)]
#[test]
fn commit_verbose_template_and_trailing_lines() {
    use std::os::unix::fs::PermissionsExt;

    fn head_raw_body(repo: &Path, env: &[(&str, &str)]) -> Vec<u8> {
        let out = run_libra_env(&["cat-file", "commit", "HEAD"], repo, env);
        assert_eq!(
            out.status.code(),
            Some(0),
            "cat-file commit HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = out.stdout;
        let sep = raw
            .windows(2)
            .position(|w| w == b"\n\n")
            .expect("commit object contains header/body separator");
        raw[sep + 2..].to_vec()
    }

    fn write_script(dir: &Path, name: &str, script: &str) -> String {
        let path = dir.join(name);
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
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

    init_repo(&repo);
    stage_file(&repo, "a.txt", "a-base\n");
    stage_file(&repo, "b.txt", "b-base\n");
    assert!(
        run_libra_env(&["commit", "--no-verify", "-m", "base"], &repo, &base_env)
            .status
            .success()
    );

    // Stage distinct edits to both files for AC1, AC2, AC4.
    stage_file(&repo, "a.txt", "a-base\na-next\n");
    stage_file(&repo, "b.txt", "b-base\nb-next\n");

    let diff_cached = run_libra_env(&["diff", "--cached"], &repo, &base_env);
    assert_eq!(diff_cached.status.code(), Some(0));
    let expected_diff_cached = diff_cached.stdout;

    let captured_v = temp.path().join("captured-v.txt");
    let editor_v = write_script(
        temp.path(),
        "editor-v.sh",
        &format!(
            "#!/bin/sh\ncp \"$1\" \"{}\"\ntmp=\"$1.tmp\"\nprintf 'verbose body line 1\\n\\nverbose body line 2\\n' > \"$tmp\"\ncat \"$1\" >> \"$tmp\"\nmv \"$tmp\" \"$1\"\n",
            captured_v.display()
        ),
    );
    let mut env_v = base_env.clone();
    env_v.push(("GIT_EDITOR", &editor_v));

    let out_v = run_libra_env(&["commit", "--no-verify", "-v"], &repo, &env_v);
    assert_eq!(
        out_v.status.code(),
        Some(0),
        "commit -v failed: {}",
        String::from_utf8_lossy(&out_v.stderr)
    );
    let msg_v = head_raw_body(&repo, &base_env);

    // AC1: template contains the scissors marker line.
    let template_v = fs::read(&captured_v).expect("read captured -v template");
    let template_v_str = String::from_utf8_lossy(&template_v);
    let scissors = "# ------------------------ >8 ------------------------";
    assert!(
        template_v_str.lines().any(|line| line == scissors),
        "AC1: template must contain scissors line:\n{template_v_str}"
    );

    // AC2: slice from first `diff --git` after scissors to EOF == `libra diff --cached` stdout.
    let scissors_pos = template_v_str
        .find(scissors)
        .expect("scissors position in -v template");
    let after_scissors = &template_v[scissors_pos + scissors.len()..];
    let diff_start = after_scissors
        .windows(b"diff --git".len())
        .position(|w| w == b"diff --git")
        .expect("diff --git after scissors");
    let template_diff_slice = &after_scissors[diff_start..];
    assert_eq!(
        template_diff_slice,
        expected_diff_cached.as_slice(),
        "AC2: -v template diff must match `libra diff --cached` byte-for-byte"
    );

    // AC4: compare persisted message of `-v` commit against a non-`-v` commit with identical body.
    let repo_plain = temp.path().join("repo-plain");
    init_repo(&repo_plain);
    stage_file(&repo_plain, "a.txt", "a-base\n");
    assert!(
        run_libra_env(
            &["commit", "--no-verify", "-m", "base"],
            &repo_plain,
            &base_env
        )
        .status
        .success()
    );
    stage_file(&repo_plain, "a.txt", "a-base\na-next\n");
    let editor_plain = write_script(
        temp.path(),
        "editor-plain.sh",
        "#!/bin/sh\ntmp=\"$1.tmp\"\nprintf 'verbose body line 1\\n\\nverbose body line 2\\n' > \"$tmp\"\ncat \"$1\" >> \"$tmp\"\nmv \"$tmp\" \"$1\"\n",
    );
    let mut env_plain = base_env.clone();
    env_plain.push(("GIT_EDITOR", &editor_plain));
    let out_plain = run_libra_env(&["commit", "--no-verify"], &repo_plain, &env_plain);
    assert_eq!(
        out_plain.status.code(),
        Some(0),
        "plain commit failed: {}",
        String::from_utf8_lossy(&out_plain.stderr)
    );
    let msg_plain = head_raw_body(&repo_plain, &base_env);
    assert_eq!(
        msg_v, msg_plain,
        "AC4: `-v` persisted message must match non-`-v` commit byte-for-byte (no extra trailing blank lines)"
    );

    // AC3: `commit --amend -v` template diff slice == `libra diff --cached HEAD^` stdout.
    stage_file(&repo, "c.txt", "c-added-for-amend\n");
    let diff_amend = run_libra_env(&["diff", "--cached", "HEAD^"], &repo, &base_env);
    assert_eq!(diff_amend.status.code(), Some(0));
    let expected_diff_amend = diff_amend.stdout;

    let captured_amend = temp.path().join("captured-amend-v.txt");
    let editor_amend = write_script(
        temp.path(),
        "editor-amend-v.sh",
        &format!("#!/bin/sh\ncp \"$1\" \"{}\"\n", captured_amend.display()),
    );
    let mut env_amend = base_env.clone();
    env_amend.push(("GIT_EDITOR", &editor_amend));
    let out_amend = run_libra_env(
        &["commit", "--no-verify", "--amend", "-v"],
        &repo,
        &env_amend,
    );
    assert_eq!(
        out_amend.status.code(),
        Some(0),
        "commit --amend -v failed: {}",
        String::from_utf8_lossy(&out_amend.stderr)
    );
    let template_amend = fs::read(&captured_amend).expect("read captured --amend -v template");
    let template_amend_str = String::from_utf8_lossy(&template_amend);
    let amend_scissors_pos = template_amend_str
        .find(scissors)
        .expect("scissors position in --amend -v template");
    let amend_after_scissors = &template_amend[amend_scissors_pos + scissors.len()..];
    let amend_diff_start = amend_after_scissors
        .windows(b"diff --git".len())
        .position(|w| w == b"diff --git")
        .expect("diff --git after scissors in --amend -v");
    let amend_template_diff_slice = &amend_after_scissors[amend_diff_start..];
    assert_eq!(
        amend_template_diff_slice,
        expected_diff_amend.as_slice(),
        "AC3: --amend -v template diff must match `libra diff --cached HEAD^` byte-for-byte"
    );

    // AC5: `--cleanup=verbatim -v` truncates at scissors and preserves exact bytes above cut-line.
    stage_file(&repo, "d.txt", "d-verbatim\n");
    let above_scissors = "verbatim subject  \n\n# comment kept above scissors\n\n";
    let written_back = temp.path().join("verbatim-written.txt");
    let editor_verbatim = write_script(
        temp.path(),
        "editor-verbatim-v.sh",
        &format!(
            "#!/bin/sh\ntmp=\"$1.tmp\"\nprintf 'verbatim subject  \\n\\n# comment kept above scissors\\n\\n' > \"$tmp\"\nsed -n '/^# ------------------------ >8 ------------------------/,$p' \"$1\" >> \"$tmp\"\ncp \"$tmp\" \"{}\"\nmv \"$tmp\" \"$1\"\n",
            written_back.display()
        ),
    );
    let mut env_verbatim = base_env.clone();
    env_verbatim.push(("GIT_EDITOR", &editor_verbatim));
    let out_verbatim = run_libra_env(
        &["commit", "--no-verify", "--cleanup=verbatim", "-v"],
        &repo,
        &env_verbatim,
    );
    assert_eq!(
        out_verbatim.status.code(),
        Some(0),
        "commit --cleanup=verbatim -v failed: {}",
        String::from_utf8_lossy(&out_verbatim.stderr)
    );
    let written_bytes = fs::read(&written_back).expect("read verbatim written file");
    let cut_offset = written_bytes
        .windows(scissors.len())
        .position(|w| w == scissors.as_bytes())
        .expect("written file contains scissors line");
    let expected_verbatim = &written_bytes[..cut_offset];
    assert_eq!(expected_verbatim, above_scissors.as_bytes());
    let actual_verbatim = head_raw_body(&repo, &base_env);
    assert_eq!(
        actual_verbatim, expected_verbatim,
        "AC5: --cleanup=verbatim -v must persist exact bytes above the scissors line"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn commit_optional_template_prefix() {
    use std::os::unix::fs::PermissionsExt;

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
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .env_remove("GIT_EDITOR")
            .env_remove("VISUAL")
            .env_remove("EDITOR");
        for (k, v) in extra_env {
            command.env(k, v);
        }
        // Restore the private HOME last so no dynamic `extra_env` key can leak
        // the ambient host HOME/USERPROFILE into the launched child.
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
            .expect("commit object header/body separator");
        body.strip_suffix('\n').unwrap_or(body).to_string()
    }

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

    let tpl_dir = temp.path().join("tpl");
    fs::create_dir_all(&tpl_dir).unwrap();
    let existing_tpl = tpl_dir.join("present.txt");
    fs::write(&existing_tpl, "template line\n").unwrap();
    let missing_tpl = tpl_dir.join("absent.txt");
    assert!(!missing_tpl.exists());

    let capture_path = temp.path().join("editor-initial.txt");
    let editor_path = temp.path().join("prepend-msg.sh");
    fs::write(
        &editor_path,
        format!(
            "#!/bin/sh\ncp \"$1\" \"{}\"\ntmp=\"$1.tmp\"\nprintf 'msg\\n' > \"$tmp\"\ncat \"$1\" >> \"$tmp\"\nmv \"$tmp\" \"$1\"\n",
            capture_path.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&editor_path, fs::Permissions::from_mode(0o755)).unwrap();
    let editor_str = editor_path.to_string_lossy().into_owned();

    let opt_missing = format!(":(optional){}", missing_tpl.display());
    let opt_existing = format!(":(optional){}", existing_tpl.display());
    let plain_missing = missing_tpl.to_string_lossy().into_owned();

    // AC1: `--template ":(optional)<missing>"` -> MSG is `"msg"`.
    fs::write(repo.join("f.txt"), "1\n").unwrap();
    assert!(
        run_isolated(&["add", "f.txt"], &repo, &home, &[])
            .status
            .success()
    );
    let ac1 = run_isolated(
        &["commit", "--no-verify", "--template", &opt_missing],
        &repo,
        &home,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        ac1.status.success(),
        "AC1 failed: {}",
        String::from_utf8_lossy(&ac1.stderr)
    );
    assert_eq!(head_msg_exact(&repo, &home), "msg", "AC1 MSG mismatch");

    // AC2: `commit.template=":(optional)<missing>"` -> MSG is `"msg"`.
    assert!(
        run_isolated(
            &["config", "set", "commit.template", &opt_missing],
            &repo,
            &home,
            &[]
        )
        .status
        .success()
    );
    fs::write(repo.join("f.txt"), "2\n").unwrap();
    assert!(
        run_isolated(&["add", "f.txt"], &repo, &home, &[])
            .status
            .success()
    );
    let ac2 = run_isolated(
        &["commit", "--no-verify"],
        &repo,
        &home,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        ac2.status.success(),
        "AC2 failed: {}",
        String::from_utf8_lossy(&ac2.stderr)
    );
    assert_eq!(head_msg_exact(&repo, &home), "msg", "AC2 MSG mismatch");

    // Clear config template before CLI test.
    let _ = run_isolated(&["config", "unset", "commit.template"], &repo, &home, &[]);

    // AC3 & AC6: `--template ":(optional)<existing>"` -> editor initial starts with `template line`, MSG == `msg\ntemplate line`.
    fs::write(repo.join("f.txt"), "3\n").unwrap();
    assert!(
        run_isolated(&["add", "f.txt"], &repo, &home, &[])
            .status
            .success()
    );
    let ac3 = run_isolated(
        &["commit", "--no-verify", "--template", &opt_existing],
        &repo,
        &home,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        ac3.status.success(),
        "AC3/AC6 failed: {}",
        String::from_utf8_lossy(&ac3.stderr)
    );
    let captured3 = fs::read_to_string(&capture_path).expect("read AC3 capture");
    assert!(
        captured3.starts_with("template line"),
        "AC3 editor initial buffer must start with `template line`, got:\n{captured3}"
    );
    assert_eq!(
        head_msg_exact(&repo, &home),
        "msg\ntemplate line",
        "AC6 MSG mismatch"
    );

    // AC4 & AC7: `commit.template=":(optional)<existing>"` -> editor initial starts with `template line`, MSG == `msg\ntemplate line`.
    assert!(
        run_isolated(
            &["config", "set", "commit.template", &opt_existing],
            &repo,
            &home,
            &[]
        )
        .status
        .success()
    );
    fs::write(repo.join("f.txt"), "4\n").unwrap();
    assert!(
        run_isolated(&["add", "f.txt"], &repo, &home, &[])
            .status
            .success()
    );
    let ac4 = run_isolated(
        &["commit", "--no-verify"],
        &repo,
        &home,
        &[("GIT_EDITOR", &editor_str)],
    );
    assert!(
        ac4.status.success(),
        "AC4/AC7 failed: {}",
        String::from_utf8_lossy(&ac4.stderr)
    );
    let captured4 = fs::read_to_string(&capture_path).expect("read AC4 capture");
    assert!(
        captured4.starts_with("template line"),
        "AC4 editor initial buffer must start with `template line`, got:\n{captured4}"
    );
    assert_eq!(
        head_msg_exact(&repo, &home),
        "msg\ntemplate line",
        "AC7 MSG mismatch"
    );

    // AC5: missing template WITHOUT `:(optional)` fails with LBR-IO-001 + V-6 SNAP-EQ.
    fs::write(repo.join("f.txt"), "5\n").unwrap();
    assert!(
        run_isolated(&["add", "f.txt"], &repo, &home, &[])
            .status
            .success()
    );
    #[cfg(feature = "storage-sqlite")]
    let snap_ac5 = if repo.join(".libra/libra.db").exists() {
        Some(
            super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap pre AC5"),
        )
    } else {
        None
    };
    let ac5 = run_isolated(
        &["commit", "--no-verify", "--template", &plain_missing],
        &repo,
        &home,
        &[("GIT_EDITOR", &editor_str), ("LIBRA_ERROR_JSON", "1")],
    );
    assert!(
        !ac5.status.success(),
        "AC5 must fail on missing non-optional template"
    );
    let stderr5 = String::from_utf8_lossy(&ac5.stderr);
    assert!(
        stderr5.contains("LBR-IO-001"),
        "AC5 expected LBR-IO-001, stderr:\n{stderr5}"
    );
    #[cfg(feature = "storage-sqlite")]
    if let Some(before) = snap_ac5 {
        let after = super::snapshot::capture_snapshot(&repo)
            .await
            .expect("snap post AC5");
        super::snapshot::assert_snap_eq(
            &before,
            &after,
            &super::snapshot::SnapCompareOptions::failed_command("commit"),
        );
    }
}

// ===========================================================================
// CS-23 / CS-23a / CS-23b verification tests (ADR-CS-04)
// ===========================================================================

#[cfg(unix)]
struct NestedTestChildGuard(Option<std::process::Child>);

#[cfg(unix)]
impl NestedTestChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> Option<&mut std::process::Child> {
        self.0.as_mut()
    }

    fn take(&mut self) -> Option<std::process::Child> {
        self.0.take()
    }
}

#[cfg(unix)]
impl Drop for NestedTestChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(unix)]
fn build_nested_editor_cmd(
    args: &[&str],
    cwd: &Path,
    env_root: &Path,
    extra_env: &[(&str, &str)],
) -> Command {
    let home = env_root.join("home");
    let config_home = home.join(".config");
    let global_db = env_root.join("global.db");
    let system_db = env_root.join("system.db");
    fs::create_dir_all(&config_home).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
        .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
        .env("LIBRA_TEST", "1")
        .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
        .env("LIBRA_COMMITTER_NAME", "Nested Tester")
        .env("LIBRA_COMMITTER_EMAIL", "nested@example.com")
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG")
        .env_remove("GIT_EDITOR")
        .env_remove("VISUAL")
        .env_remove("EDITOR")
        .env_remove(libra::internal::operation::COMMIT_EDITOR_REENTRY_TOKEN_ENV);
    for (k, v) in extra_env {
        command.env(k, v);
    }
    // Restore the private HOME last so no dynamic `extra_env` key can leak the
    // ambient host HOME/USERPROFILE into the launched child.
    command.env("HOME", &home).env("USERPROFILE", &home);
    command
}

#[cfg(unix)]
fn run_nested_editor_cmd(
    args: &[&str],
    cwd: &Path,
    env_root: &Path,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    build_nested_editor_cmd(args, cwd, env_root, extra_env)
        .output()
        .expect("run libra")
}

#[cfg(unix)]
fn init_nested_editor_repo(repo: &Path, env_root: &Path) -> String {
    fs::create_dir_all(repo).unwrap();
    let out = run_nested_editor_cmd(&["init"], repo, env_root, &[]);
    assert!(
        out.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        run_nested_editor_cmd(
            &["config", "user.name", "Nested Tester"],
            repo,
            env_root,
            &[]
        )
        .status
        .success()
    );
    assert!(
        run_nested_editor_cmd(
            &["config", "user.email", "nested@example.com"],
            repo,
            env_root,
            &[],
        )
        .status
        .success()
    );
    fs::write(repo.join("a.txt"), "base-a\n").unwrap();
    fs::write(repo.join("b.txt"), "base-b\n").unwrap();
    assert!(
        run_nested_editor_cmd(&["add", "a.txt", "b.txt"], repo, env_root, &[])
            .status
            .success()
    );
    let c0_out = run_nested_editor_cmd(
        &["commit", "--no-gpg-sign", "--no-verify", "-m", "base"],
        repo,
        env_root,
        &[],
    );
    assert!(
        c0_out.status.success(),
        "base commit failed: {}",
        String::from_utf8_lossy(&c0_out.stderr)
    );
    String::from_utf8_lossy(
        &run_nested_editor_cmd(&["rev-parse", "HEAD"], repo, env_root, &[]).stdout,
    )
    .trim()
    .to_string()
}

#[cfg(unix)]
fn write_exec_script(path: &Path, body: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

#[cfg(unix)]
async fn wait_for_marker_file(path: &Path, label: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for marker {label} at {}",
            path.display()
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// CS-23 AC1–AC8 (#784, ADR-CS-04): outer `commit` issues a restricted
/// single-use reentry token bound to `ScopeLease` + editor lifecycle.
#[cfg(unix)]
#[tokio::test]
async fn commit_nested_in_editor_reentry_token() {
    use std::process::Stdio;

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");
    let libra_bin = env!("CARGO_BIN_EXE_libra");

    // --- AC1, AC2, AC5, AC6, AC7 ---
    {
        let repo = tmp.path().join("repo-main");
        let c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "staged-for-nested\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let token_file = tmp.path().join("ac1-token.txt");
        let branch_rc = tmp.path().join("ac5-branch.rc");
        let branch_err = tmp.path().join("ac5-branch.err");
        let ext_ready = tmp.path().join("ac6-ext.ready");
        let ext_go = tmp.path().join("ac6-ext.go");
        let nested_rc = tmp.path().join("ac1-nested.rc");
        let nested_err = tmp.path().join("ac1-nested.err");
        let head_before_ret = tmp.path().join("ac1-head.txt");
        let oplog_before_ret = tmp.path().join("ac2-oplog.json");

        let editor_script = write_exec_script(
            &tmp.path().join("ed-ac1.sh"),
            &format!(
                r#"#!/bin/sh
printf '%s' "$LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN" > '{token_file}'
'{libra_bin}' branch x >/dev/null 2>'{branch_err}'
printf '%s' "$?" > '{branch_rc}'
printf 'ready' > '{ext_ready}'
while [ ! -f '{ext_go}' ]; do sleep 0.01; done
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested >/dev/null 2>'{nested_err}'
printf '%s' "$?" > '{nested_rc}'
'{libra_bin}' rev-parse HEAD > '{head_before_ret}'
'{libra_bin}' op log --json > '{oplog_before_ret}'
printf 'outer subject\n' > "$1"
"#,
                token_file = token_file.display(),
                libra_bin = libra_bin,
                branch_err = branch_err.display(),
                branch_rc = branch_rc.display(),
                ext_ready = ext_ready.display(),
                ext_go = ext_go.display(),
                nested_err = nested_err.display(),
                nested_rc = nested_rc.display(),
                head_before_ret = head_before_ret.display(),
                oplog_before_ret = oplog_before_ret.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[("GIT_EDITOR", &editor_script)],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer commit"),
        );

        wait_for_marker_file(&ext_ready, "AC6 ext_ready").await;

        // AC6: external (non-editor, no token) `libra commit` fails while outer holds lease.
        let ext_out = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "ext",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(!ext_out.status.success(), "AC6: external commit must fail");
        let ext_stderr = String::from_utf8_lossy(&ext_out.stderr);
        assert!(
            ext_stderr.contains("operation scope lease is already held"),
            "AC6: expected 'operation scope lease is already held', got:\n{ext_stderr}"
        );

        fs::write(&ext_go, "go").unwrap();
        let _outer_out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer");

        // AC5: non-`commit` write command (`libra branch x`) inside editor failed with lease busy.
        assert_ne!(
            fs::read_to_string(&branch_rc).unwrap().trim(),
            "0",
            "AC5: libra branch x inside editor must fail"
        );
        let branch_stderr = fs::read_to_string(&branch_err).unwrap();
        assert!(
            branch_stderr.contains("operation scope lease is already held"),
            "AC5: expected 'operation scope lease is already held', got:\n{branch_stderr}"
        );

        // AC1: nested `libra commit -m nested` succeeded and moved HEAD before editor returned.
        assert_eq!(
            fs::read_to_string(&nested_rc).unwrap().trim(),
            "0",
            "AC1: nested commit failed: {}",
            fs::read_to_string(&nested_err).unwrap()
        );
        let nested_head = fs::read_to_string(&head_before_ret)
            .unwrap()
            .trim()
            .to_string();
        assert_ne!(nested_head, c0, "AC1: HEAD must move to nested commit");
        let subj = String::from_utf8_lossy(
            &run_nested_editor_cmd(
                &["log", "-1", "--format=%s", &nested_head],
                &repo,
                &env_root,
                &[],
            )
            .stdout,
        )
        .trim()
        .to_string();
        assert_eq!(subj, "nested", "AC1: nested commit subject");

        // AC2: nested commit has an independent entry in operation-log.
        let oplog_raw = fs::read_to_string(&oplog_before_ret).unwrap();
        let oplog_json: serde_json::Value =
            serde_json::from_str(oplog_raw.trim()).expect("parse op log json");
        let entries = oplog_json["data"]["entries"]
            .as_array()
            .or_else(|| oplog_json["data"]["operations"].as_array())
            .unwrap_or_else(|| panic!("AC2: unexpected op log json shape: {oplog_raw}"));
        let has_nested_commit_op = entries.iter().any(|entry| {
            let cmd = entry["command_name"]
                .as_str()
                .or_else(|| entry["command"].as_str());
            let status = entry["status"].as_str();
            cmd == Some("commit")
                && matches!(
                    status,
                    Some("succeeded" | "success" | "Success" | "completed")
                )
        });
        assert!(
            has_nested_commit_op,
            "AC2: nested commit must have an independent succeeded operation-log entry:\n{oplog_raw}"
        );

        // AC7: after editor exits, carrying the old token fails with
        // `commit editor reentry token is not active` (plus V-6 SNAP-EQ).
        let saved_token = fs::read_to_string(&token_file).unwrap();
        assert!(
            !saved_token.is_empty(),
            "editor must have received reentry token"
        );
        #[cfg(feature = "storage-sqlite")]
        let snap_pre_ac7 = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("snap pre AC7"),
            )
        } else {
            None
        };
        let late_out = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "late",
            ],
            &repo,
            &env_root,
            &[(
                libra::internal::operation::COMMIT_EDITOR_REENTRY_TOKEN_ENV,
                &saved_token,
            )],
        );
        assert!(
            !late_out.status.success(),
            "AC7: post-revoke token reuse must fail"
        );
        let late_stderr = String::from_utf8_lossy(&late_out.stderr);
        assert!(
            late_stderr.contains("commit editor reentry token is not active"),
            "AC7: expected 'commit editor reentry token is not active', got:\n{late_stderr}"
        );
        #[cfg(feature = "storage-sqlite")]
        if let Some(before) = snap_pre_ac7 {
            let after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("snap post AC7");
            super::snapshot::assert_snap_eq(
                &before,
                &after,
                &super::snapshot::SnapCompareOptions::failed_command("commit"),
            );
        }
    }

    // --- AC3 & AC4: two concurrent nested commits race for the same token ---
    {
        let repo = tmp.path().join("repo-race");
        let c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "race-content\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let rc1 = tmp.path().join("ac3-rc1");
        let rc2 = tmp.path().join("ac3-rc2");
        let err1 = tmp.path().join("ac3-err1");
        let err2 = tmp.path().join("ac3-err2");
        let editor_race = write_exec_script(
            &tmp.path().join("ed-race.sh"),
            &format!(
                r#"#!/bin/sh
'{libra_bin}' commit --no-gpg-sign --no-verify --allow-empty -m nested1 >/dev/null 2>'{err1}' &
p1=$!
'{libra_bin}' commit --no-gpg-sign --no-verify --allow-empty -m nested2 >/dev/null 2>'{err2}' &
p2=$!
wait "$p1"; printf '%s' "$?" > '{rc1}'
wait "$p2"; printf '%s' "$?" > '{rc2}'
printf 'outer\n' > "$1"
"#,
                libra_bin = libra_bin,
                err1 = err1.display(),
                err2 = err2.display(),
                rc1 = rc1.display(),
                rc2 = rc2.display(),
            ),
        );

        let _ = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[("GIT_EDITOR", &editor_race)],
        );
        let code1: i32 = fs::read_to_string(&rc1).unwrap().trim().parse().unwrap();
        let code2: i32 = fs::read_to_string(&rc2).unwrap().trim().parse().unwrap();
        let stderr1 = fs::read_to_string(&err1).unwrap();
        let stderr2 = fs::read_to_string(&err2).unwrap();
        assert!(
            (code1 == 0) ^ (code2 == 0),
            "AC3: exactly one racing nested commit must succeed (rc1={code1}, rc2={code2})\nerr1:\n{stderr1}\nerr2:\n{stderr2}"
        );
        let loser_stderr = if code1 != 0 { &stderr1 } else { &stderr2 };
        assert!(
            loser_stderr.contains("commit editor reentry token already claimed"),
            "AC4: loser stderr must contain 'commit editor reentry token already claimed', got:\n{loser_stderr}"
        );
        // Verify exactly 1 nested commit was created on top of c0.
        let log_lines: Vec<String> = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["log", "--oneline"], &repo, &env_root, &[]).stdout,
        )
        .lines()
        .map(str::to_string)
        .collect();
        assert_eq!(
            log_lines.len(),
            2,
            "AC3: expected exactly 2 commits total (c0 + 1 nested), got:\n{log_lines:?} (c0={c0})"
        );
    }

    // --- AC8: claim vs revoke interleaving in BOTH orders ---
    // Order 1: Revoke wins (nested pauses before claim -> outer revokes & commits -> nested rejected)
    {
        let repo = tmp.path().join("repo-ac8-revoke-wins");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac8-1\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let before_claim_ready = tmp.path().join("ac8-1-before-claim.ready");
        let before_claim_go = tmp.path().join("ac8-1-before-claim.go");
        let nested_pid_file = tmp.path().join("ac8-1-nested.pid");
        let nested_err = tmp.path().join("ac8-1-nested.err");
        let nested_done = tmp.path().join("ac8-1-nested.done");

        let editor_script = write_exec_script(
            &tmp.path().join("ed-ac8-1.sh"),
            &format!(
                r#"#!/bin/sh
(
  LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_CLAIM_READY_PATH='{ready}' \
  LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_CLAIM_GO_PATH='{go}' \
  '{libra_bin}' commit --no-gpg-sign --no-verify --allow-empty -m nested-lost >/dev/null 2>'{err}' </dev/null
  printf '%s' "$?" > '{done}'
) >/dev/null 2>&1 </dev/null &
printf '%s' "$!" > '{pid_file}'
while [ ! -f '{ready}' ]; do sleep 0.01; done
printf 'outer wins\n' > "$1"
"#,
                ready = before_claim_ready.display(),
                go = before_claim_go.display(),
                libra_bin = libra_bin,
                err = nested_err.display(),
                done = nested_done.display(),
                pid_file = nested_pid_file.display(),
            ),
        );

        let outer_out = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[("GIT_EDITOR", &editor_script)],
        );
        assert!(
            outer_out.status.success(),
            "AC8 Order 1: outer commit must succeed when revoke wins: {}",
            String::from_utf8_lossy(&outer_out.stderr)
        );
        fs::write(&before_claim_go, "go").unwrap();
        wait_for_marker_file(&nested_done, "AC8-1 nested done").await;
        assert_ne!(
            fs::read_to_string(&nested_done).unwrap().trim(),
            "0",
            "AC8 Order 1: nested commit after revoke must fail"
        );
        let n_err = fs::read_to_string(&nested_err).unwrap();
        assert!(
            n_err.contains("commit editor reentry token is not active"),
            "AC8 Order 1: expected inactive token error, got:\n{n_err}"
        );
        let subj = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["log", "-1", "--format=%s"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(subj, "outer wins", "AC8 Order 1: HEAD must be outer commit");
    }

    // Order 2: Claim wins (nested claims & registers identity before outer tries to revoke)
    {
        let repo = tmp.path().join("repo-ac8-claim-wins");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac8-2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let after_claim_ready = tmp.path().join("ac8-2-after-claim.ready");
        let after_claim_go = tmp.path().join("ac8-2-after-claim.go");
        let before_revoke_ready = tmp.path().join("ac8-2-before-revoke.ready");
        let before_revoke_go = tmp.path().join("ac8-2-before-revoke.go");
        let nested_done = tmp.path().join("ac8-2-nested.done");

        let editor_script = write_exec_script(
            &tmp.path().join("ed-ac8-2.sh"),
            &format!(
                r#"#!/bin/sh
(
  LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH='{ac_ready}' \
  LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH='{ac_go}' \
  '{libra_bin}' commit --no-gpg-sign --no-verify -m nested-claimed-first >/dev/null 2>&1 </dev/null
  printf '%s' "$?" > '{done}'
) >/dev/null 2>&1 </dev/null &
while [ ! -f '{ac_ready}' ]; do sleep 0.01; done
printf 'outer loses\n' > "$1"
"#,
                ac_ready = after_claim_ready.display(),
                ac_go = after_claim_go.display(),
                libra_bin = libra_bin,
                done = nested_done.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[
                    ("GIT_EDITOR", &editor_script),
                    (
                        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_READY_PATH",
                        before_revoke_ready.to_str().unwrap(),
                    ),
                    (
                        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_GO_PATH",
                        before_revoke_go.to_str().unwrap(),
                    ),
                ],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer AC8-2"),
        );

        wait_for_marker_file(&before_revoke_ready, "AC8-2 before_revoke_ready").await;

        // Inspect persisted reentry guard BEFORE outer proceeds and BEFORE nested mutates.
        let guard_bytes = fs::read(repo.join(".libra/info/commit-editor-reentry.json"))
            .expect("AC8-2 guard file must exist");
        let guard: libra::internal::operation::ReentryGuardRecord =
            serde_json::from_slice(&guard_bytes).expect("parse guard json");
        let claimed_pid: u32 = fs::read_to_string(&after_claim_ready)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            guard.state,
            libra::internal::operation::ReentryGuardState::Claimed,
            "AC8 Order 2: guard must be claimed before nested writes"
        );
        let claim = guard
            .claim
            .as_ref()
            .expect("AC8 Order 2: claim identity must be registered");
        assert_eq!(claim.pid, claimed_pid, "AC8 Order 2: registered PID");
        #[cfg(target_os = "linux")]
        assert!(
            claim.start_time.is_some(),
            "AC8 Order 2: registered non-reusable start_time"
        );

        fs::write(&before_revoke_go, "go").unwrap();
        fs::write(&after_claim_go, "go").unwrap();
        let outer_out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer AC8-2");
        wait_for_marker_file(&nested_done, "AC8-2 nested done").await;
        assert_eq!(
            fs::read_to_string(&nested_done).unwrap().trim(),
            "0",
            "AC8 Order 2: claimed nested commit must succeed"
        );
        assert!(
            !outer_out.status.success(),
            "AC8 Order 2: outer must abort after nested commit mutated HEAD"
        );
        let subj = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["log", "-1", "--format=%s"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(subj, "nested-claimed-first");
    }
}

/// CS-23a AC1–AC8 (#784, ADR-CS-04): outer `commit` bounded wait, timeout
/// termination of verified controlled process tree, crash safety (SIGKILL on
/// outer), PID reuse protection, and termination-failure safety.
#[cfg(unix)]
#[tokio::test]
async fn commit_nested_editor_wait_and_termination() {
    use std::process::Stdio;

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");
    let libra_bin = env!("CARGO_BIN_EXE_libra");

    // --- AC1: outer waits while claimed nested commit is paused ---
    {
        let repo = tmp.path().join("repo-ac1");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac1\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let ready = tmp.path().join("ac1.ready");
        let go = tmp.path().join("ac1.go");
        let ed_exited = tmp.path().join("ac1.ed-exited");
        let editor = write_exec_script(
            &tmp.path().join("ed-23a-ac1.sh"),
            &format!(
                r#"#!/bin/sh
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH='{ready}' \
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH='{go}' \
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-ac1 >/dev/null 2>&1 </dev/null &
while [ ! -f '{ready}' ]; do sleep 0.01; done
printf 'outer\n' > "$1"
printf 'done' > '{ed_exited}'
"#,
                ready = ready.display(),
                go = go.display(),
                libra_bin = libra_bin,
                ed_exited = ed_exited.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[
                    ("GIT_EDITOR", &editor),
                    (
                        libra::internal::operation::TEST_COMMIT_NESTED_WAIT_MS_ENV,
                        "5000",
                    ),
                ],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer AC1"),
        );

        wait_for_marker_file(&ed_exited, "AC1 editor exited").await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert!(
            outer.as_mut().unwrap().try_wait().unwrap().is_none(),
            "AC1: outer must not return while claimed nested commit is still paused"
        );
        fs::write(&go, "go").unwrap();
        let _out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer AC1");
        let subj = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["log", "-1", "--format=%s"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(subj, "nested-ac1");
    }

    // --- AC2, AC3, AC4: bounded timeout terminates controlled tree & holds lease ---
    {
        let repo = tmp.path().join("repo-ac234");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac234\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        // Controlled descendant child spawned by nested commit's pre-commit hook.
        // Place marker files inside `repo` so the repository-hook Landlock
        // sandbox permits the hook to write them.
        let hook_ready = repo.join(".ac234-hook.ready");
        let child_pid_file = repo.join(".ac234-child.pid");
        let _hook = write_exec_script(
            &repo.join(".libra/hooks/pre-commit"),
            &format!(
                r#"#!/bin/sh
sleep 60 </dev/null >/dev/null 2>&1 &
spid=$!
printf '%s' "$spid" > '{child_pid_file}'
printf 'hook-ready' > '{hook_ready}'
wait "$spid"
"#,
                child_pid_file = child_pid_file.display(),
                hook_ready = hook_ready.display(),
            ),
        );

        let nested_pid_file = tmp.path().join("ac234-nested.pid");
        let before_revoke_ready = tmp.path().join("ac234-before-revoke.ready");
        let before_revoke_go = tmp.path().join("ac234-before-revoke.go");
        let before_revoke_ready_str = before_revoke_ready.to_string_lossy().to_string();
        let before_revoke_go_str = before_revoke_go.to_string_lossy().to_string();
        let editor = write_exec_script(
            &tmp.path().join("ed-23a-ac234.sh"),
            &format!(
                r#"#!/bin/sh
unset LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_READY_PATH
unset LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_GO_PATH
'{libra_bin}' commit --no-gpg-sign -m nested-hang >/dev/null 2>&1 </dev/null &
printf '%s' "$!" > '{nested_pid_file}'
while [ ! -f '{hook_ready}' ]; do sleep 0.01; done
printf 'outer\n' > "$1"
"#,
                libra_bin = libra_bin,
                nested_pid_file = nested_pid_file.display(),
                hook_ready = hook_ready.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[
                    ("GIT_EDITOR", &editor),
                    (
                        libra::internal::operation::TEST_COMMIT_NESTED_WAIT_MS_ENV,
                        "500",
                    ),
                    (
                        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_READY_PATH",
                        &before_revoke_ready_str,
                    ),
                    (
                        "LIBRA_TEST_COMMIT_REENTRY_PAUSE_BEFORE_REVOKE_GO_PATH",
                        &before_revoke_go_str,
                    ),
                ],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer AC234"),
        );

        // Unblock `outer` and kill the host-namespace nested commit tree on
        // unwind so an early assertion failure cannot leak 60s orphans under
        // nextest. Never kill PIDs read from `child_pid_file`: hook children
        // may run inside a `bwrap` PID namespace with low namespace-local PIDs.
        struct Ac234CleanupGuard {
            go_path: std::path::PathBuf,
            nested_pid_file: std::path::PathBuf,
            armed: bool,
        }
        impl Drop for Ac234CleanupGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let _ = fs::write(&self.go_path, "go");
                let Ok(raw) = fs::read_to_string(&self.nested_pid_file) else {
                    return;
                };
                let Ok(root_pid) = raw.trim().parse::<u32>() else {
                    return;
                };
                if root_pid <= 1 {
                    return;
                }
                #[cfg(target_os = "linux")]
                {
                    let mut procs: Vec<(u32, u32)> = Vec::new();
                    if let Ok(entries) = fs::read_dir("/proc") {
                        for entry in entries.flatten() {
                            let Some(pid) = entry
                                .file_name()
                                .to_str()
                                .and_then(|s| s.parse::<u32>().ok())
                            else {
                                continue;
                            };
                            if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat"))
                                && let Some(rparen) = stat.rfind(')')
                                && let Some(after) = stat.get(rparen + 1..)
                            {
                                let fields: Vec<&str> = after.split_ascii_whitespace().collect();
                                if fields.len() > 1
                                    && let (Some(st), Ok(ppid)) =
                                        (fields[0].chars().next(), fields[1].parse::<u32>())
                                    && !matches!(st, 'Z' | 'X' | 'x')
                                {
                                    procs.push((pid, ppid));
                                }
                            }
                        }
                    }
                    let mut targets = Vec::new();
                    let mut queue = std::collections::VecDeque::new();
                    let mut seen = std::collections::HashSet::new();
                    queue.push_back(root_pid);
                    seen.insert(root_pid);
                    while let Some(parent) = queue.pop_front() {
                        targets.push(parent);
                        for &(pid, ppid) in &procs {
                            if ppid == parent && pid > 1 && seen.insert(pid) {
                                queue.push_back(pid);
                            }
                        }
                    }
                    for pid in targets.into_iter().rev() {
                        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
                    }
                }
                #[cfg(not(target_os = "linux"))]
                {
                    let root_str = root_pid.to_string();
                    let _ = Command::new("pkill").args(["-9", "-P", &root_str]).status();
                    let _ = Command::new("kill").args(["-9", &root_str]).status();
                }
            }
        }
        let mut ac234_cleanup = Ac234CleanupGuard {
            go_path: before_revoke_go.clone(),
            nested_pid_file: nested_pid_file.clone(),
            armed: true,
        };

        // Wait until the nested hook is live AND outer has entered
        // `finish_after_editor` (pausing before the bounded wait timeout clock
        // starts) so `/proc` inspection and the AC4 concurrent external commit
        // run deterministically while outer holds `ScopeLease`, without racing
        // against the 500ms termination timeout under CI CPU contention.
        wait_for_marker_file(&hook_ready, "AC234 hook_ready").await;
        wait_for_marker_file(
            &before_revoke_ready,
            "AC234 outer entered finish_after_editor",
        )
        .await;
        let nested_pid: u32 = fs::read_to_string(&nested_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _inner_child_pid = fs::read_to_string(&child_pid_file).unwrap();
        let guard_bytes = fs::read(repo.join(".libra/info/commit-editor-reentry.json"))
            .expect("guard file during wait");
        let guard: libra::internal::operation::ReentryGuardRecord =
            serde_json::from_slice(&guard_bytes).expect("parse guard");
        let nested_ident = guard.claim.expect("nested claim identity");
        assert_eq!(nested_ident.pid, nested_pid);

        // Collect all live host-namespace descendants of `nested_pid` (hook
        // sandbox wrapper, shell, and `sleep 60`) with their non-reusable start
        // times so we verify real host-PID tree termination (not PID-namespace
        // local PIDs from inside bwrap).
        #[cfg(target_os = "linux")]
        let host_descendants: Vec<libra::internal::operation::ReentryProcessIdentity> = {
            let mut procs: Vec<(u32, u32, u64)> = Vec::new();
            for entry in fs::read_dir("/proc").unwrap().flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if let Ok(raw) = fs::read_to_string(format!("/proc/{pid}/stat"))
                    && let Some(rparen) = raw.rfind(')')
                    && let Some(after) = raw.get(rparen + 1..)
                {
                    let fields: Vec<&str> = after.split_ascii_whitespace().collect();
                    if fields.len() > 19
                        && let (Some(st), Ok(ppid), Ok(starttime)) = (
                            fields[0].chars().next(),
                            fields[1].parse::<u32>(),
                            fields[19].parse::<u64>(),
                        )
                        && !matches!(st, 'Z' | 'X' | 'x')
                    {
                        procs.push((pid, ppid, starttime));
                    }
                }
            }
            let mut out = Vec::new();
            let mut queue = std::collections::VecDeque::new();
            let mut seen = std::collections::HashSet::new();
            queue.push_back(nested_pid);
            seen.insert(nested_pid);
            while let Some(parent) = queue.pop_front() {
                for &(pid, ppid, starttime) in &procs {
                    if ppid == parent && seen.insert(pid) {
                        out.push(libra::internal::operation::ReentryProcessIdentity {
                            pid,
                            start_time: Some(starttime),
                            claim_id: format!("desc-{pid}"),
                        });
                        queue.push_back(pid);
                    }
                }
            }
            assert!(
                !out.is_empty(),
                "AC2: expected at least one live host-namespace descendant of nested commit {nested_pid}"
            );
            out
        };

        // AC4: external concurrent `libra commit` fails while outer waits & terminates.
        let ext = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "ext-ac4",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !ext.status.success(),
            "AC4: external commit must fail during wait"
        );
        assert!(
            String::from_utf8_lossy(&ext.stderr).contains("operation scope lease is already held"),
            "AC4 stderr: {}",
            String::from_utf8_lossy(&ext.stderr)
        );

        // Release outer into its bounded wait timeout so AC3 & AC2 verify
        // timeout failure and full controlled process-tree termination.
        fs::write(&before_revoke_go, "go").unwrap();

        let outer_out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer AC234");
        assert!(
            !outer_out.status.success(),
            "AC3: outer must fail on timeout"
        );
        let outer_stderr = String::from_utf8_lossy(&outer_out.stderr);
        assert!(
            outer_stderr.contains("timed out waiting for nested commit"),
            "AC3: expected 'timed out waiting for nested commit', got:\n{outer_stderr}"
        );

        // AC2: controlled process tree (both nested commit and every verified
        // host-namespace descendant) must ALREADY be exited when outer returns.
        #[cfg(target_os = "linux")]
        {
            assert_eq!(
                libra::internal::operation::inspect_process_identity(&nested_ident),
                libra::internal::operation::ProcessLiveness::Exited,
                "AC2: nested commit process must already be exited before outer returns"
            );
            for desc in &host_descendants {
                assert_eq!(
                    libra::internal::operation::inspect_process_identity(desc),
                    libra::internal::operation::ProcessLiveness::Exited,
                    "AC2: controlled descendant process {} must already be exited before outer returns",
                    desc.pid
                );
            }
        }
        ac234_cleanup.armed = false;
    }

    // --- AC5: SIGKILL on outer keeps exclusive guard alive while nested is paused ---
    {
        let repo = tmp.path().join("repo-ac5");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac5\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let ready = tmp.path().join("ac5.ready");
        let go = tmp.path().join("ac5.go");
        let ed_hold = tmp.path().join("ac5.ed-hold");
        let editor = write_exec_script(
            &tmp.path().join("ed-23a-ac5.sh"),
            &format!(
                r#"#!/bin/sh
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH='{ready}' \
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH='{go}' \
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-survives-sigkill >/dev/null 2>&1 </dev/null &
while [ ! -f '{ready}' ]; do sleep 0.01; done
while [ ! -f '{ed_hold}' ]; do sleep 0.01; done
printf 'outer\n' > "$1"
"#,
                ready = ready.display(),
                go = go.display(),
                libra_bin = libra_bin,
                ed_hold = ed_hold.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[("GIT_EDITOR", &editor)],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer AC5"),
        );

        wait_for_marker_file(&ready, "AC5 nested ready").await;
        let nested_pid: u32 = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();
        let guard_bytes =
            fs::read(repo.join(".libra/info/commit-editor-reentry.json")).expect("AC5 guard file");
        let guard: libra::internal::operation::ReentryGuardRecord =
            serde_json::from_slice(&guard_bytes).expect("parse AC5 guard");
        let nested_ident = guard.claim.expect("AC5 claim identity");
        assert_eq!(nested_ident.pid, nested_pid);

        // SIGKILL outer and reap it so its `operation-v2.lock` flock is released by the OS.
        let mut outer_child = outer.take().unwrap();
        outer_child.kill().expect("SIGKILL outer");
        let _ = outer_child.wait().expect("reap SIGKILLed outer");
        fs::write(&ed_hold, "go").unwrap();

        // While nested is STILL paused, external concurrent `libra commit` must fail.
        let ext = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "intruder",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !ext.status.success(),
            "AC5: external commit must fail while nested commit is still active after outer SIGKILL"
        );
        assert!(
            String::from_utf8_lossy(&ext.stderr).contains("operation scope lease is already held"),
            "AC5 stderr: {}",
            String::from_utf8_lossy(&ext.stderr)
        );

        // Unblock nested commit and wait until it exits cleanly.
        fs::write(&go, "go").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while libra::internal::operation::inspect_process_identity(&nested_ident)
            == libra::internal::operation::ProcessLiveness::AliveMatch
            && std::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let subj = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["log", "-1", "--format=%s"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(subj, "nested-survives-sigkill");
    }

    // --- AC6 & AC7: PID reuse protection (decoy receives NO signal + mutex kept) ---
    {
        let repo = tmp.path().join("repo-ac67");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac67\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let mut decoy = NestedTestChildGuard::new(
            Command::new("sleep")
                .arg("60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn decoy process"),
        );
        let decoy_pid = decoy.as_mut().unwrap().id();

        let ready = tmp.path().join("ac67.ready");
        let go = tmp.path().join("ac67.go");
        let ed_go = tmp.path().join("ac67.ed-go");
        let editor = write_exec_script(
            &tmp.path().join("ed-23a-ac67.sh"),
            &format!(
                r#"#!/bin/sh
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH='{ready}' \
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH='{go}' \
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-reused >/dev/null 2>&1 </dev/null &
while [ ! -f '{ready}' ]; do sleep 0.01; done
while [ ! -f '{ed_go}' ]; do sleep 0.01; done
printf 'outer\n' > "$1"
"#,
                ready = ready.display(),
                go = go.display(),
                libra_bin = libra_bin,
                ed_go = ed_go.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[
                    ("GIT_EDITOR", &editor),
                    (
                        libra::internal::operation::TEST_COMMIT_NESTED_WAIT_MS_ENV,
                        "200",
                    ),
                ],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer AC67"),
        );

        wait_for_marker_file(&ready, "AC67 nested ready").await;
        let real_nested_pid: u32 = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();

        // Simulate registered PID being reused by `decoy_pid` (distinct start_time).
        let guard_path = repo.join(".libra/info/commit-editor-reentry.json");
        let mut guard: libra::internal::operation::ReentryGuardRecord =
            serde_json::from_slice(&fs::read(&guard_path).unwrap()).unwrap();
        if let Some(claim) = guard.claim.as_mut() {
            claim.pid = decoy_pid;
            // Ensure guaranteed start_time mismatch even if started on same tick.
            claim.start_time = Some(1);
        }
        let tmp_guard = guard_path.with_extension("json.patch");
        fs::write(&tmp_guard, serde_json::to_vec(&guard).unwrap()).unwrap();
        fs::rename(&tmp_guard, &guard_path).unwrap();

        fs::write(&ed_go, "go").unwrap();
        let outer_out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer AC67");
        assert!(
            !outer_out.status.success(),
            "AC6/AC7: outer must fail on PID reuse"
        );

        // AC6: decoy process MUST still be alive (never received any termination signal).
        assert!(
            decoy.as_mut().unwrap().try_wait().unwrap().is_none(),
            "AC6: unrelated process reusing PID must NOT receive termination signal"
        );

        // AC7: external concurrent `libra commit` fails with scope lease held (safety lockout).
        let ext = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "ext-ac7",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !ext.status.success(),
            "AC7: external commit must remain locked out"
        );
        assert!(
            String::from_utf8_lossy(&ext.stderr).contains("operation scope lease is already held"),
            "AC7 stderr: {}",
            String::from_utf8_lossy(&ext.stderr)
        );

        // Clean up paused nested child so tempdir drops cleanly.
        let _ = Command::new("kill")
            .args(["-9", &real_nested_pid.to_string()])
            .status();
    }

    // --- AC8: termination failure keeps mutex held ---
    {
        let repo = tmp.path().join("repo-ac8");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ac8\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );

        let ready = tmp.path().join("ac8.ready");
        let go = tmp.path().join("ac8.go");
        let editor = write_exec_script(
            &tmp.path().join("ed-23a-ac8.sh"),
            &format!(
                r#"#!/bin/sh
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_READY_PATH='{ready}' \
LIBRA_TEST_COMMIT_REENTRY_PAUSE_AFTER_CLAIM_GO_PATH='{go}' \
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-termfail >/dev/null 2>&1 </dev/null &
while [ ! -f '{ready}' ]; do sleep 0.01; done
printf 'outer\n' > "$1"
"#,
                ready = ready.display(),
                go = go.display(),
                libra_bin = libra_bin,
            ),
        );

        let outer_out = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[
                ("GIT_EDITOR", &editor),
                (
                    libra::internal::operation::TEST_COMMIT_NESTED_WAIT_MS_ENV,
                    "150",
                ),
                ("LIBRA_TEST_COMMIT_NESTED_FAIL_TERMINATE", "1"),
            ],
        );
        assert!(
            !outer_out.status.success(),
            "AC8: outer must fail when termination fails"
        );
        let real_nested_pid: u32 = fs::read_to_string(&ready).unwrap().trim().parse().unwrap();

        let ext = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "ext-ac8",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !ext.status.success(),
            "AC8: external commit must remain locked out after termination failure"
        );
        assert!(
            String::from_utf8_lossy(&ext.stderr).contains("operation scope lease is already held"),
            "AC8 stderr: {}",
            String::from_utf8_lossy(&ext.stderr)
        );

        let _ = Command::new("kill")
            .args(["-9", &real_nested_pid.to_string()])
            .status();
    }
}

/// CS-23b AC1–AC7 (#784, ADR-CS-04): outer `commit` detects nested changes in
/// HEAD/refs, index, and worktree under held `ScopeLease`, aborts with
/// `LBR-CONFLICT-002`, preserves nested commit & independent operation-log entry,
/// keeps outer operation-log before/after isolated from nested ref changes, and
/// holds `ScopeLease` until finalization completes.
#[cfg(unix)]
#[tokio::test]
async fn commit_nested_editor_state_and_oplog_isolation() {
    use std::process::Stdio;

    let tmp = tempdir().unwrap();
    let env_root = tmp.path().join("env");
    let libra_bin = env!("CARGO_BIN_EXE_libra");

    fn assert_conflict_002(out: &std::process::Output, label: &str) {
        assert!(!out.status.success(), "{label}: outer commit must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let json_line = stderr
            .lines()
            .rev()
            .find(|line| line.trim_start().starts_with('{'))
            .unwrap_or_else(|| panic!("{label}: expected JSON error line in stderr:\n{stderr}"));
        let parsed: serde_json::Value = serde_json::from_str(json_line)
            .unwrap_or_else(|e| panic!("{label}: expected valid JSON error line ({e}):\n{stderr}"));
        assert_eq!(
            parsed["error_code"].as_str(),
            Some("LBR-CONFLICT-002"),
            "{label}: expected LBR-CONFLICT-002, got:\n{stderr}"
        );
    }

    // --- AC1: ref scenario (nested commit advances HEAD) ---
    {
        let repo = tmp.path().join("repo-ref");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "ref-v2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let editor = write_exec_script(
            &tmp.path().join("ed-23b-ref.sh"),
            &format!(
                "#!/bin/sh\n'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-ref >/dev/null 2>&1\nprintf 'outer\\n' > \"$1\"\n"
            ),
        );
        let out = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[("GIT_EDITOR", &editor), ("LIBRA_ERROR_JSON", "1")],
        );
        assert_conflict_002(&out, "AC1 ref scenario");
    }

    // --- AC2: index scenario (raw `.libra/index` copy without Libra write command) ---
    {
        let repo = tmp.path().join("repo-index");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "idx-a-v2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let original_index_bytes = fs::read(repo.join(".libra/index")).unwrap();
        // Prepare an index snapshot that also stages a change to `b.txt`, then
        // restore the worktree & original index so HEAD/refs/worktree are unchanged.
        fs::write(repo.join("b.txt"), "idx-b-v2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "b.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let prepared_index = tmp.path().join("ac2-prepared.index");
        fs::copy(repo.join(".libra/index"), &prepared_index).unwrap();
        fs::write(repo.join("b.txt"), "base-b\n").unwrap();
        fs::write(repo.join(".libra/index"), &original_index_bytes).unwrap();

        let editor = write_exec_script(
            &tmp.path().join("ed-23b-index.sh"),
            &format!(
                "#!/bin/sh\ncp '{}' '{}'\nprintf 'outer\\n' > \"$1\"\n",
                prepared_index.display(),
                repo.join(".libra/index").display(),
            ),
        );
        let out = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[("GIT_EDITOR", &editor), ("LIBRA_ERROR_JSON", "1")],
        );
        assert_conflict_002(&out, "AC2 index scenario");
    }

    // --- AC3: worktree scenario (tracked file edited directly; HEAD/refs/index unchanged) ---
    {
        let repo = tmp.path().join("repo-wt");
        let _c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "wt-a-v2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let editor = write_exec_script(
            &tmp.path().join("ed-23b-wt.sh"),
            &format!(
                "#!/bin/sh\nprintf 'worktree-edited\\n' > '{}'\nprintf 'outer\\n' > \"$1\"\n",
                repo.join("b.txt").display(),
            ),
        );
        let out = run_nested_editor_cmd(
            &["commit", "--no-gpg-sign", "--no-verify"],
            &repo,
            &env_root,
            &[("GIT_EDITOR", &editor), ("LIBRA_ERROR_JSON", "1")],
        );
        assert_conflict_002(&out, "AC3 worktree scenario");
    }

    // --- AC4, AC5, AC6, AC7: combined scenario + S_n SNAP-EQ + op-log isolation + finalize lock ---
    {
        let repo = tmp.path().join("repo-combined");
        let c0 = init_nested_editor_repo(&repo, &env_root);
        fs::write(repo.join("a.txt"), "comb-a-v2\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "a.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let orig_idx = fs::read(repo.join(".libra/index")).unwrap();
        // Pre-prepare index bytes with `b.txt` staged too so blob exists in objects.
        fs::write(repo.join("b.txt"), "comb-b-staged\n").unwrap();
        assert!(
            run_nested_editor_cmd(&["add", "b.txt"], &repo, &env_root, &[])
                .status
                .success()
        );
        let prepared_idx = tmp.path().join("ac4-prepared.index");
        fs::copy(repo.join(".libra/index"), &prepared_idx).unwrap();
        fs::write(repo.join("b.txt"), "base-b\n").unwrap();
        fs::write(repo.join(".libra/index"), &orig_idx).unwrap();

        let sn_ready = tmp.path().join("ac4-sn.ready");
        let sn_go = tmp.path().join("ac4-sn.go");
        let fin_ready = tmp.path().join("ac7-fin.ready");
        let fin_go = tmp.path().join("ac7-fin.go");

        let editor = write_exec_script(
            &tmp.path().join("ed-23b-comb.sh"),
            &format!(
                r#"#!/bin/sh
'{libra_bin}' commit --no-gpg-sign --no-verify -m nested-combined >/dev/null 2>&1
cp '{prepared_idx}' '{live_idx}'
printf 'comb-b-worktree\n' > '{b_path}'
printf 'outer\n' > "$1"
printf 'sn' > '{sn_ready}'
while [ ! -f '{sn_go}' ]; do sleep 0.01; done
"#,
                libra_bin = libra_bin,
                prepared_idx = prepared_idx.display(),
                live_idx = repo.join(".libra/index").display(),
                b_path = repo.join("b.txt").display(),
                sn_ready = sn_ready.display(),
                sn_go = sn_go.display(),
            ),
        );

        let mut outer = NestedTestChildGuard::new(
            build_nested_editor_cmd(
                &["commit", "--no-gpg-sign", "--no-verify"],
                &repo,
                &env_root,
                &[
                    ("GIT_EDITOR", &editor),
                    ("LIBRA_ERROR_JSON", "1"),
                    (
                        "LIBRA_TEST_COMMIT_OUTER_FINALIZE_PAUSE_READY_PATH",
                        fin_ready.to_str().unwrap(),
                    ),
                    (
                        "LIBRA_TEST_COMMIT_OUTER_FINALIZE_PAUSE_GO_PATH",
                        fin_go.to_str().unwrap(),
                    ),
                ],
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn outer combined"),
        );

        wait_for_marker_file(&sn_ready, "AC4 S_n ready").await;
        let nested_head = String::from_utf8_lossy(
            &run_nested_editor_cmd(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout,
        )
        .trim()
        .to_string();
        assert_ne!(
            nested_head, c0,
            "nested commit must advance HEAD before S_n"
        );

        #[cfg(feature = "storage-sqlite")]
        let snap_sn = if repo.join(".libra/libra.db").exists() {
            Some(
                super::snapshot::capture_snapshot(&repo)
                    .await
                    .expect("capture S_n"),
            )
        } else {
            None
        };

        // Allow editor to return so outer detects changes and enters finalization pause.
        fs::write(&sn_go, "go").unwrap();
        wait_for_marker_file(&fin_ready, "AC7 finalize pause ready").await;

        // AC7: during outer finalization pause, external concurrent `libra commit` must fail.
        let ext = run_nested_editor_cmd(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "--allow-empty",
                "-m",
                "ext-ac7",
            ],
            &repo,
            &env_root,
            &[],
        );
        assert!(
            !ext.status.success(),
            "AC7: external commit must fail during finalize"
        );
        assert!(
            String::from_utf8_lossy(&ext.stderr).contains("operation scope lease is already held"),
            "AC7 stderr: {}",
            String::from_utf8_lossy(&ext.stderr)
        );

        fs::write(&fin_go, "go").unwrap();
        let outer_out = outer
            .take()
            .unwrap()
            .wait_with_output()
            .expect("wait outer combined");
        assert_conflict_002(&outer_out, "AC4 combined outer");

        // Verify nested commit + worktree edit are preserved.
        assert_eq!(
            String::from_utf8_lossy(
                &run_nested_editor_cmd(&["rev-parse", "HEAD"], &repo, &env_root, &[]).stdout
            )
            .trim(),
            nested_head,
            "AC4: nested HEAD must be preserved"
        );
        assert_eq!(
            fs::read_to_string(repo.join("b.txt")).unwrap(),
            "comb-b-worktree\n",
            "AC4: nested worktree change must be preserved"
        );

        // AC5 (works on both SQLite & Redb via `op log --json`):
        let oplog_out = run_nested_editor_cmd(&["op", "log", "--json"], &repo, &env_root, &[]);
        assert!(oplog_out.status.success(), "AC5 op log");
        let oplog_json: serde_json::Value =
            serde_json::from_slice(&oplog_out.stdout).expect("parse op log json");
        let entries = oplog_json["data"]["entries"]
            .as_array()
            .or_else(|| oplog_json["data"]["operations"].as_array())
            .expect("op log entries array");
        assert!(
            entries.iter().any(|e| {
                let cmd = e["command_name"].as_str().or_else(|| e["command"].as_str());
                let st = e["status"].as_str();
                cmd == Some("commit")
                    && matches!(st, Some("succeeded" | "success" | "Success" | "completed"))
            }),
            "AC5: nested commit operation-log entry must still exist:\n{}",
            String::from_utf8_lossy(&oplog_out.stdout)
        );

        #[cfg(feature = "storage-sqlite")]
        if let Some(sn) = snap_sn {
            use std::str::FromStr;

            use libra::internal::operation::view::RepoViewV2;

            let s_after = super::snapshot::capture_snapshot(&repo)
                .await
                .expect("capture S_after");

            // AC4: SNAP-EQ against S_n (allowing only outer commit's running -> failed transition).
            super::snapshot::assert_snap_eq(
                &sn,
                &s_after,
                &super::snapshot::SnapCompareOptions::failed_command("commit"),
            );

            // AC5: nested commit operation row still exists in SQLite `operation` table.
            let nested_op = s_after
                .operation_log
                .operations
                .iter()
                .find(|op| {
                    op.command_name.as_deref() == Some("commit")
                        && matches!(op.status.as_str(), "succeeded" | "success")
                })
                .expect("AC5: nested commit succeeded op row must exist");
            assert!(matches!(nested_op.status.as_str(), "succeeded" | "success"));

            // AC6: outer operation-log entry's before/after must NOT absorb nested ref changes.
            let outer_op_id = sn
                .operation_log
                .operations
                .iter()
                .find(|op| op.command_name.as_deref() == Some("commit") && op.status == "running")
                .expect("outer running op row in S_n")
                .op_id
                .clone();
            let outer_op = s_after
                .operation_log
                .operations
                .iter()
                .find(|op| op.op_id == outer_op_id)
                .expect("outer op row in S_after");
            assert_eq!(
                outer_op.status, "failed",
                "AC6: outer op status must be failed"
            );
            assert_eq!(
                outer_op.pre_view_oid, outer_op.post_view_oid,
                "AC6: outer op pre_view_oid must equal post_view_oid (no absorbed nested diff)"
            );
            let storage =
                libra::utils::client_storage::ClientStorage::try_init(repo.join(".libra/objects"))
                    .expect("open objects");
            let view_oid = git_internal::hash::ObjectHash::from_str(&outer_op.post_view_oid)
                .expect("outer view oid");
            let view = RepoViewV2::from_canonical_bytes(&storage.get(&view_oid).expect("view"))
                .expect("decode outer view");
            let refs_bytes = storage.get(&view.refs_facet_oid).expect("refs facet");
            let refs_text = String::from_utf8_lossy(&refs_bytes);
            assert!(
                !refs_text.contains(&nested_head),
                "AC6: outer operation-log view must not contain nested commit OID {nested_head}:\n{refs_text}"
            );
        }
    }
}

/// CSN-05 (#765 / `TC-0993`, `t/t7500-commit-template-squash-signoff.sh#8`):
/// appending only blank lines and/or `Signed-off-by:` trailers to an untouched
/// template must still abort with `LBR-REPO-003` (creating no commit), while
/// replacing the template with only `Signed-off-by:` aborts as empty message
/// and adding real non-trailer text succeeds.
#[cfg(unix)]
#[test]
fn commit_template_with_signoff_only_aborts_tc0993() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    init_repo(&repo);

    let tpl = temp.path().join("template");
    fs::write(&tpl, "template line\n").unwrap();
    let tpl_str = tpl.to_str().unwrap();

    // Editor mimicking `t7500/add-signed-off`: appends `Signed-off-by:` to the template.
    let add_signoff_ed = temp.path().join("add-signed-off.sh");
    fs::write(
        &add_signoff_ed,
        "#!/bin/sh\nprintf '\\nSigned-off-by: Test User <test@example.com>\\n' >> \"$1\"\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&add_signoff_ed).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&add_signoff_ed, perms).unwrap();
    let add_signoff_str = add_signoff_ed.to_string_lossy().into_owned();

    // AC1: `--allow-empty --template <file>` with editor appending only `Signed-off-by:` aborts.
    let out = run_libra_env(
        &["commit", "--allow-empty", "--template", tpl_str],
        &repo,
        &[("GIT_EDITOR", &add_signoff_str)],
    );
    assert_ne!(
        out.status.code(),
        Some(0),
        "template + Signed-off-by only must abort: stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-REPO-003") && stderr.contains("did not edit the message"),
        "expected LBR-REPO-003 unedited template error, got:\n{stderr}"
    );
    // No commit should have been created (HEAD remains unborn).
    let head = run_libra(&["rev-parse", "HEAD"], &repo);
    assert!(!head.status.success(), "HEAD must remain unborn on abort");

    // AC2: replacing template with only whitespace + `Signed-off-by:` aborts as empty message.
    let only_signoff_ed = temp.path().join("only-signoff.sh");
    fs::write(
        &only_signoff_ed,
        "#!/bin/sh\nprintf '   \\nSigned-off-by: Test User <test@example.com>\\n' > \"$1\"\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&only_signoff_ed).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&only_signoff_ed, perms).unwrap();
    let only_signoff_str = only_signoff_ed.to_string_lossy().into_owned();

    let out_empty = run_libra_env(
        &["commit", "--allow-empty", "--template", tpl_str],
        &repo,
        &[("GIT_EDITOR", &only_signoff_str)],
    );
    assert_ne!(
        out_empty.status.code(),
        Some(0),
        "Signed-off-by-only replacement must abort"
    );
    let stderr_empty = String::from_utf8_lossy(&out_empty.stderr);
    assert!(
        stderr_empty.contains("LBR-REPO-003")
            && stderr_empty.contains("aborting commit due to empty commit message"),
        "expected empty message error with LBR-REPO-003, got:\n{stderr_empty}"
    );

    // AC4: adding real text plus `Signed-off-by:` succeeds.
    let real_edit_ed = temp.path().join("real-edit.sh");
    fs::write(
        &real_edit_ed,
        "#!/bin/sh\nprintf '\\nreal commit body\\n\\nSigned-off-by: Test User <test@example.com>\\n' >> \"$1\"\n",
    )
    .unwrap();
    let mut perms = fs::metadata(&real_edit_ed).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&real_edit_ed, perms).unwrap();
    let real_edit_str = real_edit_ed.to_string_lossy().into_owned();

    let out_ok = run_libra_env(
        &["commit", "--allow-empty", "--template", tpl_str],
        &repo,
        &[("GIT_EDITOR", &real_edit_str)],
    );
    assert_eq!(
        out_ok.status.code(),
        Some(0),
        "real edit + Signed-off-by must succeed: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let msg = last_commit_message(&repo);
    assert!(msg.contains("template line"), "{msg}");
    assert!(msg.contains("real commit body"), "{msg}");
    assert!(
        msg.contains("Signed-off-by: Test User <test@example.com>"),
        "{msg}"
    );

    // AC4: `--allow-empty-message` still allows template + `Signed-off-by:` only.
    let out_allow = run_libra_env(
        &[
            "commit",
            "--allow-empty",
            "--allow-empty-message",
            "--template",
            tpl_str,
        ],
        &repo,
        &[("GIT_EDITOR", &add_signoff_str)],
    );
    assert_eq!(
        out_allow.status.code(),
        Some(0),
        "--allow-empty-message must allow template + signoff: {}",
        String::from_utf8_lossy(&out_allow.stderr)
    );
}

/// CSN-12 (#793 / `TC-1000` & `TC-1001`, `t/t7505-prepare-commit-msg-hook.sh#7`):
/// `commit -t "$(libra rev-parse --git-dir)/template"` under default cleanup
/// with `prepare-commit-msg` in `.git/hooks`, `.libra/hooks`, or `core.hooksPath`
/// rewriting `$1` via atomic `mv "$1.tmp" "$1"` and checking `GIT_EDITOR` succeeds
/// with a no-op editor (`GIT_EDITOR=:`), while leaving the template unedited
/// without a rewriting hook still aborts (`LBR-REPO-003`).
#[cfg(unix)]
#[test]
fn commit_template_with_prepare_commit_msg_hook_tc1001_and_tc1000() {
    use std::os::unix::fs::PermissionsExt;

    fn write_exec(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    fn head_body(repo: &Path) -> String {
        let out = run_libra(&["cat-file", "commit", "HEAD"], repo);
        assert!(
            out.status.success(),
            "cat-file commit HEAD failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let raw = String::from_utf8_lossy(&out.stdout);
        raw.split_once("\n\n")
            .map(|(_, body)| body.to_string())
            .expect("commit message separator")
    }

    // Subcase 1 (TC-1001 via `.git/hooks/prepare-commit-msg` + `rev-parse --git-dir` + `mv "$1.tmp" "$1"`).
    let temp1 = tempdir().unwrap();
    let repo1 = temp1.path().join("repo1");
    init_repo(&repo1);
    stage_file(&repo1, "a.txt", "one\n");

    let git_dir_out = run_libra(&["rev-parse", "--git-dir"], &repo1);
    assert!(git_dir_out.status.success(), "rev-parse --git-dir failed");
    let git_dir = String::from_utf8_lossy(&git_dir_out.stdout)
        .trim()
        .to_string();
    let tpl_rel = format!("{git_dir}/template");
    fs::write(repo1.join(&tpl_rel), "template line\n").unwrap();

    // Negative control without hook: `GIT_EDITOR=:` leaves template untouched -> LBR-REPO-003.
    let neg = run_libra_env(&["commit", "-t", &tpl_rel], &repo1, &[("GIT_EDITOR", ":")]);
    assert_ne!(
        neg.status.code(),
        Some(0),
        "negative control without rewriting hook must abort"
    );
    let neg_err = String::from_utf8_lossy(&neg.stderr);
    assert!(
        neg_err.contains("LBR-REPO-003") && neg_err.contains("did not edit the message"),
        "expected TemplateUnedited LBR-REPO-003, got:\n{neg_err}"
    );

    // Install `.git/hooks/prepare-commit-msg` rewriting template subject to `template` via atomic rename.
    let hook_body = "\
#!/bin/sh
if test \"$2\" = \"template\" && test \"$GIT_EDITOR\" = \":\"; then
    printf 'template\\n' > \"$1.tmp\"
    mv \"$1.tmp\" \"$1\"
fi
";
    write_exec(&repo1.join(".git/hooks/prepare-commit-msg"), hook_body);

    let ok_git_hook = run_libra_env(&["commit", "-t", &tpl_rel], &repo1, &[("GIT_EDITOR", ":")]);
    assert_eq!(
        ok_git_hook.status.code(),
        Some(0),
        "TC-1001 (.git/hooks/prepare-commit-msg) must succeed: {}",
        String::from_utf8_lossy(&ok_git_hook.stderr)
    );
    assert_eq!(head_body(&repo1).trim_end_matches('\n'), "template");

    // Subcase 2 (TC-1001 via `.libra/hooks/prepare-commit-msg`).
    let temp2 = tempdir().unwrap();
    let repo2 = temp2.path().join("repo2");
    init_repo(&repo2);
    stage_file(&repo2, "b.txt", "two\n");
    let tpl2 = temp2.path().join("template2");
    fs::write(&tpl2, "template line\n").unwrap();
    write_exec(&repo2.join(".libra/hooks/prepare-commit-msg"), hook_body);

    let ok_libra_hook = run_libra_env(
        &["commit", "-t", tpl2.to_str().unwrap()],
        &repo2,
        &[("GIT_EDITOR", ":")],
    );
    assert_eq!(
        ok_libra_hook.status.code(),
        Some(0),
        "TC-1001 (.libra/hooks/prepare-commit-msg) must succeed: {}",
        String::from_utf8_lossy(&ok_libra_hook.stderr)
    );
    assert_eq!(head_body(&repo2).trim_end_matches('\n'), "template");

    // Subcase 3 (TC-1001 via `core.hooksPath`).
    let temp3 = tempdir().unwrap();
    let repo3 = temp3.path().join("repo3");
    init_repo(&repo3);
    stage_file(&repo3, "c.txt", "three\n");
    let custom_hooks = repo3.join("my-hooks");
    write_exec(&custom_hooks.join("prepare-commit-msg"), hook_body);
    assert!(
        run_libra(&["config", "core.hooksPath", "my-hooks"], &repo3)
            .status
            .success()
    );
    let tpl3 = temp3.path().join("template3");
    fs::write(&tpl3, "template line\n").unwrap();

    let ok_hooks_path = run_libra_env(
        &["commit", "-t", tpl3.to_str().unwrap()],
        &repo3,
        &[("GIT_EDITOR", ":")],
    );
    assert_eq!(
        ok_hooks_path.status.code(),
        Some(0),
        "TC-1001 (core.hooksPath) must succeed: {}",
        String::from_utf8_lossy(&ok_hooks_path.stderr)
    );
    assert_eq!(head_body(&repo3).trim_end_matches('\n'), "template");

    // Subcase 4 (TC-1000): `--cleanup=verbatim --no-status -t expect -a` commits verbatim byte-for-byte.
    stage_file(&repo3, "d.txt", "initial\n");
    assert!(
        run_libra(&["commit", "--no-verify", "-m", "seed"], &repo3)
            .status
            .success()
    );
    fs::write(repo3.join("d.txt"), "modified\n").unwrap();
    let expect_bytes = "  leading space\n# comment line\n\n\ntrailing blank\n\n";
    let expect_file = repo3.join("expect");
    fs::write(&expect_file, expect_bytes).unwrap();
    // Remove hook so verbatim template is untouched.
    fs::remove_file(custom_hooks.join("prepare-commit-msg")).unwrap();

    let tc1000 = run_libra_env(
        &[
            "commit",
            "--cleanup=verbatim",
            "--no-status",
            "-t",
            "expect",
            "-a",
        ],
        &repo3,
        &[("GIT_EDITOR", ":")],
    );
    assert_eq!(
        tc1000.status.code(),
        Some(0),
        "TC-1000 verbatim -t expect -a must succeed: {}",
        String::from_utf8_lossy(&tc1000.stderr)
    );
    assert_eq!(head_body(&repo3), expect_bytes);
}
