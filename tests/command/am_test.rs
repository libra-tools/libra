//! `am` on an unborn branch.

use std::fs;

use serial_test::serial;
use tempfile::tempdir;

use crate::command::{
    assert_cli_success, parse_cli_error_stderr, run_libra_command, run_libra_command_with_env,
};

fn source_repo_with_commits(count: usize) -> tempfile::TempDir {
    let repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], repo.path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], repo.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "author@example.com"], repo.path()),
        "email",
    );
    for i in 0..count {
        let name = format!("file{i}.txt");
        fs::write(repo.path().join(&name), format!("content {i}\n")).unwrap();
        assert_cli_success(&run_libra_command(&["add", &name], repo.path()), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("commit {i}")], repo.path()),
            "commit",
        );
    }
    repo
}

#[test]
#[serial(cwd)]
fn am_unborn_single_patch_creates_root_commit() {
    let source = source_repo_with_commits(1);
    let out = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "-o",
                out.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let patch = fs::read_dir(out.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    let am = run_libra_command(&["am", patch.to_str().unwrap()], target.path());
    assert_cli_success(&am, "am on unborn");
    let log = run_libra_command(&["log", "--format=%s"], target.path());
    let text = String::from_utf8_lossy(&log.stdout);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(text.contains("commit 0"), "{text}");
    let parents = run_libra_command(&["log", "-1", "--format=%P"], target.path());
    assert!(String::from_utf8_lossy(&parents.stdout).trim().is_empty());
}

#[test]
#[serial(cwd)]
fn am_unborn_series_matches_git_history() {
    let source = source_repo_with_commits(2);
    let out = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-2",
                "-o",
                out.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let mut patches: Vec<_> = fs::read_dir(out.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    patches.sort();
    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    let mut args = vec!["am".to_string()];
    args.extend(
        patches
            .iter()
            .map(|path| path.to_string_lossy().into_owned()),
    );
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    assert_cli_success(&run_libra_command(&refs, target.path()), "am series");
    let log = run_libra_command(&["log", "--format=%s"], target.path());
    let text = String::from_utf8_lossy(&log.stdout);
    assert!(
        text.contains("commit 1") && text.contains("commit 0"),
        "{text}"
    );
}

#[test]
#[serial(cwd)]
fn am_unborn_second_patch_abort_restores_unborn() {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], source.path()),
        "source name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "source email",
    );
    fs::write(source.path().join("a.txt"), "clean\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one"], source.path()),
        "commit one",
    );
    fs::write(source.path().join("a.txt"), "changed\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add two",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two"], source.path()),
        "commit two",
    );
    let patches = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-2",
                "-o",
                patches.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let mut files: Vec<_> = fs::read_dir(patches.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    assert_eq!(files.len(), 2);
    // Make the first mail write a different line than the one recorded in
    // the second mail's context, so the second mail pauses on a conflict.
    let first = fs::read_to_string(&files[0])
        .unwrap()
        .replace("\n+clean\n", "\n+different\n");
    fs::write(&files[0], first).unwrap();

    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    fs::write(target.path().join("notes.txt"), "unique notes\n").unwrap();
    let before_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&before_index, "snapshot index");
    assert!(before_index.stdout.is_empty());

    let am = run_libra_command(
        &["am", files[0].to_str().unwrap(), files[1].to_str().unwrap()],
        target.path(),
    );
    assert!(!am.status.success(), "{am:?}");
    let (_human, report) = parse_cli_error_stderr(&am.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");

    let abort = run_libra_command(&["am", "--abort"], target.path());
    assert_cli_success(&abort, "am abort");
    let head = run_libra_command(&["rev-parse", "HEAD"], target.path());
    assert!(!head.status.success(), "branch must be unborn: {head:?}");
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&symbolic, "symbolic HEAD");
    assert_eq!(
        String::from_utf8_lossy(&symbolic.stdout).trim(),
        "refs/heads/main"
    );
    let after_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&after_index, "index after abort");
    assert!(after_index.stdout.is_empty(), "{after_index:?}");
    assert_eq!(
        fs::read_to_string(target.path().join("notes.txt")).unwrap(),
        "unique notes\n"
    );
    assert!(!target.path().join("a.txt").exists());
    let visible: Vec<_> = fs::read_dir(target.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name != ".libra" && name != ".libra-test-home")
        .collect();
    assert_eq!(visible, vec!["notes.txt"]);

    let resumed = run_libra_command(&["am", "--continue"], target.path());
    assert!(!resumed.status.success(), "{resumed:?}");
    let (_human, resumed_report) = parse_cli_error_stderr(&resumed.stderr);
    assert_eq!(resumed_report.message, "no am operation is in progress");
}

fn workspace_hash_snapshot(repo: &std::path::Path) -> std::collections::BTreeMap<String, String> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, String>,
    ) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if dir == root && (name_str == ".libra" || name_str == ".libra-test-home") {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let hashed = run_libra_command(&["hash-object", &rel], root);
                assert_cli_success(&hashed, "hash-object");
                out.insert(
                    rel,
                    String::from_utf8_lossy(&hashed.stdout).trim().to_string(),
                );
            }
        }
    }
    let mut map = std::collections::BTreeMap::new();
    walk(repo, repo, &mut map);
    map
}

#[test]
#[serial(cwd)]
fn am_unborn_first_patch_abort_restores_unborn() {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], source.path()),
        "source name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "source email",
    );
    fs::write(source.path().join("a.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base"], source.path()),
        "commit base",
    );
    fs::write(source.path().join("a.txt"), "modified\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add mod",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modify a"], source.path()),
        "commit mod",
    );
    fs::write(source.path().join("b.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "b.txt"], source.path()),
        "add b",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add b"], source.path()),
        "commit b",
    );

    // Build a two-patch mbox whose first mail modifies `a.txt` (absent in the
    // unborn empty tree), so `am` pauses immediately on mail #1 with no HEAD.
    let mbox_out = run_libra_command(&["format-patch", "--stdout", "-2", "HEAD"], source.path());
    assert_cli_success(&mbox_out, "format-patch --stdout");
    let mbox_dir = tempdir().unwrap();
    let mbox_path = mbox_dir.path().join("series.mbox");
    fs::write(&mbox_path, &mbox_out.stdout).unwrap();

    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    let sym_before = run_libra_command(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&sym_before, "symbolic HEAD before");
    assert_eq!(
        String::from_utf8_lossy(&sym_before.stdout).trim(),
        "refs/heads/main"
    );
    fs::write(
        target.path().join("notes.txt"),
        "unique first-pause notes\n",
    )
    .unwrap();
    let before_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&before_index, "snapshot index before");
    assert!(before_index.stdout.is_empty());
    let before_worktree = workspace_hash_snapshot(target.path());

    // AC1: first patch pauses with LBR-CONFLICT-001 (HEAD still unborn).
    let am = run_libra_command(&["am", mbox_path.to_str().unwrap()], target.path());
    assert!(!am.status.success(), "{am:?}");
    let (_human, report) = parse_cli_error_stderr(&am.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    let head_while_paused = run_libra_command(&["rev-parse", "HEAD"], target.path());
    assert!(
        !head_while_paused.status.success(),
        "HEAD should remain missing on first-patch pause: {head_while_paused:?}"
    );

    // AC2: `libra am --abort` exits 0 when current HEAD is missing.
    let abort = run_libra_command(&["am", "--abort"], target.path());
    assert_cli_success(&abort, "am abort after first-patch pause");

    // AC3: symbolic HEAD is preserved.
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&symbolic, "symbolic HEAD after abort");
    assert_eq!(
        String::from_utf8_lossy(&symbolic.stdout).trim(),
        "refs/heads/main"
    );

    // AC4: branch remains unborn (rev-parse HEAD fails).
    let head = run_libra_command(&["rev-parse", "HEAD"], target.path());
    assert!(
        !head.status.success(),
        "branch must remain unborn: {head:?}"
    );

    // AC5: am sequencer state is cleared (no kind='am' row remains).
    let resumed = run_libra_command(&["am", "--continue"], target.path());
    assert!(!resumed.status.success(), "{resumed:?}");
    let (_human, resumed_report) = parse_cli_error_stderr(&resumed.stderr);
    assert_eq!(resumed_report.message, "no am operation is in progress");

    // AC6: index matches pre-am snapshot.
    let after_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&after_index, "index after abort");
    assert_eq!(after_index.stdout, before_index.stdout);

    // AC7: workspace path -> hash-object snapshot matches pre-am snapshot.
    let after_worktree = workspace_hash_snapshot(target.path());
    assert_eq!(after_worktree, before_worktree);
}

#[test]
#[serial(cwd)]
fn am_unborn_abort_refuses_user_commit_after_first_pause() {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], source.path()),
        "source name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "source email",
    );
    fs::write(source.path().join("a.txt"), "clean\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one"], source.path()),
        "commit one",
    );
    fs::write(source.path().join("a.txt"), "changed\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add two",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two"], source.path()),
        "commit two",
    );
    let patches = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "-o",
                patches.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let patch = fs::read_dir(patches.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();

    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    let am = run_libra_command(&["am", patch.to_str().unwrap()], target.path());
    assert!(!am.status.success(), "{am:?}");
    let (_human, report) = parse_cli_error_stderr(&am.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");

    fs::write(target.path().join("a.txt"), "user root\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], target.path()),
        "add user",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "user"], target.path()),
        "commit user",
    );
    let user = run_libra_command(&["rev-parse", "HEAD"], target.path());
    assert_cli_success(&user, "user head");
    let user = String::from_utf8_lossy(&user.stdout).trim().to_string();

    fs::write(target.path().join("a.txt"), "staged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], target.path()),
        "add staged",
    );
    fs::write(target.path().join("a.txt"), "unstaged\n").unwrap();
    let before_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&before_index, "snapshot index");
    let before_worktree = fs::read(target.path().join("a.txt")).unwrap();

    let abort = run_libra_command(&["am", "--abort"], target.path());
    assert!(!abort.status.success(), "{abort:?}");
    let (human, report) = parse_cli_error_stderr(&abort.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    let hints: Vec<_> = human
        .lines()
        .filter(|line| line.starts_with("Hint: "))
        .collect();
    assert_eq!(
        hints,
        vec![
            "Hint: the branch was unborn when am paused, so there is no earlier tip to reset to; save the new commits on another branch first ('libra branch <name>')",
            "Hint: the new commits stay reachable via the reflog either way",
        ]
    );
    let head = run_libra_command(&["rev-parse", "refs/heads/main"], target.path());
    assert_cli_success(&head, "branch after refusal");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), user);
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&symbolic, "symbolic HEAD");
    assert_eq!(
        String::from_utf8_lossy(&symbolic.stdout).trim(),
        "refs/heads/main"
    );
    let after_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&after_index, "index after refusal");
    assert_eq!(after_index.stdout, before_index.stdout);
    assert_eq!(
        fs::read(target.path().join("a.txt")).unwrap(),
        before_worktree
    );

    let cont = run_libra_command(&["am", "--continue"], target.path());
    assert!(!cont.status.success(), "{cont:?}");
    let (_human, cont_report) = parse_cli_error_stderr(&cont.stderr);
    assert_ne!(cont_report.message, "no am operation is in progress");
}

fn run_sqlite(args: &[&str], cwd: &std::path::Path) -> std::process::Output {
    run_libra_command(args, cwd)
}

fn conflicting_two_patch_series() -> (tempfile::TempDir, Vec<std::path::PathBuf>) {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_sqlite(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_sqlite(&["config", "user.name", "A U Thor"], source.path()),
        "source name",
    );
    assert_cli_success(
        &run_sqlite(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "source email",
    );
    fs::write(source.path().join("a.txt"), "clean\n").unwrap();
    assert_cli_success(&run_sqlite(&["add", "a.txt"], source.path()), "add one");
    assert_cli_success(
        &run_sqlite(&["commit", "-m", "one"], source.path()),
        "commit one",
    );
    fs::write(source.path().join("a.txt"), "changed\n").unwrap();
    assert_cli_success(&run_sqlite(&["add", "a.txt"], source.path()), "add two");
    assert_cli_success(
        &run_sqlite(&["commit", "-m", "two"], source.path()),
        "commit two",
    );
    let patches = tempdir().unwrap();
    assert_cli_success(
        &run_sqlite(
            &[
                "format-patch",
                "-2",
                "-o",
                patches.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let mut files: Vec<_> = fs::read_dir(patches.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    let first = fs::read_to_string(&files[0])
        .unwrap()
        .replace("\n+clean\n", "\n+different\n");
    fs::write(&files[0], first).unwrap();
    (patches, files)
}

fn init_sqlite_target() -> tempfile::TempDir {
    let target = tempdir().unwrap();
    assert_cli_success(
        &run_sqlite(&["init", "--vault=false"], target.path()),
        "target init",
    );
    assert_cli_success(
        &run_sqlite(&["config", "user.name", "A U Thor"], target.path()),
        "target name",
    );
    assert_cli_success(
        &run_sqlite(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "target email",
    );
    fs::write(target.path().join("notes.txt"), "unique notes\n").unwrap();
    target
}

#[test]
#[serial(cwd)]
fn am_unborn_abort_txn_rollback_then_retry() {
    let (_patches, files) = conflicting_two_patch_series();
    let target = init_sqlite_target();
    let am = run_sqlite(
        &["am", files[0].to_str().unwrap(), files[1].to_str().unwrap()],
        target.path(),
    );
    assert!(!am.status.success(), "{am:?}");
    let paused = run_sqlite(&["rev-parse", "HEAD"], target.path());
    assert_cli_success(&paused, "paused root");
    let paused = String::from_utf8_lossy(&paused.stdout).trim().to_string();

    let injected = run_libra_command_with_env(
        &["am", "--abort"],
        target.path(),
        &[("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN", "1")],
    );
    assert!(!injected.status.success(), "{injected:?}");
    let (human, _report) = parse_cli_error_stderr(&injected.stderr);
    assert!(
        human.contains(
            "test-injected am abort failure after deleting the branch ref in the transaction"
        ),
        "{human}"
    );
    let head = run_sqlite(&["rev-parse", "refs/heads/main"], target.path());
    assert_cli_success(&head, "branch after rollback");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), paused);
    let index = run_sqlite(&["ls-files", "--stage"], target.path());
    assert_cli_success(&index, "index after rollback");
    assert!(index.stdout.is_empty(), "{index:?}");
    assert!(!target.path().join("a.txt").exists());
    assert_eq!(
        fs::read_to_string(target.path().join("notes.txt")).unwrap(),
        "unique notes\n"
    );
    // A second injected abort reaches the same guarded transaction, proving the
    // session row survived the rollback (without consuming it via --continue).
    let again = run_libra_command_with_env(
        &["am", "--abort"],
        target.path(),
        &[("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN", "1")],
    );
    assert!(!again.status.success(), "{again:?}");
    let (human, _report) = parse_cli_error_stderr(&again.stderr);
    assert!(
        human.contains(
            "test-injected am abort failure after deleting the branch ref in the transaction"
        ),
        "{human}"
    );

    let retry = run_sqlite(&["am", "--abort"], target.path());
    assert_cli_success(&retry, "abort retry");
    let head = run_sqlite(&["rev-parse", "HEAD"], target.path());
    assert!(!head.status.success(), "{head:?}");
    let cont = run_sqlite(&["am", "--continue"], target.path());
    assert!(!cont.status.success(), "{cont:?}");
    let (_human, cont_report) = parse_cli_error_stderr(&cont.stderr);
    assert_eq!(cont_report.message, "no am operation is in progress");
}

#[test]
#[serial(cwd)]
fn am_unborn_abort_refuses_when_branch_moved_before_delete() {
    // Second-patch shape: expected_head=Some(root), then a concurrent move to X.
    let (_patches, files) = conflicting_two_patch_series();
    let target = init_sqlite_target();
    let am = run_sqlite(
        &["am", files[0].to_str().unwrap(), files[1].to_str().unwrap()],
        target.path(),
    );
    assert!(!am.status.success(), "{am:?}");
    let root = run_sqlite(&["rev-parse", "HEAD"], target.path());
    assert_cli_success(&root, "root");
    let root = String::from_utf8_lossy(&root.stdout).trim().to_string();
    assert_cli_success(
        &run_sqlite(
            &["commit", "--allow-empty", "-m", "concurrent"],
            target.path(),
        ),
        "concurrent commit",
    );
    let x = run_sqlite(&["rev-parse", "HEAD"], target.path());
    assert_cli_success(&x, "concurrent id");
    let x = String::from_utf8_lossy(&x.stdout).trim().to_string();
    assert_cli_success(
        &run_sqlite(&["update-ref", "refs/heads/main", &root], target.path()),
        "move branch back",
    );
    let abort = run_libra_command_with_env(
        &["am", "--abort"],
        target.path(),
        &[("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &x)],
    );
    assert!(!abort.status.success(), "{abort:?}");
    let (_human, report) = parse_cli_error_stderr(&abort.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    let head = run_sqlite(&["rev-parse", "refs/heads/main"], target.path());
    assert_cli_success(&head, "branch after refusal");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), x);
    let symbolic = run_sqlite(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&symbolic, "symbolic HEAD");
    assert_eq!(
        String::from_utf8_lossy(&symbolic.stdout).trim(),
        "refs/heads/main"
    );
    let again = run_libra_command_with_env(
        &["am", "--abort"],
        target.path(),
        &[("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &x)],
    );
    assert!(!again.status.success(), "{again:?}");
    let (_human, again_report) = parse_cli_error_stderr(&again.stderr);
    assert_eq!(again_report.error_code, "LBR-REPO-003");

    // First-patch shape: expected_head=None, then a concurrent branch creation Y.
    let (_patches2, files2) = conflicting_two_patch_series();
    let patch = &files2[1];
    let target2 = init_sqlite_target();
    let am = run_sqlite(&["am", patch.to_str().unwrap()], target2.path());
    assert!(!am.status.success(), "{am:?}");
    let tree = run_sqlite(&["write-tree"], target2.path());
    assert_cli_success(&tree, "empty tree");
    let tree = String::from_utf8_lossy(&tree.stdout).trim().to_string();
    let y = run_sqlite(&["commit-tree", &tree, "-m", "concurrent"], target2.path());
    assert_cli_success(&y, "commit tree");
    let y = String::from_utf8_lossy(&y.stdout).trim().to_string();
    let abort = run_libra_command_with_env(
        &["am", "--abort"],
        target2.path(),
        &[("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &y)],
    );
    assert!(!abort.status.success(), "{abort:?}");
    let (_human, report) = parse_cli_error_stderr(&abort.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    let head = run_sqlite(&["rev-parse", "refs/heads/main"], target2.path());
    assert_cli_success(&head, "created branch after refusal");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), y);
    let again = run_libra_command_with_env(
        &["am", "--abort"],
        target2.path(),
        &[("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &y)],
    );
    assert!(!again.status.success(), "{again:?}");
    let (_human, again_report) = parse_cli_error_stderr(&again.stderr);
    assert_eq!(again_report.error_code, "LBR-REPO-003");
}

/// I1041-06: `src/command/am.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn am_routes_index_publish() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    std::fs::write(p.join("script.sh"), "#!/bin/sh\necho hi\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "script.sh"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Apply a patch that changes file content AND executable mode so `am`
    // exercises its own index mode-update publish site (`am.rs`).
    let patch_path = p.join("mode.patch");
    std::fs::write(
        &patch_path,
        concat!(
            "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n",
            "From: T <t@t>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] chmod script\n\n",
            "---\n",
            "diff --git a/script.sh b/script.sh\n",
            "old mode 100644\n",
            "new mode 100755\n",
            "--- a/script.sh\n",
            "+++ b/script.sh\n",
            "@@ -1,2 +1,2 @@\n",
            " #!/bin/sh\n",
            "-echo hi\n",
            "+echo hello\n",
        ),
    )
    .expect("write patch");

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();

    assert_cli_success(
        &run_libra_command(&["am", patch_path.to_str().expect("utf8")], p),
        "am mode.patch",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "am must bump index-tx epoch (before={before}, after={after})"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn am_three_way_full_oid_propagates_dangling_pack_idx_as_error_not_conflict() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "."], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    fs::write(p.join("f.txt"), "diverged worktree line\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Place a dangling `.idx` symlink inside `.libra/objects/pack/`.
    let pack_dir = p.join(".libra/objects/pack");
    fs::create_dir_all(&pack_dir).expect("create pack dir");
    std::os::unix::fs::symlink(
        pack_dir.join("missing-target.idx"),
        pack_dir.join("pack-dangling.idx"),
    )
    .expect("create dangling idx symlink");

    // Full 40-hex OID bypasses prefix scanning and reaches `load_blob_bounded`.
    // The dangling `.idx` scan failure MUST surface as a fatal error (`Invalid` /
    // `am_state_error`), NEVER as a misleading `LBR-CONFLICT-001`!
    let full_pre = "1111111111111111111111111111111111111111";
    let full_post = "2222222222222222222222222222222222222222";
    let patch_dir = tempdir().expect("patch tempdir");
    let patch_path = patch_dir.path().join("full_oid.patch");
    fs::write(
        &patch_path,
        format!(
            "From 3333333333333333333333333333333333333333 Mon Sep 17 00:00:00 2001\n\
From: T <t@t>\n\
Date: Mon, 1 Jan 2024 00:00:00 +0000\n\
Subject: [PATCH] full oid three-way\n\n\
---\n\
diff --git a/f.txt b/f.txt\n\
index {full_pre}..{full_post} 100644\n\
--- a/f.txt\n\
+++ b/f.txt\n\
@@ -1 +1 @@\n\
-old base line\n\
+new theirs line\n"
        ),
    )
    .expect("write patch");

    // Invoke `am::execute_safe` directly so it exercises `resolve_three_way_bases` ->
    // `prepare_patch_opts` -> `map_resolver` -> `resolve_local_base_blob` ->
    // `load_blob_bounded` -> `list_pack_indexes` without the CLI op-snapshot wrapper.
    let _guard = libra::utils::test::ChangeDirGuard::new(p);
    let err = libra::command::am::execute_safe(
        libra::command::am::AmArgs {
            patches: vec![patch_path.to_string_lossy().into_owned()],
            continue_am: false,
            skip: false,
            abort: false,
            three_way: true,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect_err("am -3 must fail closed on dangling pack .idx");
    assert_ne!(
        err.stable_code(),
        libra::utils::error::StableErrorCode::ConflictOperationBlocked,
        "dangling .idx scan failure must not be misclassified as conflict; err={err}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("cannot apply") && msg.contains("cannot list pack indexes"),
        "expected pack-index scan error propagated via Invalid in am error, got: {msg}"
    );
}
