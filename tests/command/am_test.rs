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
    run_libra_command_with_env(args, cwd, &[("LIBRA_STORAGE_BACKEND", "sqlite")])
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN", "1"),
        ],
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN", "1"),
        ],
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &x),
        ],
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &x),
        ],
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &y),
        ],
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
        &[
            ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO", &y),
        ],
    );
    assert!(!again.status.success(), "{again:?}");
    let (_human, again_report) = parse_cli_error_stderr(&again.stderr);
    assert_eq!(again_report.error_code, "LBR-REPO-003");
}
