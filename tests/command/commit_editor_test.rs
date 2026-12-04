//! Editor, cleanup-mode, and template behavior for `libra commit` (Batch 0).
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Editor launch is exercised with a tiny script editor (no TTY needed for an
//! *explicitly configured* editor); the `vi` fallback path is exercised by
//! clearing all editor env vars in a non-TTY subprocess.

use std::{fs, path::Path, process::Command};

use tempfile::tempdir;

fn run_libra_env(args: &[&str], cwd: &Path, env: &[(&str, &str)]) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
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
    command.output().unwrap()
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

fn head_commit_msg_normalized(repo: &Path, extra_env: &[(&str, &str)]) -> String {
    let raw = run_libra_env(&["cat-file", "commit", "HEAD"], repo, extra_env);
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
/// - AC4: `git -c core.commentChar=';' commit -F <msg> --cleanup=scissors` ->
///   `"body\n; ------------------------ >8 ------------------------\ntail"`
/// - AC5: `git -c core.commentChar=';' -c commit.cleanup=scissors commit --no-edit`
///   with `MERGE_MSG` containing `Merge branch 'x'`, blank line, cut-line, and
///   `; Conflicts:\n;\ta` ->
///   `"Merge branch 'x'\n\n; ------------------------ >8 ------------------------\n; Conflicts:\n;\ta"`
#[cfg(unix)]
#[test]
fn commit_cleanup_scissors_editor_and_no_edit() {
    use std::os::unix::fs::PermissionsExt;

    const CUT_LINE: &str = "; ------------------------ >8 ------------------------";
    const EXPECTED_AC2_AC3: &str = "headline\n\n; keep";
    const EXPECTED_AC4: &str = "body\n; ------------------------ >8 ------------------------\ntail";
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
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &home_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
        ("LIBRA_COMMITTER_NAME", "Tester"),
        ("LIBRA_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];

    assert!(
        run_libra_env(&["config", "core.commentChar", ";"], &repo, &base_env)
            .status
            .success()
    );

    // Seed initial commit so branches can diverge for AC5 later.
    stage_file(&repo, "a", "base\n");
    assert!(
        run_libra_env(&["commit", "--no-gpg-sign", "-m", "init"], &repo, &base_env)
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
    let out = run_libra_env(
        &["commit", "--no-gpg-sign", "--cleanup=scissors"],
        &repo,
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
    let msg_ac2 = head_commit_msg_normalized(&repo, &base_env);
    assert_eq!(msg_ac2, EXPECTED_AC2_AC3, "AC2 MSG mismatch");

    // AC3: `commit.cleanup=scissors` via editor produces identical MSG byte-for-byte.
    assert!(
        run_libra_env(&["config", "commit.cleanup", "scissors"], &repo, &base_env)
            .status
            .success()
    );
    let tpl3 = temp.path().join("tpl-ac3.txt");
    let ed3 = make_editor("ed-ac3.sh", &tpl3);
    stage_file(&repo, "a", "ac3\n");
    let mut env_ed3 = base_env.clone();
    env_ed3.push(("GIT_EDITOR", &ed3));
    let out = run_libra_env(&["commit", "--no-gpg-sign"], &repo, &env_ed3);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC3 commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let msg_ac3 = head_commit_msg_normalized(&repo, &base_env);
    assert_eq!(msg_ac3, msg_ac2, "AC3 MSG must match AC2 byte-for-byte");

    // AC4: `-F <msg> --cleanup=scissors` (no editor) retains cut-line and `tail`.
    let msg_file = temp.path().join("ac4-msg.txt");
    fs::write(&msg_file, format!("body\n{CUT_LINE}\ntail\n")).unwrap();
    let msg_file_s = msg_file.to_string_lossy().into_owned();
    stage_file(&repo, "a", "ac4\n");
    let out = run_libra_env(
        &[
            "commit",
            "--no-gpg-sign",
            "-F",
            &msg_file_s,
            "--cleanup=scissors",
        ],
        &repo,
        &base_env,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC4 commit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
        EXPECTED_AC4,
        "AC4 MSG mismatch"
    );

    // AC5: conflicted merge state with `commit.cleanup=scissors` and self-written
    // `MERGE_MSG` containing `Merge branch 'x'`, blank line, cut-line, and `; Conflicts:`.
    assert!(
        run_libra_env(&["switch", "-c", "x"], &repo, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "branch x\n");
    assert!(
        run_libra_env(
            &["commit", "--no-gpg-sign", "-m", "x commit"],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    assert!(
        run_libra_env(&["switch", "main"], &repo, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "branch main\n");
    assert!(
        run_libra_env(
            &["commit", "--no-gpg-sign", "-m", "main commit"],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    let merge_out = run_libra_env(&["merge", "x"], &repo, &base_env);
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
    let out = run_libra_env(&["commit", "--no-gpg-sign", "--no-edit"], &repo, &base_env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC5 commit --no-edit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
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
        ("HOME", &home_s),
        ("XDG_CONFIG_HOME", &home_s),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
        ("LIBRA_COMMITTER_NAME", "Tester"),
        ("LIBRA_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ];

    assert!(
        run_libra_env(&["config", "core.commentChar", ";"], &repo, &base_env)
            .status
            .success()
    );
    assert!(
        run_libra_env(&["config", "commit.cleanup", "scissors"], &repo, &base_env)
            .status
            .success()
    );

    stage_file(&repo, "a", "base\n");
    assert!(
        run_libra_env(&["commit", "--no-gpg-sign", "-m", "base"], &repo, &base_env)
            .status
            .success()
    );
    assert!(
        run_libra_env(&["switch", "-c", "feat"], &repo, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "feat\n");
    assert!(
        run_libra_env(
            &["commit", "--no-gpg-sign", "-m", "feat change"],
            &repo,
            &base_env
        )
        .status
        .success()
    );
    assert!(
        run_libra_env(&["switch", "main"], &repo, &base_env)
            .status
            .success()
    );
    stage_file(&repo, "a", "main\n");
    assert!(
        run_libra_env(
            &["commit", "--no-gpg-sign", "-m", "main change"],
            &repo,
            &base_env
        )
        .status
        .success()
    );

    let sq_out = run_libra_env(&["merge", "--squash", "feat"], &repo, &base_env);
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
        raw_squash_msg.contains("; Conflicts:\n;\ta"),
        "SQUASH_MSG must contain semicolon-prefixed Conflicts section:\n{raw_squash_msg}"
    );
    let feat_oid_out = run_libra_env(&["rev-parse", "feat"], &repo, &base_env);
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
    let out = run_libra_env(&["commit", "--no-gpg-sign", "--no-edit"], &repo, &base_env);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC6 commit --no-edit failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        head_commit_msg_normalized(&repo, &base_env),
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
            .env_remove("GIT_EDITOR")
            .env_remove("VISUAL")
            .env_remove("EDITOR");
        for (k, v) in extra_env {
            command.env(k, v);
        }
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
