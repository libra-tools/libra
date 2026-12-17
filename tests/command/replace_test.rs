//! Integration tests for `libra replace`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network). These run
//! the CLI as subprocesses, so each `libra` invocation rebuilds the
//! `refs/replace` peel cache from scratch.

use std::fs;

use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, create_committed_repo_via_cli, run_libra_command,
    run_libra_command_with_env,
};

/// A repo with a root commit "base" (HEAD~1) and a child commit "second" (HEAD).
fn two_commit_repo() -> TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    repo
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

/// The core peel: replacing HEAD (the "second" commit) with HEAD~1 ("base")
/// makes `log` read the replacement through `load_object`.
#[test]
fn replace_makes_log_read_the_replacement() {
    let repo = two_commit_repo();

    // Sanity: before replacing, log shows "second".
    let before = run_libra_command(&["log", "-1"], repo.path());
    assert!(
        stdout(&before).contains("second"),
        "pre-state: {}",
        stdout(&before)
    );

    let created = run_libra_command(&["replace", "HEAD", "HEAD~1"], repo.path());
    assert_eq!(
        created.status.code(),
        Some(0),
        "replace failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );

    // HEAD's commit now reads back as "base" (its replacement, HEAD~1).
    let after = run_libra_command(&["log", "-1"], repo.path());
    let text = stdout(&after);
    assert!(text.contains("base"), "peel did not apply: {text}");
    assert!(!text.contains("second"), "replacement was not used: {text}");
}

#[test]
fn replace_list_shows_the_replaced_object() {
    let repo = two_commit_repo();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    let head_oid = stdout(&head).trim().to_string();

    assert_eq!(
        run_libra_command(&["replace", "HEAD", "HEAD~1"], repo.path())
            .status
            .code(),
        Some(0)
    );
    let listed = run_libra_command(&["replace", "-l"], repo.path());
    assert_eq!(listed.status.code(), Some(0));
    assert!(
        stdout(&listed).contains(&head_oid),
        "list should contain {head_oid}: {}",
        stdout(&listed)
    );
}

#[test]
fn replace_delete_restores_the_original() {
    let repo = two_commit_repo();
    assert_eq!(
        run_libra_command(&["replace", "HEAD", "HEAD~1"], repo.path())
            .status
            .code(),
        Some(0)
    );
    let deleted = run_libra_command(&["replace", "-d", "HEAD"], repo.path());
    assert_eq!(deleted.status.code(), Some(0));

    // With the replacement gone, log reads "second" again.
    let after = run_libra_command(&["log", "-1"], repo.path());
    assert!(
        stdout(&after).contains("second"),
        "delete did not restore: {}",
        stdout(&after)
    );
}

#[test]
fn replace_existing_without_force_is_rejected() {
    let repo = two_commit_repo();
    assert_eq!(
        run_libra_command(&["replace", "HEAD", "HEAD~1"], repo.path())
            .status
            .code(),
        Some(0)
    );
    let again = run_libra_command(&["replace", "HEAD", "HEAD~1"], repo.path());
    assert_eq!(again.status.code(), Some(128), "overwrite should need -f");
    let forced = run_libra_command(&["replace", "-f", "HEAD", "HEAD~1"], repo.path());
    assert_eq!(forced.status.code(), Some(0), "-f should overwrite");
}

#[test]
fn replace_delete_missing_is_an_error() {
    let repo = two_commit_repo();
    let result = run_libra_command(&["replace", "-d", "HEAD"], repo.path());
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn replace_bad_object_is_an_error() {
    let repo = two_commit_repo();
    let result = run_libra_command(&["replace", "no-such-rev", "HEAD"], repo.path());
    assert_eq!(result.status.code(), Some(128));
}

#[test]
fn replace_outside_repository_is_an_error() {
    let dir = tempdir().unwrap();
    let result = run_libra_command(&["replace", "-l"], dir.path());
    assert_eq!(result.status.code(), Some(128));
}

/// MX-14/MX-15 (issues/481): `-l --format=short|medium|long`, `--graft`,
/// `--convert-graft-file`, and the `-d` "Deleted replace ref" line.
#[test]
fn replace_formats_graft_and_convert_graft_file() {
    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("second.txt"), "second\n").expect("write second file");
    super::assert_cli_success(&run_libra_command(&["add", "second.txt"], root), "stage");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], root),
        "commit",
    );
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    let parent = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], root).stdout)
        .trim()
        .to_string();

    super::assert_cli_success(
        &run_libra_command(&["replace", &parent, &head], root),
        "create replacement",
    );
    let short = String::from_utf8_lossy(&run_libra_command(&["replace", "-l"], root).stdout)
        .trim()
        .to_string();
    assert_eq!(short, parent, "default -l prints the replaced oid");
    let medium = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=medium"], root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(medium, format!("{parent} -> {head}"), "--format=medium");
    let long = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=long"], root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        long,
        format!("{parent} (commit) -> {head} (commit)"),
        "--format=long"
    );

    // `-d` prints Git's "Deleted replace ref" line.
    let deleted = run_libra_command(&["replace", "-d", &parent], root);
    assert!(deleted.status.success(), "replace -d failed");
    assert_eq!(
        String::from_utf8_lossy(&deleted.stdout).trim(),
        format!("Deleted replace ref '{parent}'"),
        "-d output line"
    );

    // `--convert-graft-file` turns `.libra/info/grafts` into replace refs.
    fs::create_dir_all(root.join(".libra").join("info")).expect("mkdir info");
    fs::write(
        root.join(".libra").join("info").join("grafts"),
        format!("{head}\n"),
    )
    .expect("write grafts");
    let converted = run_libra_command(&["replace", "--convert-graft-file"], root);
    assert!(
        converted.status.success(),
        "--convert-graft-file failed: {}",
        String::from_utf8_lossy(&converted.stderr)
    );
    assert!(
        !root.join(".libra").join("info").join("grafts").exists(),
        "the graft file is removed after conversion"
    );
    let listed = String::from_utf8_lossy(&run_libra_command(&["replace", "-l"], root).stdout)
        .trim()
        .to_string();
    assert_eq!(listed, head, "the graft became a replace ref");

    // `--graft <commit>` (no parents) makes the commit parentless.
    let grafted = run_libra_command(&["replace", "--graft", &head, "-f"], root);
    assert!(
        grafted.status.success(),
        "--graft failed: {}",
        String::from_utf8_lossy(&grafted.stderr)
    );
    let medium = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=medium"], root).stdout,
    )
    .trim()
    .to_string();
    assert!(
        medium.starts_with(&head) && medium.contains(" -> "),
        "--graft registered a replacement: {medium}"
    );

    // P3: an annotated tag is peeled both as a parent and as the replaced
    // object, and the grafted commit carries the peeled parent.
    super::assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "graft-parent-tag", "-m", "tag", &parent],
            root,
        ),
        "annotated parent tag",
    );
    super::assert_cli_success(
        &run_libra_command(&["tag", "-a", "graft-head-tag", "-m", "tag", &head], root),
        "annotated head tag",
    );
    let grafted = run_libra_command(
        &["replace", "--graft", &head, "graft-parent-tag", "-f"],
        root,
    );
    assert!(
        grafted.status.success(),
        "--graft with annotated parent failed: {}",
        String::from_utf8_lossy(&grafted.stderr)
    );
    let replacement = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=medium"], root).stdout,
    )
    .trim()
    .to_string();
    let replacement = replacement
        .split(" -> ")
        .nth(1)
        .expect("medium line contains replacement")
        .to_string();
    let commit_output = run_libra_command(&["cat-file", "-p", &replacement], root);
    let commit = String::from_utf8_lossy(&commit_output.stdout);
    assert!(
        commit.contains(&format!("parent {parent}")),
        "grafted parent is the peeled commit: {commit}"
    );
    let by_tag = run_libra_command(&["replace", "--graft", "graft-head-tag", "-f"], root);
    assert!(
        by_tag.status.success(),
        "--graft by annotated tag failed: {}",
        String::from_utf8_lossy(&by_tag.stderr)
    );
    let listed_output = run_libra_command(&["replace", "-l"], root);
    let listed = String::from_utf8_lossy(&listed_output.stdout);
    assert!(
        listed.lines().any(|line| line == head),
        "annotated-tag object peeled to the commit ref: {listed}"
    );
}

#[test]
fn replace_list_uses_wildmatch() {
    let repo = two_commit_repo();
    let head = stdout(&run_libra_command(&["rev-parse", "HEAD"], repo.path()))
        .trim()
        .to_string();
    let base = stdout(&run_libra_command(&["rev-parse", "HEAD~1"], repo.path()))
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &head, &base], repo.path()),
        "create replacement",
    );

    // AC1: `?` matches one character; the trailing `*` covers the rest — the
    // wildmatch is applied to the whole object name.
    let pattern = format!("{}?*", &head[..4]);
    let listed = run_libra_command(&["replace", "-l", &pattern], repo.path());
    assert_cli_success(&listed, "AC1");
    assert_eq!(stdout(&listed), format!("{head}\n"), "AC1");

    // AC2: a pattern that only matches a substring of the name lists nothing.
    let listed = run_libra_command(&["replace", "-l", "zzzz"], repo.path());
    assert_cli_success(&listed, "AC2");
    assert!(stdout(&listed).is_empty(), "AC2");
}

#[test]
fn replace_rejects_invalid_mode_combinations() {
    let repo = two_commit_repo();
    let head = stdout(&run_libra_command(&["rev-parse", "HEAD"], repo.path()))
        .trim()
        .to_string();
    let base = stdout(&run_libra_command(&["rev-parse", "HEAD~1"], repo.path()))
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &head, &base], repo.path()),
        "create replacement",
    );
    let snapshot = stdout(&run_libra_command(&["replace", "-l"], repo.path()));
    assert!(snapshot.contains(&head), "pre-state lists the replacement");

    let cases: Vec<Vec<&str>> = vec![
        // AC3: at most one `-l` pattern.
        vec!["replace", "-l", "a", "b"],
        // AC4: a create needs exactly two positional arguments.
        vec!["replace", &head],
        // AC5: `-d` and `-l` are incompatible.
        vec!["replace", "-l", "-d", &base],
        // AC6: `--format` is a list-only option.
        vec!["replace", "--format=medium", "-d", &head],
        // AC7: `-f` only makes sense when writing.
        vec!["replace", "-f"],
        // AC8: `-f` is invalid for delete too.
        vec!["replace", "-f", "-d", &head],
    ];
    for args in cases {
        let out = run_libra_command(&args, repo.path());
        assert!(!out.status.success(), "{args:?} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
            "{args:?} code: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    // Failure-path invariant: the replace namespace is untouched.
    let after = stdout(&run_libra_command(&["replace", "-l"], repo.path()));
    assert_eq!(after, snapshot, "replace refs unchanged");
}

/// Three commits plus a blob replacement: `replace -d` must accept a short oid
/// of ANY object type and a full-length id whose object is absent.
#[test]
fn replace_delete_resolves_any_object_short_oid() {
    let repo = create_committed_repo_via_cli();
    for (name, body, message) in [("f1.txt", "one\n", "c2"), ("f2.txt", "two\n", "c3")] {
        fs::write(repo.path().join(name), body).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", name], repo.path()),
            "stage file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", message, "--no-verify"], repo.path()),
            "commit",
        );
    }
    let c1 = stdout(&run_libra_command(&["rev-parse", "HEAD~2"], repo.path()))
        .trim()
        .to_string();
    let c2 = stdout(&run_libra_command(&["rev-parse", "HEAD~1"], repo.path()))
        .trim()
        .to_string();
    let c3 = stdout(&run_libra_command(&["rev-parse", "HEAD"], repo.path()))
        .trim()
        .to_string();

    // AC2: both deletes are reported, in argument order.
    for (object, replacement) in [(&c1, &c3), (&c2, &c3)] {
        assert_cli_success(
            &run_libra_command(&["replace", object, replacement], repo.path()),
            "create replacement",
        );
    }
    let deleted = run_libra_command(&["replace", "-d", &c1, &c2], repo.path());
    assert_cli_success(&deleted, "AC2");
    assert_eq!(
        stdout(&deleted),
        format!("Deleted replace ref '{c1}'\nDeleted replace ref '{c2}'\n"),
        "AC2"
    );

    // AC1: a SHORT oid of a blob (not a commit) resolves without peeling.
    let blob = stdout(&run_libra_command(
        &["rev-parse", "HEAD:f1.txt"],
        repo.path(),
    ))
    .trim()
    .to_string();
    let other_blob = stdout(&run_libra_command(
        &["rev-parse", "HEAD:f2.txt"],
        repo.path(),
    ))
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &blob, &other_blob], repo.path()),
        "create blob replacement",
    );
    let short = &blob[..8];
    let deleted = run_libra_command(&["replace", "-d", short], repo.path());
    assert_cli_success(&deleted, "AC1");
    assert!(
        !repo.path().join(".libra/refs/replace").join(&blob).exists(),
        "AC1 ref removed"
    );

    // AC6: a full-length id whose object does not exist is still accepted when a
    // replacement ref exists for it.
    let absent = "1111111111111111111111111111111111111111";
    let dir = repo.path().join(".libra/refs/replace");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(absent), format!("{c3}\n")).unwrap();
    let deleted = run_libra_command(&["replace", "-d", absent], repo.path());
    assert_cli_success(&deleted, "AC6");
    assert!(!dir.join(absent).exists(), "AC6 ref removed");
}

/// Failures are collected per item, later items still run, and the command ends
/// with `LBR-CLI-003`/128.
#[test]
fn replace_delete_continues_and_reports_errors() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("f1.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f1.txt"], repo.path()), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], repo.path()),
        "commit",
    );
    let c1 = stdout(&run_libra_command(&["rev-parse", "HEAD~1"], repo.path()))
        .trim()
        .to_string();
    let c3 = stdout(&run_libra_command(&["rev-parse", "HEAD"], repo.path()))
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["replace", &c1, &c3], repo.path()),
        "create replacement",
    );

    // AC3/AC4: the failing item does not stop the batch.
    let out = run_libra_command(&["replace", "-d", &c3, &c1], repo.path());
    assert!(!out.status.success(), "AC3 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC3 code"
    );
    assert_eq!(out.status.code(), Some(128), "Libra's documented exit code");
    assert!(
        !repo.path().join(".libra/refs/replace").join(&c1).exists(),
        "AC4 later item still deleted"
    );

    // AC5: an unresolvable name is a stable target error.
    let out = run_libra_command(&["replace", "-d", "nosuchref"], repo.path());
    assert!(!out.status.success(), "AC5 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
        "AC5 code"
    );

    // AC7: no operands is a usage error.
    let out = run_libra_command(&["replace", "-d"], repo.path());
    assert!(!out.status.success(), "AC7 must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC7 code"
    );
}

#[cfg(unix)]
#[test]
fn replace_edit_and_convert_graft_file_matrix() {
    use std::os::unix::fs::PermissionsExt;

    let repo = super::create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("second.txt"), "second\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "second.txt"], root), "add");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], root),
        "commit",
    );

    let editor = root.join("edit.sh");
    fs::write(&editor, "#!/bin/sh\nsed -i 's/^second$/edited/' \"$1\"\n").unwrap();
    let mut perms = fs::metadata(&editor).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&editor, perms).unwrap();
    let editor = editor.to_str().unwrap().to_string();

    let edited = run_libra_command_with_env(
        &["replace", "--edit", "HEAD"],
        root,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        edited.status.success(),
        "replace --edit failed: {}",
        String::from_utf8_lossy(&edited.stderr)
    );
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    let medium = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=medium"], root).stdout,
    )
    .trim()
    .to_string();
    let replacement = medium
        .strip_prefix(&format!("{head} -> "))
        .expect("edited replacement listed")
        .to_string();
    let commit = run_libra_command(&["cat-file", "-p", &replacement], root);
    assert!(
        String::from_utf8_lossy(&commit.stdout).contains("edited"),
        "edited commit message is stored"
    );

    let same = run_libra_command_with_env(
        &["replace", "--edit", "HEAD", "-f"],
        root,
        &[("GIT_EDITOR", "true")],
    );
    assert!(!same.status.success(), "E2: unchanged edit must fail");
    let failed = run_libra_command_with_env(
        &["replace", "--edit", "HEAD", "-f"],
        root,
        &[("GIT_EDITOR", "false")],
    );
    assert!(!failed.status.success(), "E2: editor failure must fail");
    let unchanged = String::from_utf8_lossy(
        &run_libra_command(&["replace", "-l", "--format=medium"], root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(unchanged, medium, "failed edits do not change the ref");

    // E3: dual layouts fail closed and preserve both files.
    let libra_grafts = root.join(".libra").join("info").join("grafts");
    let git_grafts = root.join(".git").join("info").join("grafts");
    fs::create_dir_all(libra_grafts.parent().unwrap()).unwrap();
    fs::create_dir_all(git_grafts.parent().unwrap()).unwrap();
    fs::write(&libra_grafts, format!("{head}\n")).unwrap();
    fs::write(&git_grafts, format!("{head}\n")).unwrap();
    let both = run_libra_command(&["replace", "--convert-graft-file"], root);
    assert!(!both.status.success(), "E3: dual graft files must fail");
    assert!(libra_grafts.exists() && git_grafts.exists());

    fs::remove_file(&libra_grafts).unwrap();
    let converted = run_libra_command(&["replace", "--convert-graft-file"], root);
    assert!(
        converted.status.success(),
        ".git grafts conversion failed: {}",
        String::from_utf8_lossy(&converted.stderr)
    );
    assert!(!git_grafts.exists(), ".git grafts removed after conversion");

    // A malformed line fails without deleting the source file.
    fs::write(&git_grafts, "not-an-object\n").unwrap();
    let malformed = run_libra_command(&["replace", "--convert-graft-file"], root);
    assert!(!malformed.status.success(), "malformed graft must fail");
    assert!(
        git_grafts.exists(),
        "malformed conversion keeps the grafts file"
    );
}

#[test]
fn csn03_git_no_replace_objects_and_replace_ref_base_and_blob_replace() {
    let repo = two_commit_repo();
    let root = repo.path();
    let head = stdout(&run_libra_command(&["rev-parse", "HEAD"], root))
        .trim()
        .to_string();
    let base = stdout(&run_libra_command(&["rev-parse", "HEAD~1"], root))
        .trim()
        .to_string();

    // Default `libra replace` with no args lists (initially empty).
    let bare_list = run_libra_command(&["replace"], root);
    assert_cli_success(&bare_list, "bare libra replace");
    assert!(stdout(&bare_list).trim().is_empty());

    // Create replacement in default `refs/replace/`.
    assert_cli_success(
        &run_libra_command(&["replace", &head, &base], root),
        "create default replace",
    );

    // Bare `libra replace` lists the created replacement.
    let listed = run_libra_command(&["replace"], root);
    assert_cli_success(&listed, "bare libra replace after create");
    assert_eq!(stdout(&listed).trim(), head);

    // `show` and `log` and `cat-file -p` see replacement by default.
    let log_replaced = stdout(&run_libra_command(&["log", "-n", "1"], root));
    assert!(
        log_replaced.contains("base"),
        "log saw base: {log_replaced}"
    );
    assert!(
        !log_replaced.contains("second"),
        "log hid replaced second: {log_replaced}"
    );
    let show_replaced = stdout(&run_libra_command(&["show", "-s", &head], root));
    assert!(
        show_replaced.contains("base"),
        "show saw base: {show_replaced}"
    );

    // `GIT_NO_REPLACE_OBJECTS` (any value, including "1", "0", "") suppresses peeling.
    for val in ["1", "0", ""] {
        let log_raw = run_libra_command_with_env(
            &["log", "-n", "1"],
            root,
            &[("GIT_NO_REPLACE_OBJECTS", val)],
        );
        assert_cli_success(&log_raw, "log with GIT_NO_REPLACE_OBJECTS");
        let text = stdout(&log_raw);
        assert!(
            text.contains("second"),
            "GIT_NO_REPLACE_OBJECTS={val:?} must restore original commit: {text}"
        );

        let cat_raw = run_libra_command_with_env(
            &["cat-file", "-p", &head],
            root,
            &[("GIT_NO_REPLACE_OBJECTS", val)],
        );
        assert_cli_success(&cat_raw, "cat-file -p with GIT_NO_REPLACE_OBJECTS");
        assert!(stdout(&cat_raw).contains("second"));
    }

    // `GIT_NO_REPLACE_OBJECTS=1` does NOT prevent `replace -l` from listing refs.
    let list_under_no_replace =
        run_libra_command_with_env(&["replace", "-l"], root, &[("GIT_NO_REPLACE_OBJECTS", "1")]);
    assert_cli_success(
        &list_under_no_replace,
        "replace -l under GIT_NO_REPLACE_OBJECTS",
    );
    assert_eq!(stdout(&list_under_no_replace).trim(), head);

    // `GIT_REPLACE_REF_BASE` redirects to an isolated namespace.
    let custom_env = &[("GIT_REPLACE_REF_BASE", "refs/custom/alt/")];
    let empty_custom = run_libra_command_with_env(&["replace", "-l"], root, custom_env);
    assert_cli_success(&empty_custom, "empty custom replace base");
    assert!(stdout(&empty_custom).trim().is_empty());

    // Under custom base, `head` is NOT replaced yet.
    let cat_custom_before =
        run_libra_command_with_env(&["cat-file", "-p", &head], root, custom_env);
    assert_cli_success(&cat_custom_before, "cat-file under empty custom base");
    assert!(stdout(&cat_custom_before).contains("second"));

    // Create a replacement under custom base; verify loose file + `cat-file` + `replace -l`.
    assert_cli_success(
        &run_libra_command_with_env(&["replace", &base, &head], root, custom_env),
        "create under custom replace base",
    );
    assert!(
        root.join(".libra/refs/custom/alt").join(&base).is_file(),
        "custom base replace file must exist"
    );
    let cat_custom_after = run_libra_command_with_env(&["cat-file", "-p", &base], root, custom_env);
    assert_cli_success(&cat_custom_after, "cat-file under populated custom base");
    assert!(stdout(&cat_custom_after).contains("second"));

    // Invalid `GIT_REPLACE_REF_BASE` fails closed (traversal rejected).
    let bad_base = run_libra_command_with_env(
        &["replace", &head, &base],
        root,
        &[("GIT_REPLACE_REF_BASE", "../escape/")],
    );
    assert!(
        !bad_base.status.success(),
        "traversal GIT_REPLACE_REF_BASE must fail"
    );

    // Blob replacement via `<rev>:<path>` (t6050 blob replace).
    fs::write(root.join("extra.txt"), "blob-b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], root), "add extra");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "third"], root),
        "commit third",
    );
    assert_cli_success(
        &run_libra_command(&["replace", "HEAD:tracked.txt", "HEAD:extra.txt"], root),
        "replace blob via rev:path",
    );
    let blob_cat = run_libra_command(&["cat-file", "-p", "HEAD:tracked.txt"], root);
    assert_cli_success(&blob_cat, "cat-file replaced blob");
    assert_eq!(stdout(&blob_cat), "blob-b\n");
}

#[test]
#[cfg(unix)]
fn csn03_signed_commit_replace_and_verify_commit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = two_commit_repo();
    let root = repo.path();

    // Fake GPG script that signs via deterministic marker and verifies cleanly
    // (`--status-fd=1` expects `[GNUPG:]` machine status lines on stdout).
    let fake_gpg = root.join("fake-gpg.sh");
    fs::write(
        &fake_gpg,
        "#!/bin/sh\n\
         case \"$*\" in\n\
           *--verify*)\n\
             echo '[GNUPG:] GOODSIG 1122334455667788 Test Signer <test@example.com>'\n\
             echo '[GNUPG:] VALIDSIG 1122334455667788112233445566778811223344 2026-01-01 1700000000 0 4 0 1 8 00 1122334455667788112233445566778811223344'\n\
             echo '[GNUPG:] TRUST_ULTIMATE 0 pgp'\n\
             echo 'gpg: Good signature from \"Test Signer <test@example.com>\" [ultimate]' >&2\n\
             exit 0\n\
             ;;\n\
           *)\n\
             echo '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 1122334455667788' >&2\n\
             printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake-sig-body\\n-----END PGP SIGNATURE-----\\n'\n\
             exit 0\n\
             ;;\n\
         esac\n",
    )
    .unwrap();
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).unwrap();

    let gpg_path = fake_gpg.to_string_lossy().to_string();
    assert_cli_success(
        &run_libra_command(&["config", "gpg.program", &gpg_path], root),
        "set gpg.program",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.signingkey", "1122334455667788"], root),
        "set user.signingkey",
    );

    fs::write(root.join("signed.txt"), "signed\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "signed.txt"], root),
        "add signed",
    );
    let commit_out = run_libra_command(&["commit", "-S", "-m", "signed commit"], root);
    assert_cli_success(&commit_out, "commit -S");
    let signed_oid = stdout(&run_libra_command(&["rev-parse", "HEAD"], root))
        .trim()
        .to_string();

    // `verify-commit HEAD` passes on the signed commit.
    let verify_ok = run_libra_command(&["verify-commit", "HEAD"], root);
    assert_cli_success(&verify_ok, "verify-commit signed HEAD");

    // Create an unsigned commit and replace it with the signed commit (t6050#33 pattern).
    fs::write(root.join("unsigned.txt"), "unsigned\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "unsigned.txt"], root),
        "add unsigned",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--no-gpg-sign", "-m", "unsigned commit"], root),
        "commit unsigned",
    );
    let unsigned_oid = stdout(&run_libra_command(&["rev-parse", "HEAD"], root))
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["replace", &unsigned_oid, &signed_oid], root),
        "replace unsigned with signed",
    );
    // `cat-file -p` on the replaced unsigned commit now exposes the `gpgsig` header.
    let cat_replaced = stdout(&run_libra_command(&["cat-file", "-p", &unsigned_oid], root));
    assert!(
        cat_replaced.contains("gpgsig "),
        "replaced commit must carry gpgsig header:\n{cat_replaced}"
    );
    let verify_replaced = run_libra_command(&["verify-commit", &unsigned_oid], root);
    assert_cli_success(&verify_replaced, "verify-commit replaced commit");

    // With `GIT_NO_REPLACE_OBJECTS=1`, the original unsigned commit fails verify-commit.
    let verify_raw = run_libra_command_with_env(
        &["verify-commit", &unsigned_oid],
        root,
        &[("GIT_NO_REPLACE_OBJECTS", "1")],
    );
    assert!(
        !verify_raw.status.success(),
        "unsigned original commit must fail verify-commit under GIT_NO_REPLACE_OBJECTS=1"
    );
}

/// LSD-15 (#960 / TC-1735, TC-1736): `GIT_REPLACE_REF_BASE` isolates replace
/// refs across `replace`, `log`, `cat-file`, and `rev-parse`, and `log
/// --decorate --color=always` colors `replaced` using `color.decorate.grafted`.
#[test]
fn replace_env_ref_base_and_log_decoration_tc1735_tc1736() {
    let repo = two_commit_repo();
    let root = repo.path();

    // Add a third commit so grafting c3 -> c1 skips c2.
    fs::write(root.join("tracked.txt"), "third\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage third",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "third", "--no-verify"], root),
        "third commit",
    );

    let c1 = stdout(&run_libra_command(&["rev-parse", "HEAD~2"], root))
        .trim()
        .to_string();
    let c3 = stdout(&run_libra_command(&["rev-parse", "HEAD"], root))
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["config", "color.decorate.grafted", "black"], root),
        "set color.decorate.grafted=black",
    );

    // TC-1735: default refs/replace namespace + color.decorate.grafted colors `replaced`.
    assert_cli_success(
        &run_libra_command(&["replace", "--graft", &c3, &c1], root),
        "replace --graft in default namespace",
    );
    let log_default_color =
        run_libra_command(&["log", "--decorate=short", "--color=always", "-1"], root);
    assert_cli_success(&log_default_color, "log --decorate --color=always default");
    let default_color_out = stdout(&log_default_color);
    assert!(
        default_color_out.contains("\x1b[30mreplaced\x1b[m"),
        "expected black-colored `replaced` marker from color.decorate.grafted:\n{default_color_out:?}"
    );
    let subjects_default = stdout(&run_libra_command(&["log", "--format=%s"], root));
    assert_eq!(
        subjects_default.lines().collect::<Vec<_>>(),
        vec!["third", "base"],
        "default graft must skip second commit"
    );
    assert_eq!(
        stdout(&run_libra_command(&["rev-parse", &format!("{c3}^")], root)).trim(),
        c1,
        "rev-parse must honor default replace graft"
    );
    let cat_default = stdout(&run_libra_command(&["cat-file", "-p", &c3], root));
    assert!(
        cat_default.contains(&format!("parent {c1}\n")),
        "cat-file -p must reflect default graft:\n{cat_default}"
    );

    // TC-1736: GIT_REPLACE_REF_BASE=refs/replace2/ isolates from default refs/replace.
    let env_r2 = &[("GIT_REPLACE_REF_BASE", "refs/replace2/")];
    let list_r2_empty = run_libra_command_with_env(&["replace", "-l"], root, env_r2);
    assert_cli_success(
        &list_r2_empty,
        "replace -l under refs/replace2/ before write",
    );
    assert!(
        stdout(&list_r2_empty).trim().is_empty(),
        "refs/replace2/ must not list default refs/replace entries: {}",
        stdout(&list_r2_empty)
    );
    let subjects_r2_before = stdout(&run_libra_command_with_env(
        &["log", "--format=%s"],
        root,
        env_r2,
    ));
    assert_eq!(
        subjects_r2_before.lines().collect::<Vec<_>>(),
        vec!["third", "second", "base"],
        "under empty refs/replace2/, default graft must not apply"
    );
    let log_r2_before_dec = stdout(&run_libra_command_with_env(
        &["log", "--decorate=short", "-1"],
        root,
        env_r2,
    ));
    assert!(
        !log_r2_before_dec.contains("replaced"),
        "under empty refs/replace2/, HEAD must not be decorated as replaced:\n{log_r2_before_dec}"
    );

    // Delete the default replacement so only refs/replace2/ holds a graft.
    assert_cli_success(
        &run_libra_command(&["replace", "-d", &c3], root),
        "delete default replace ref",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["replace", "--graft", &c3, &c1], root, env_r2),
        "replace --graft under refs/replace2/",
    );
    assert!(
        root.join(".libra/refs/replace2").join(&c3).exists(),
        "graft under GIT_REPLACE_REF_BASE must write .libra/refs/replace2/<oid>"
    );

    // Without GIT_REPLACE_REF_BASE, refs/replace2/ neither lists nor applies.
    assert!(
        stdout(&run_libra_command(&["replace", "-l"], root))
            .trim()
            .is_empty(),
        "default replace -l must not show refs/replace2/ entries"
    );
    assert_eq!(
        stdout(&run_libra_command(&["log", "--format=%s"], root))
            .lines()
            .collect::<Vec<_>>(),
        vec!["third", "second", "base"],
        "default log must not apply refs/replace2/ graft"
    );

    // With GIT_REPLACE_REF_BASE=refs/replace2/, replace -l, log, cat-file, rev-parse all apply.
    let list_r2 = run_libra_command_with_env(&["replace", "-l"], root, env_r2);
    assert_cli_success(&list_r2, "replace -l under refs/replace2/");
    assert_eq!(stdout(&list_r2).trim(), c3);

    let log_r2_color = run_libra_command_with_env(
        &["log", "--decorate=short", "--color=always", "-1"],
        root,
        env_r2,
    );
    assert_cli_success(
        &log_r2_color,
        "log --decorate --color=always under replace2",
    );
    assert!(
        stdout(&log_r2_color).contains("\x1b[30mreplaced\x1b[m"),
        "expected black-colored `replaced` marker under refs/replace2/: {:?}",
        stdout(&log_r2_color)
    );
    assert_eq!(
        stdout(&run_libra_command_with_env(
            &["log", "--format=%s"],
            root,
            env_r2,
        ))
        .lines()
        .collect::<Vec<_>>(),
        vec!["third", "base"],
        "log under refs/replace2/ must apply the graft"
    );
    assert_eq!(
        stdout(&run_libra_command_with_env(
            &["rev-parse", &format!("{c3}^")],
            root,
            env_r2,
        ))
        .trim(),
        c1,
        "rev-parse under refs/replace2/ must apply the graft"
    );
    let cat_r2 = stdout(&run_libra_command_with_env(
        &["cat-file", "-p", &c3],
        root,
        env_r2,
    ));
    assert!(
        cat_r2.contains(&format!("parent {c1}\n")),
        "cat-file -p under refs/replace2/ must reflect graft:\n{cat_r2}"
    );

    // `replace -d` under refs/replace2/ removes the entry cleanly.
    assert_cli_success(
        &run_libra_command_with_env(&["replace", "-d", &c3], root, env_r2),
        "replace -d under refs/replace2/",
    );
    assert!(
        !root.join(".libra/refs/replace2").join(&c3).exists(),
        "replace -d under refs/replace2/ must remove loose file"
    );

    // Invalid GIT_REPLACE_REF_BASE values fail closed.
    for bad in [
        "refs/",
        "refs",
        "../escape",
        "refs/replace/../escape",
        "custom/no-refs",
    ] {
        let out =
            run_libra_command_with_env(&["replace", "-l"], root, &[("GIT_REPLACE_REF_BASE", bad)]);
        assert!(
            !out.status.success(),
            "invalid GIT_REPLACE_REF_BASE='{bad}' must fail closed; stdout={} stderr={}",
            stdout(&out),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
