//! `am` on an unborn branch.

use std::fs;

use serial_test::serial;
use tempfile::tempdir;

use crate::command::{
    assert_cli_success, create_committed_repo_via_cli, parse_cli_error_stderr, run_libra_command,
    run_libra_command_with_env,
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

    // SAA-10 AC1 (#907 AC3): compare per-commit tree OID, parent chain, author
    // name/email, author date, and commit message body byte-for-byte against Git.
    let git_target = tempdir().unwrap();
    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(git_target.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git(&["init", "-q", "-b", "main"]);
    run_git(&["config", "user.name", "A U Thor"]);
    run_git(&["config", "user.email", "author@example.com"]);
    let mut git_am_args = vec!["am"];
    let patch_strs: Vec<&str> = patches.iter().map(|p| p.to_str().unwrap()).collect();
    git_am_args.extend(patch_strs);
    run_git(&git_am_args);

    let libra_meta = run_libra_command(&["log", "--format=%an|%ae|%at|%B<<END>>"], target.path());
    assert_cli_success(&libra_meta, "libra log metadata");
    let git_meta = run_git(&["log", "--format=%an|%ae|%at|%B<<END>>"]);
    assert_eq!(
        String::from_utf8_lossy(&libra_meta.stdout),
        String::from_utf8_lossy(&git_meta.stdout),
        "unborn am series must match Git per-commit author, date, and message byte-for-byte"
    );
    for rev in ["HEAD^{tree}", "HEAD^^{tree}"] {
        let libra_tree = run_libra_command(&["rev-parse", rev], target.path());
        assert_cli_success(&libra_tree, rev);
        let git_tree = run_git(&["rev-parse", rev]);
        assert_eq!(
            String::from_utf8_lossy(&libra_tree.stdout).trim(),
            String::from_utf8_lossy(&git_tree.stdout).trim(),
            "tree OID for {rev} must match Git byte-for-byte"
        );
    }
    let root_parents = run_libra_command(&["log", "--reverse", "--format=%P"], target.path());
    let root_parents_str = String::from_utf8_lossy(&root_parents.stdout);
    let parent_lines: Vec<&str> = root_parents_str.lines().collect();
    assert_eq!(parent_lines.len(), 2);
    assert!(parent_lines[0].is_empty(), "first commit must be root");
    assert!(
        !parent_lines[1].is_empty(),
        "second commit must have root parent"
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

    // DFP-01 AC7 / t4151#10: Git-parity `am --abort` after a user commit warns
    // `Not rewinding to ORIG_HEAD`, clears the `am` session with exit 0, and
    // leaves HEAD, the user commit, index, and worktree intact.
    let abort = run_libra_command(&["am", "--abort"], target.path());
    assert_cli_success(&abort, "am abort after user commit on unborn branch");
    let abort_stderr = String::from_utf8_lossy(&abort.stderr);
    assert!(
        abort_stderr.contains("Not rewinding to ORIG_HEAD"),
        "expected HEAD-moved warning, got:\n{abort_stderr}"
    );
    let head = run_libra_command(&["rev-parse", "refs/heads/main"], target.path());
    assert_cli_success(&head, "branch after abort");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), user);
    let symbolic = run_libra_command(&["symbolic-ref", "HEAD"], target.path());
    assert_cli_success(&symbolic, "symbolic HEAD");
    assert_eq!(
        String::from_utf8_lossy(&symbolic.stdout).trim(),
        "refs/heads/main"
    );
    let after_index = run_libra_command(&["ls-files", "--stage"], target.path());
    assert_cli_success(&after_index, "index after abort");
    assert_eq!(after_index.stdout, before_index.stdout);
    assert_eq!(
        fs::read(target.path().join("a.txt")).unwrap(),
        before_worktree
    );

    let cont = run_libra_command(&["am", "--continue"], target.path());
    assert!(!cont.status.success(), "{cont:?}");
    let (_human, cont_report) = parse_cli_error_stderr(&cont.stderr);
    assert_eq!(cont_report.message, "no am operation is in progress");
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
    let stage_before = run_sqlite(&["ls-files", "--stage"], target.path());
    assert_cli_success(&stage_before, "index before refusal");
    assert!(
        !stage_before.stdout.is_empty(),
        "expected tracked index entries before abort"
    );
    let worktree_before =
        fs::read_to_string(target.path().join("a.txt")).expect("read a.txt before refusal");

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
    let stage_after = run_sqlite(&["ls-files", "--stage"], target.path());
    assert_cli_success(&stage_after, "index after refusal");
    assert_eq!(
        stage_after.stdout, stage_before.stdout,
        "refused unborn am --abort must leave the index intact"
    );
    assert_eq!(
        fs::read_to_string(target.path().join("a.txt")).expect("read a.txt after refusal"),
        worktree_before,
        "refused unborn am --abort must leave tracked worktree files intact"
    );
    // Follow-up `am --abort` now observes the already-moved HEAD upfront and
    // clears the session with exit 0 while keeping `x` and workspace intact.
    let again = run_sqlite(&["am", "--abort"], target.path());
    assert_cli_success(&again, "follow-up abort after observed branch move");
    assert!(
        String::from_utf8_lossy(&again.stderr).contains("Not rewinding to ORIG_HEAD"),
        "expected Not rewinding warning: {}",
        String::from_utf8_lossy(&again.stderr)
    );
    let head_after = run_sqlite(&["rev-parse", "refs/heads/main"], target.path());
    assert_cli_success(&head_after, "branch preserved after follow-up abort");
    assert_eq!(String::from_utf8_lossy(&head_after.stdout).trim(), x);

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
    let again = run_sqlite(&["am", "--abort"], target2.path());
    assert_cli_success(&again, "follow-up abort clears session keeping Y");
    let head_after2 = run_sqlite(&["rev-parse", "refs/heads/main"], target2.path());
    assert_cli_success(&head_after2, "branch Y preserved");
    assert_eq!(String::from_utf8_lossy(&head_after2.stdout).trim(), y);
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
            retry: false,
            skip: false,
            abort: false,
            three_way: true,
            no_three_way: false,
            strip: None,
            context: None,
            directory: None,
            no_quiet: false,
            signoff: false,
            no_signoff: false,
            whitespace: None,
            quoted_cr: None,
            empty: None,
            allow_empty: false,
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

#[cfg(unix)]
#[test]
fn am_rejects_fifo_patch_input_nonblocking() {
    use std::ffi::CString;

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
    fs::write(p.join("f.txt"), "base\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    let fifo_dir = tempdir().expect("fifo dir");
    let fifo_path = fifo_dir.path().join("patch.fifo");
    let c_path = CString::new(fifo_path.to_str().expect("utf8 fifo path")).expect("cstring");
    // SAFETY: `c_path` is a valid NUL-terminated path passed to mkfifo(3).
    assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0, "mkfifo");

    let out = run_libra_command(&["am", fifo_path.to_str().expect("utf8")], p);
    assert!(
        !out.status.success(),
        "FIFO patch input must be rejected fail-closed without blocking"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a regular file"),
        "expected regular-file rejection, got:\n{stderr}"
    );
    let abort = run_libra_command(&["am", "--abort"], p);
    assert!(!abort.status.success(), "no am state should be claimed");
}

#[test]
fn am_core_options_work_across_storage_backends() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "."], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Backend Tester"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "bt@example.com"], p),
        "email",
    );
    fs::create_dir_all(p.join("nested")).expect("mkdir nested");
    fs::write(p.join("nested/f.txt"), "X\nY\nc1\nold\nc2\nP\nQ\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "nested/f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &base], p),
        "detach HEAD",
    );

    let patch_dir = tempdir().expect("patch dir");
    let patch_path = patch_dir.path().join("combo.patch");
    fs::write(
        &patch_path,
        concat!(
            "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n",
            "From: Mail Author <mail@example.com>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] combined am options\n\n",
            "---\n",
            "diff --git a/extra/f.txt b/extra/f.txt\n",
            "--- a/extra/f.txt\n",
            "+++ b/extra/f.txt\n",
            "@@ -1,7 +1,7 @@\n",
            " a\n",
            " b\n",
            " c1\n",
            "-old\n",
            "+new   \n",
            " c2\n",
            " d\n",
            " e\n",
        ),
    )
    .expect("write patch");

    assert_cli_success(
        &run_libra_command(&["config", "set", "am.threeWay", "true"], p),
        "set am.threeWay",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "am",
                "--no-3way",
                "-p2",
                "-C1",
                "--directory=nested",
                "--signoff",
                "--whitespace=fix",
                patch_path.to_str().expect("utf8"),
            ],
            p,
        ),
        "am combined options",
    );

    assert_eq!(
        fs::read_to_string(p.join("nested/f.txt")).expect("read f.txt"),
        "X\nY\nc1\nnew\nc2\nP\nQ\n"
    );
    let commit = String::from_utf8_lossy(&run_libra_command(&["cat-file", "-p", "HEAD"], p).stdout)
        .into_owned();
    assert!(
        commit.contains("Signed-off-by: Backend Tester <bt@example.com>"),
        "expected Signed-off-by trailer:\n{commit}"
    );
    let cur_branch =
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout)
            .trim()
            .to_string();
    assert!(cur_branch.is_empty(), "HEAD must stay detached");
}

#[test]
fn am_abort_refuses_reset_when_ancestry_check_fails() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "."], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Abort Tester"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "abort@example.com"], p),
        "email",
    );
    fs::write(p.join("f.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Pause `am` on a patch that fails to apply cleanly.
    let patch_dir = tempdir().expect("patch dir");
    let patch_path = patch_dir.path().join("conflict.patch");
    fs::write(
        &patch_path,
        concat!(
            "From 2222222222222222222222222222222222222222 Mon Sep 17 00:00:00 2001\n",
            "From: Mail Author <mail@example.com>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] conflicting change\n\n",
            "---\n",
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1 +1 @@\n",
            "-nonexistent\n",
            "+patched\n",
        ),
    )
    .expect("write conflict patch");
    let am_out = run_libra_command(&["am", patch_path.to_str().expect("utf8")], p);
    assert!(!am_out.status.success(), "conflicting patch must pause am");

    // Make two manual commits while am is paused, then remove the intermediate
    // commit object so `is_ancestor(expected_head, current_head)` fails.
    fs::write(p.join("f.txt"), "manual-1\n").expect("write manual-1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add manual-1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "manual-1", "--no-verify"], p),
        "commit manual-1",
    );
    let mid_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    fs::write(p.join("f.txt"), "manual-2\n").expect("write manual-2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add manual-2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "manual-2", "--no-verify"], p),
        "commit manual-2",
    );
    let tip_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let mid_obj = p
        .join(".libra/objects")
        .join(&mid_oid[..2])
        .join(&mid_oid[2..]);
    fs::remove_file(&mid_obj).expect("remove intermediate commit object");

    let abort_out = run_libra_command(&["am", "--abort"], p);
    assert!(
        !abort_out.status.success(),
        "am --abort must fail closed when commit ancestry cannot be verified"
    );
    let stderr = String::from_utf8_lossy(&abort_out.stderr);
    assert!(
        stderr.contains("failed to verify commit ancestry"),
        "expected ancestry verification error, got:\n{stderr}"
    );
    let head_after = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(
        head_after, tip_oid,
        "am --abort must not hard-reset away commits when ancestry check fails"
    );
}

/// SAA-10 AC1 (`t4150` "am into an unborn branch" / TC-1551):
/// `format-patch --numbered-files -o subdir -1 first`, `init`, `am 1`,
/// verifying `HEAD^{tree}` matches `first^{tree}`.
#[test]
fn saa10_t4150_am_into_unborn_branch_tc1551() {
    let source = source_repo_with_commits(1);
    let first_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], source.path()).stdout,
    )
    .trim()
    .to_string();
    let subdir = source.path().join("subdir");
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "--numbered-files",
                "-o",
                subdir.to_str().unwrap(),
                "-1",
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch --numbered-files",
    );
    let patch_file = subdir.join("1");
    assert!(patch_file.is_file(), "expected numbered file subdir/1");

    let target = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], target.path()),
        "init unborn",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], target.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            target.path(),
        ),
        "email",
    );
    assert_cli_success(
        &run_libra_command(&["am", patch_file.to_str().unwrap()], target.path()),
        "am numbered patch into unborn branch",
    );
    let actual_tree = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD^{tree}"], target.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(actual_tree, first_tree, "t4150 unborn tree parity");
}

/// SAA-10 AC2 (`DEFER-SA-20`): unborn first-mail pause recovery via `--skip`
/// (single-mail returning cleanly to unborn, and multi-mail promoting mail #1
/// to root) and `--continue` (creating the root commit and applying mail #1).
#[test]
fn saa10_unborn_first_mail_skip_and_continue_recovery() {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], source.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "email",
    );
    fs::write(source.path().join("a.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add a",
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
        .map(|e| e.unwrap().path())
        .collect();
    patches.sort();

    let init_unborn = || {
        let dir = tempdir().unwrap();
        assert_cli_success(
            &run_libra_command(&["init", "--vault=false"], dir.path()),
            "init",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "A U Thor"], dir.path()),
            "name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "author@example.com"], dir.path()),
            "email",
        );
        dir
    };

    // 1. Single failing mail on unborn -> `--skip` clears state and stays unborn.
    let t1 = init_unborn();
    let p1 = run_libra_command(&["am", patches[0].to_str().unwrap()], t1.path());
    assert!(!p1.status.success(), "mail #0 must pause on unborn");
    assert_cli_success(
        &run_libra_command(&["am", "--skip"], t1.path()),
        "single-mail unborn --skip",
    );
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], t1.path())
            .status
            .success(),
        "branch stays unborn after skipping only mail"
    );

    // 2. Two mails where mail #0 pauses on unborn -> `--skip` promotes mail #1 to root commit.
    let t2 = init_unborn();
    let p2 = run_libra_command(
        &[
            "am",
            patches[0].to_str().unwrap(),
            patches[1].to_str().unwrap(),
        ],
        t2.path(),
    );
    assert!(!p2.status.success(), "mail #0 must pause");
    assert_cli_success(
        &run_libra_command(&["am", "--skip"], t2.path()),
        "multi-mail unborn --skip",
    );
    let log2 =
        String::from_utf8_lossy(&run_libra_command(&["log", "--format=%s|%P"], t2.path()).stdout)
            .trim()
            .to_string();
    assert_eq!(log2, "add b|", "mail #1 must become root commit");
    assert_eq!(
        fs::read_to_string(t2.path().join("b.txt")).unwrap(),
        "second\n"
    );

    // 3. Mail #0 pauses on unborn -> stage manual resolution -> `--continue` creates
    //    root commit and applies mail #1 cleanly.
    let t3 = init_unborn();
    let p3 = run_libra_command(
        &[
            "am",
            patches[0].to_str().unwrap(),
            patches[1].to_str().unwrap(),
        ],
        t3.path(),
    );
    assert!(!p3.status.success(), "mail #0 must pause");
    fs::write(t3.path().join("a.txt"), "resolved-root\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], t3.path()),
        "add a.txt",
    );
    assert_cli_success(
        &run_libra_command(&["am", "--continue"], t3.path()),
        "unborn first-mail --continue",
    );
    let log3_out = run_libra_command(&["log", "--format=%s"], t3.path());
    let log3 = String::from_utf8_lossy(&log3_out.stdout);
    assert_eq!(log3.lines().collect::<Vec<_>>(), ["add b", "modify a"]);
    assert_eq!(
        fs::read_to_string(t3.path().join("a.txt")).unwrap(),
        "resolved-root\n"
    );
    assert_eq!(
        fs::read_to_string(t3.path().join("b.txt")).unwrap(),
        "second\n"
    );
}

/// SAA-10 AC3, AC4, AC5:
/// - second-mail pause + manual user commit -> `am --abort` refuses with `LBR-REPO-003`
/// - `rev-parse ORIG_HEAD` works during paused born `am` (returns pre-am OID) and
///   suppresses all-zero `ORIG_HEAD` on paused unborn `am` (never `unknown sequence kind 'am'`)
/// - `libra gc` succeeds during paused born AND unborn `am` sessions with pending `todo` labels.
#[test]
fn saa10_am_orig_head_gc_safety_and_second_mail_user_commit_abort_refusal() {
    let source = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], source.path()),
        "source init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], source.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            source.path(),
        ),
        "email",
    );
    fs::write(source.path().join("a.txt"), "clean\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], source.path()),
        "add a",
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
    fs::write(source.path().join("c.txt"), "third\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "c.txt"], source.path()),
        "add three",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "three"], source.path()),
        "commit three",
    );
    let patches_dir = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-3",
                "-o",
                patches_dir.path().to_str().unwrap(),
                "HEAD",
            ],
            source.path(),
        ),
        "format-patch",
    );
    let mut files: Vec<_> = fs::read_dir(patches_dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    // Mutate mail #0 so mail #1 fails to apply and mail #2 stays in `sequence_state.todo`.
    let first = fs::read_to_string(&files[0])
        .unwrap()
        .replace("\n+clean\n", "\n+different\n");
    fs::write(&files[0], first).unwrap();

    // Part 1: Unborn pause on mail #1 with mail #2 in `todo`.
    let unborn = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], unborn.path()),
        "unborn init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "A U Thor"], unborn.path()),
        "name",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "user.email", "author@example.com"],
            unborn.path(),
        ),
        "email",
    );
    let paused = run_libra_command(
        &[
            "am",
            files[0].to_str().unwrap(),
            files[1].to_str().unwrap(),
            files[2].to_str().unwrap(),
        ],
        unborn.path(),
    );
    assert!(!paused.status.success(), "mail #1 must pause");

    // AC4: `ORIG_HEAD` on unborn am is absent (NOT `unknown sequence kind 'am'`).
    let orig_unborn = run_libra_command(&["rev-parse", "--verify", "ORIG_HEAD"], unborn.path());
    assert!(
        !orig_unborn.status.success(),
        "unborn am must suppress all-zero ORIG_HEAD"
    );
    let orig_err = String::from_utf8_lossy(&orig_unborn.stderr);
    assert!(
        !orig_err.contains("unknown sequence kind"),
        "ORIG_HEAD must not fail with unknown sequence kind: {orig_err}"
    );
    let cp_head = run_libra_command(
        &["rev-parse", "--verify", "CHERRY_PICK_HEAD"],
        unborn.path(),
    );
    assert!(
        !String::from_utf8_lossy(&cp_head.stderr).contains("unknown sequence kind"),
        "CHERRY_PICK_HEAD must not fail with unknown sequence kind"
    );

    // AC5: `libra gc` succeeds while unborn `am` is paused with pending `todo` mail labels.
    assert_cli_success(
        &run_libra_command(&["gc"], unborn.path()),
        "gc during paused unborn am",
    );

    // AC3 (DFP-01 AC7 Git-parity): user makes a manual commit -> `am --abort`
    // warns `Not rewinding to ORIG_HEAD`, clears the session with exit 0, and
    // preserves the user commit.
    fs::write(unborn.path().join("user.txt"), "keep me\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "user.txt"], unborn.path()),
        "add user",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "manual user commit"], unborn.path()),
        "manual commit",
    );
    let manual_tip =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], unborn.path()).stdout)
            .trim()
            .to_string();
    let aborted = run_libra_command(&["am", "--abort"], unborn.path());
    assert_cli_success(&aborted, "am --abort clears session keeping user commit");
    assert!(
        String::from_utf8_lossy(&aborted.stderr).contains("Not rewinding to ORIG_HEAD"),
        "expected Not rewinding warning: {}",
        String::from_utf8_lossy(&aborted.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], unborn.path()).stdout)
            .trim(),
        manual_tip,
        "user commit preserved"
    );

    // Part 2: Born `am` pause -> `rev-parse ORIG_HEAD` returns pre-am HEAD & `libra gc` succeeds.
    let born = source_repo_with_commits(1);
    let pre_am_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], born.path()).stdout)
            .trim()
            .to_string();
    let born_pause = run_libra_command(
        &["am", files[1].to_str().unwrap(), files[2].to_str().unwrap()],
        born.path(),
    );
    assert!(
        !born_pause.status.success(),
        "born am must pause on mail #1"
    );
    let orig_born = run_libra_command(&["rev-parse", "ORIG_HEAD"], born.path());
    assert_cli_success(&orig_born, "rev-parse ORIG_HEAD during born am");
    assert_eq!(
        String::from_utf8_lossy(&orig_born.stdout).trim(),
        pre_am_head,
        "ORIG_HEAD must equal pre-am HEAD"
    );
    assert_cli_success(
        &run_libra_command(&["gc"], born.path()),
        "gc during paused born am",
    );
    assert_cli_success(
        &run_libra_command(&["am", "--abort"], born.path()),
        "abort born am",
    );
}

#[test]
fn dfp01_am_three_way_rerere_records_reuses_and_cleans_merge_rr() {
    for use_rr_cache_dir in [false, true] {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        assert_cli_success(&run_libra_command(&["init", "--vault=false"], p), "init");
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Rerere Tester"], p),
            "name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "rerere@example.com"], p),
            "email",
        );
        if use_rr_cache_dir {
            // Native `.libra/rr-cache` enables rerere even with rerere.enabled unset (TC-0076).
            fs::create_dir_all(p.join(".libra/rr-cache")).expect("mkdir rr-cache");
        } else {
            assert_cli_success(
                &run_libra_command(&["config", "rerere.enabled", "true"], p),
                "enable rerere",
            );
        }

        fs::write(p.join("f.txt"), "line1\nline2\nline3\n").expect("write base");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();

        fs::write(p.join("f.txt"), "line1\npatch-side\nline3\n").expect("write patch side");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add patch side");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "patch change", "--no-verify"], p),
            "commit patch side",
        );
        let fp = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], p);
        assert_cli_success(&fp, "format-patch");
        let patch_dir = tempdir().expect("patch dir");
        let patch_file = patch_dir.path().join("0001-change.patch");
        fs::write(&patch_file, &fp.stdout).expect("write patch");

        // Create conflicting local history.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", &base], p),
            "reset base",
        );
        fs::write(p.join("f.txt"), "line1\nlocal-side\nline3\n").expect("write local");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add local");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "local change", "--no-verify"], p),
            "commit local",
        );
        let diverged =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
                .trim()
                .to_string();

        // 1. First `am -3` hits conflict and records preimage + MERGE_RR; `--skip` clears MERGE_RR (TC-0096 / t4151#3).
        let am1 = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
        assert!(!am1.status.success(), "first am -3 must pause on conflict");
        assert!(
            p.join(".libra/MERGE_RR").exists(),
            "MERGE_RR must be created on am -3 conflict (use_rr_cache_dir={use_rr_cache_dir})"
        );
        assert!(
            String::from_utf8_lossy(&am1.stdout).contains("Recorded preimage for 'f.txt'"),
            "expected preimage record output:\n{}",
            String::from_utf8_lossy(&am1.stdout)
        );
        assert_cli_success(&run_libra_command(&["am", "--skip"], p), "am --skip");
        assert!(
            !p.join(".libra/MERGE_RR").exists(),
            "MERGE_RR must be removed after am --skip (t4151#3 / TC-0096)"
        );

        // 2. Second `am -3` creates MERGE_RR again; `--abort` clears MERGE_RR (TC-0107 / t4151#4).
        let am2 = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
        assert!(!am2.status.success(), "second am -3 must pause on conflict");
        assert!(p.join(".libra/MERGE_RR").exists());
        assert_cli_success(&run_libra_command(&["am", "--abort"], p), "am --abort");
        assert!(
            !p.join(".libra/MERGE_RR").exists(),
            "MERGE_RR must be removed after am --abort (t4151#4 / TC-0107)"
        );

        // 3. Third `am -3`, resolve manually, and `am --continue` -> records postimage and cleans MERGE_RR.
        let am3 = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
        assert!(!am3.status.success(), "third am -3 must pause on conflict");
        assert!(p.join(".libra/MERGE_RR").exists());
        fs::write(p.join("f.txt"), "line1\nboth-resolved\nline3\n").expect("write resolution");
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage resolution");
        let cont = run_libra_command(&["am", "--continue"], p);
        assert_cli_success(&cont, "am --continue");
        assert!(
            String::from_utf8_lossy(&cont.stdout).contains("Recorded resolution for 'f.txt'"),
            "expected recorded resolution output:\n{}",
            String::from_utf8_lossy(&cont.stdout)
        );
        assert!(
            !p.join(".libra/MERGE_RR").exists(),
            "MERGE_RR must be removed after am --continue"
        );

        // 4. Replay on reset branch: `am -3` auto-resolves file using recorded rerere resolution (TC-0076 / t4150#70).
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", &diverged], p),
            "reset to diverged",
        );
        let am4 = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
        assert!(
            !am4.status.success(),
            "fourth am -3 pauses for confirmation"
        );
        assert!(
            String::from_utf8_lossy(&am4.stdout)
                .contains("Resolved 'f.txt' using a previously recorded resolution."),
            "expected rerere replay output:\n{}",
            String::from_utf8_lossy(&am4.stdout)
        );
        assert_eq!(
            fs::read_to_string(p.join("f.txt")).expect("read replayed"),
            "line1\nboth-resolved\nline3\n"
        );
        assert_cli_success(&run_libra_command(&["am", "--abort"], p), "final abort");
    }
}

#[test]
fn dfp01_am_empty_modes_allow_empty_and_empty_input_diagnostics() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let patch_dir = tempdir().expect("patch dir");

    // 1. Empty / whitespace-only input emits Git's `Patch format detection failed.` (exit 128).
    let blank_file = patch_dir.path().join("blank.patch");
    fs::write(&blank_file, "   \n\n").expect("write blank");
    let blank_out = run_libra_command(&["am", blank_file.to_str().unwrap()], p);
    assert_eq!(blank_out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&blank_out.stderr).contains("Patch format detection failed."),
        "stderr: {}",
        String::from_utf8_lossy(&blank_out.stderr)
    );

    // 2. Invalid `--empty` value emits Git's `invalid value for '--empty':`.
    let empty_mail = patch_dir.path().join("empty.patch");
    fs::write(
        &empty_mail,
        concat!(
            "From 1111111111111111111111111111111111111111 Mon Sep 17 00:00:00 2001\n",
            "From: Empty Tester <empty@example.com>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] empty commit subject\n\n",
            "Body with no diff.\n",
        ),
    )
    .expect("write empty mail");
    let bad_empty = run_libra_command(&["am", "--empty=bogus", empty_mail.to_str().unwrap()], p);
    assert!(!bad_empty.status.success());
    assert!(
        String::from_utf8_lossy(&bad_empty.stderr).contains("invalid value for '--empty': 'bogus'"),
        "stderr: {}",
        String::from_utf8_lossy(&bad_empty.stderr)
    );

    // 3. Default `--empty=stop` stops with exit 128 `Patch is empty.`, then `--allow-empty` records it.
    let head_before = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    let stop_out = run_libra_command(&["am", "--empty=stop", empty_mail.to_str().unwrap()], p);
    assert_eq!(stop_out.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&stop_out.stderr).contains("Patch is empty."),
        "stderr: {}",
        String::from_utf8_lossy(&stop_out.stderr)
    );
    let allow_out = run_libra_command(&["am", "--allow-empty"], p);
    assert_cli_success(&allow_out, "am --allow-empty");
    let head_after_allow =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
    assert_ne!(
        head_after_allow, head_before,
        "empty commit must advance HEAD"
    );

    // 4. `--empty=drop` drops patchless mail without advancing HEAD.
    let drop_out = run_libra_command(&["am", "--empty=drop", empty_mail.to_str().unwrap()], p);
    assert_cli_success(&drop_out, "am --empty=drop");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        head_after_allow,
        "--empty=drop must not create a commit"
    );

    // 5. `--empty=keep` records empty commit directly.
    let keep_out = run_libra_command(&["am", "--empty=keep", empty_mail.to_str().unwrap()], p);
    assert_cli_success(&keep_out, "am --empty=keep");
    let head_after_keep =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
    assert_ne!(
        head_after_keep, head_after_allow,
        "--empty=keep must record empty commit"
    );
}

#[test]
fn dfp01_am_abort_after_local_commit_clears_session_keeping_commits() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("f.txt"), "base\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    let patch_dir = tempdir().expect("patch dir");
    let conflict_patch = patch_dir.path().join("conflict.patch");
    fs::write(
        &conflict_patch,
        concat!(
            "From 2222222222222222222222222222222222222222 Mon Sep 17 00:00:00 2001\n",
            "From: A <a@example.com>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] conflicting patch\n\n",
            "---\n",
            "diff --git a/f.txt b/f.txt\n",
            "--- a/f.txt\n",
            "+++ b/f.txt\n",
            "@@ -1 +1 @@\n",
            "-missing-context\n",
            "+patched\n",
        ),
    )
    .expect("write patch");
    assert!(
        !run_libra_command(&["am", conflict_patch.to_str().unwrap()], p)
            .status
            .success()
    );

    // Make a local commit while am is paused (t4151#10 / TC-0108).
    fs::write(p.join("local.txt"), "keep local commit\n").expect("write local");
    assert_cli_success(&run_libra_command(&["add", "local.txt"], p), "add local");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local work", "--no-verify"], p),
        "commit local",
    );
    let local_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    let abort = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort, "am --abort after local commit");
    assert!(
        String::from_utf8_lossy(&abort.stderr).contains("Not rewinding to ORIG_HEAD"),
        "expected warning: {}",
        String::from_utf8_lossy(&abort.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        local_head,
        "local commit must remain HEAD"
    );
    assert!(
        p.join("local.txt").exists(),
        "local worktree file preserved"
    );
    let cont = run_libra_command(&["am", "--continue"], p);
    assert!(!cont.status.success());
    let (_h, report) = parse_cli_error_stderr(&cont.stderr);
    assert_eq!(report.message, "no am operation is in progress");
}

#[test]
fn dfp01_am_abort_dirty_index_preserves_staged_changes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("file-1"), "1\n").expect("write 1");
    fs::write(p.join("file-2"), "2\n").expect("write 2");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    fs::write(p.join("file-1"), "1-patched\n").expect("write 1 patched");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add 1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch 1", "--no-verify"], p),
        "commit 1",
    );
    let fp = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], p);
    assert_cli_success(&fp, "format-patch");
    let patch_dir = tempdir().expect("patch dir");
    let patch_file = patch_dir.path().join("0001.patch");
    fs::write(&patch_file, &fp.stdout).expect("write patch");

    assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
    // Stage a dirty index change on file-2 (t4151#11 / TC-0109).
    fs::write(p.join("file-2"), "2-staged-dirty\n").expect("write dirty");
    assert_cli_success(&run_libra_command(&["add", "file-2"], p), "stage dirty");

    let am = run_libra_command(&["am", patch_file.to_str().unwrap()], p);
    assert_eq!(am.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&am.stderr).contains("Dirty index: cannot apply patches"),
        "expected Dirty index diagnostic:\n{}",
        String::from_utf8_lossy(&am.stderr)
    );

    let abort = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort, "am --abort on dirty index");
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&cached, "diff --cached");
    assert_eq!(
        String::from_utf8_lossy(&cached.stdout).trim(),
        "file-2",
        "dirty staged index entry must be preserved intact"
    );
    assert_eq!(
        fs::read_to_string(p.join("file-2")).expect("read file-2"),
        "2-staged-dirty\n"
    );
}

#[test]
fn dfp03_am_abort_cleans_stray_rebase_apply_dir() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let stray = p.join(".libra/rebase-apply");
    fs::create_dir_all(&stray).expect("mkdir stray rebase-apply");
    fs::write(stray.join("next"), "1\n").expect("write stray file");

    let abort = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(
        &abort,
        "am --abort cleans stray .libra/rebase-apply (TC-0106)",
    );
    assert!(
        !stray.exists(),
        "stray .libra/rebase-apply directory must be removed"
    );
}

#[test]
fn dfp01_am_abort_fails_closed_when_rebase_apply_cannot_be_removed() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("file-1"), "1\n").expect("write 1");
    fs::write(p.join("file-2"), "2\n").expect("write 2");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    fs::write(p.join("file-1"), "1-patched\n").expect("write 1 patched");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add 1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch 1", "--no-verify"], p),
        "commit 1",
    );
    let fp = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], p);
    assert_cli_success(&fp, "format-patch");
    let patch_dir = tempdir().expect("patch dir");
    let patch_file = patch_dir.path().join("0001.patch");
    fs::write(&patch_file, &fp.stdout).expect("write patch");

    // 1. Active dirty-index `am` session with `.libra/rebase-apply` replaced by a regular file:
    // `am --abort` must propagate the cleanup error instead of reporting success.
    assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
    fs::write(p.join("file-2"), "2-staged-dirty\n").expect("write dirty");
    assert_cli_success(&run_libra_command(&["add", "file-2"], p), "stage dirty");
    let am = run_libra_command(&["am", patch_file.to_str().unwrap()], p);
    assert_eq!(am.status.code(), Some(128));

    let rebase_apply = p.join(".libra/rebase-apply");
    fs::write(&rebase_apply, "not-a-directory\n").expect("create regular file rebase-apply");

    let abort_dirty = run_libra_command(&["am", "--abort"], p);
    assert!(
        !abort_dirty.status.success(),
        "am --abort must fail closed when .libra/rebase-apply is a regular file; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&abort_dirty.stdout),
        String::from_utf8_lossy(&abort_dirty.stderr),
    );
    let dirty_err = String::from_utf8_lossy(&abort_dirty.stderr);
    assert!(
        dirty_err.contains("rebase-apply"),
        "expected rebase-apply cleanup error, got: {dirty_err}"
    );
    assert!(
        rebase_apply.exists(),
        "refused regular file .libra/rebase-apply must remain untouched"
    );
    fs::remove_file(&rebase_apply).expect("remove test file");

    // 2. Active conflicted `am` session with `.libra/rebase-apply` replaced by a symlink (Unix)
    // or regular file (non-Unix): `am --abort` must fail closed and never follow/remove it.
    assert_cli_success(&run_libra_command(&["reset", "--hard", &base], p), "reset");
    fs::write(p.join("file-1"), "1-conflicting\n").expect("write conflicting");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add conflict");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "conflict base", "--no-verify"], p),
        "commit conflict base",
    );
    let am_conflict = run_libra_command(&["am", patch_file.to_str().unwrap()], p);
    assert!(
        !am_conflict.status.success(),
        "conflicting patch must pause am"
    );

    let external_target = patch_dir.path().join("external-dir");
    fs::create_dir_all(&external_target).expect("mkdir external target");
    fs::write(external_target.join("keep.txt"), "precious\n").expect("write keep");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&external_target, &rebase_apply)
        .expect("create symlink rebase-apply");
    #[cfg(not(unix))]
    fs::write(&rebase_apply, "not-a-directory\n").expect("create regular file rebase-apply");

    let abort_normal = run_libra_command(&["am", "--abort"], p);
    assert!(
        !abort_normal.status.success(),
        "am --abort must fail closed when .libra/rebase-apply is a symlink/non-dir; stdout={:?} stderr={:?}",
        String::from_utf8_lossy(&abort_normal.stdout),
        String::from_utf8_lossy(&abort_normal.stderr),
    );
    let normal_err = String::from_utf8_lossy(&abort_normal.stderr);
    assert!(
        normal_err.contains("rebase-apply"),
        "expected rebase-apply cleanup error, got: {normal_err}"
    );
    assert_eq!(
        fs::read_to_string(external_target.join("keep.txt")).expect("keep intact"),
        "precious\n",
        "symlink target directory must never be touched"
    );
}

/// CSR2-02 AC2 (#671): Upstream `t4151-am-abort.sh` #14 (`TC-0082`), #15 (`TC-0083`),
/// and #16 (`TC-0110`) orphan-branch `checkout -f --orphan <same-name>` + `am --abort` sequences.
#[test]
fn csr2_02_t4151_orphan_am_abort_sequences() {
    use crate::command::{configure_identity_via_cli, init_repo_via_cli};
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Base commit on main.
    fs::write(p.join("file-1"), "1\n").expect("write file-1");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add file-1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );

    // Build a separate `seed-orphan` branch so we can format root patches while
    // leaving the target `orphan` branch name unborn for same-name `checkout -f --orphan orphan`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "seed-orphan"], p),
        "checkout --orphan seed-orphan",
    );
    assert_cli_success(&run_libra_command(&["rm", "-rf", "."], p), "rm -rf .");
    fs::write(p.join("otherfile-4"), "line1\norig\nline3\n").expect("write otherfile-4");
    assert_cli_success(
        &run_libra_command(&["add", "otherfile-4"], p),
        "add otherfile-4",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "orphan root", "--no-verify"], p),
        "commit orphan root",
    );
    let root_patch_out =
        run_libra_command(&["format-patch", "--root", "-1", "--stdout", "HEAD"], p);
    assert_cli_success(&root_patch_out, "format-patch --root");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back to main");

    let patch_dir = tempdir().expect("patch dir");
    let root_patch = patch_dir.path().join("0001-root.patch");
    fs::write(&root_patch, &root_patch_out.stdout).expect("write root patch");

    // Craft a second patch that conflicts with `otherfile-4` (triggers 3-way conflict under `am -3`).
    let conflict_patch = patch_dir.path().join("0002-conflict.patch");
    fs::write(
        &conflict_patch,
        concat!(
            "From 3333333333333333333333333333333333333333 Mon Sep 17 00:00:00 2001\n",
            "From: A <a@example.com>\n",
            "Date: Mon, 1 Jan 2024 00:00:00 +0000\n",
            "Subject: [PATCH] conflicting orphan update\n\n",
            "---\n",
            "diff --git a/otherfile-4 b/otherfile-4\n",
            "--- a/otherfile-4\n",
            "+++ b/otherfile-4\n",
            "@@ -1,3 +1,3 @@\n",
            " line1\n",
            "-nonexistent-line\n",
            "+patched-line\n",
            " line3\n",
        ),
    )
    .expect("write conflict patch");

    // 1. TC-0082 (`t4151#14`): create unborn `orphan`, then same-name `checkout -f --orphan orphan`,
    // `reset`, `am -3`, `am --abort`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan"], p),
        "initial checkout --orphan orphan",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "--orphan", "orphan"], p),
        "t4151#14 same-name checkout -f --orphan orphan",
    );
    assert_cli_success(&run_libra_command(&["reset"], p), "t4151#14 reset");
    let _ = fs::remove_file(p.join("file-1"));
    let _ = fs::remove_file(p.join("otherfile-4"));
    let am_t14 = run_libra_command(
        &[
            "am",
            "-3",
            root_patch.to_str().unwrap(),
            conflict_patch.to_str().unwrap(),
        ],
        p,
    );
    assert!(
        !am_t14.status.success(),
        "t4151#14 am -3 must pause on conflicting second patch"
    );
    assert!(
        p.join("otherfile-4").exists(),
        "t4151#14 root patch materialized otherfile-4 before conflict"
    );
    let abort_t14 = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort_t14, "t4151#14 am --abort on unborn branch");
    assert!(
        !p.join("otherfile-4").exists(),
        "t4151#14 am --abort must remove files added during aborted unborn am"
    );
    let ls_t14 = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls_t14, "t4151#14 ls-files");
    assert!(
        String::from_utf8_lossy(&ls_t14.stdout).trim().is_empty(),
        "t4151#14 index must be empty after abort, got: {}",
        String::from_utf8_lossy(&ls_t14.stdout)
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "HEAD"], p)
            .status
            .success(),
        "t4151#14 HEAD must remain unborn after abort"
    );
    let sym_t14 = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert_cli_success(&sym_t14, "t4151#14 symbolic-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&sym_t14.stdout).trim(),
        "refs/heads/orphan"
    );

    // 2. TC-0083 (`t4151#15`): still on unborn `orphan` -> same-name `checkout -f --orphan orphan`,
    // `am` pauses on conflict, local commit `unrelated2` created, `am --abort` keeps `unrelated2`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "--orphan", "orphan"], p),
        "t4151#15 same-name checkout -f --orphan orphan",
    );
    assert_cli_success(&run_libra_command(&["reset"], p), "t4151#15 reset");
    let am_t15 = run_libra_command(&["am", conflict_patch.to_str().unwrap()], p);
    assert!(
        !am_t15.status.success(),
        "t4151#15 am must pause on conflict"
    );
    fs::write(p.join("unrelated2"), "keep me\n").expect("write unrelated2");
    assert_cli_success(
        &run_libra_command(&["add", "unrelated2"], p),
        "add unrelated2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "unrelated2", "--no-verify"], p),
        "commit unrelated2",
    );
    let unrelated_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
            .trim()
            .to_string();
    let abort_t15 = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort_t15, "t4151#15 am --abort keeping unrelated2");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        unrelated_oid,
        "t4151#15 local commit on previously unborn branch must be preserved"
    );
    assert_eq!(
        fs::read_to_string(p.join("unrelated2")).expect("read unrelated2"),
        "keep me\n"
    );

    // 3. TC-0110 (`t4151#16`): switch to unborn `orphan2` with dirty index entry -> `am` fails
    // with dirty index, `am --abort` preserves staged entry.
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan2"], p),
        "t4151#16 checkout --orphan orphan2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "--orphan", "orphan2"], p),
        "t4151#16 same-name checkout -f --orphan orphan2",
    );
    assert_cli_success(&run_libra_command(&["reset"], p), "t4151#16 reset");
    let _ = fs::remove_file(p.join("unrelated2"));
    fs::write(p.join("staged-orphan.txt"), "staged\n").expect("write staged-orphan");
    assert_cli_success(
        &run_libra_command(&["add", "staged-orphan.txt"], p),
        "stage staged-orphan",
    );
    let am_t16 = run_libra_command(&["am", root_patch.to_str().unwrap()], p);
    assert!(
        !am_t16.status.success(),
        "t4151#16 dirty index must refuse am"
    );
    let abort_t16 = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort_t16, "t4151#16 am --abort preserves dirty index");
    let ls_t16 = run_libra_command(&["ls-files"], p);
    assert_cli_success(&ls_t16, "t4151#16 ls-files");
    assert!(
        String::from_utf8_lossy(&ls_t16.stdout).contains("staged-orphan.txt"),
        "t4151#16 staged entry must survive abort: {}",
        String::from_utf8_lossy(&ls_t16.stdout)
    );
    assert_eq!(
        fs::read_to_string(p.join("staged-orphan.txt")).expect("read staged-orphan"),
        "staged\n"
    );
}
