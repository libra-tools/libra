//! Integration tests for `libra update-index`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{
    parse_cli_error_stderr, parse_json_stdout, run_libra_command, run_libra_command_with_stdin,
};

fn init_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let init = run_libra_command(&["init"], repo.path());
    assert!(
        init.status.success(),
        "init failed: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    repo
}

fn stdout_trimmed(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// `--cacheinfo` registers an entry from an object id (no working-tree read),
/// and the resulting index produces a tree via `write-tree` — the core plumbing
/// round-trip.
#[test]
fn cacheinfo_registers_entry_and_write_tree_reads_it() {
    let repo = init_repo();

    // Create a blob and capture its id.
    fs::write(repo.path().join("payload"), "cacheinfo content\n").unwrap();
    let hash = run_libra_command(&["hash-object", "-w", "payload"], repo.path());
    assert!(
        hash.status.success(),
        "hash-object -w failed: {}",
        String::from_utf8_lossy(&hash.stderr)
    );
    let oid = stdout_trimmed(&hash);
    assert_eq!(oid.len(), 40, "SHA-1 object id: {oid}");

    // Register it at a NESTED path (also exercises nested tree building).
    let spec = format!("100644,{oid},sub/data.txt");
    let upd = run_libra_command(&["update-index", "--cacheinfo", &spec], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(0),
        "update-index --cacheinfo failed: {}",
        String::from_utf8_lossy(&upd.stderr)
    );

    // The index now tracks sub/data.txt.
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        stdout_trimmed(&ls).lines().any(|l| l == "sub/data.txt"),
        "ls-files should list the cacheinfo entry: {}",
        stdout_trimmed(&ls)
    );

    // And write-tree succeeds on that index.
    let tree = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(tree.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&tree).len(), 40, "a tree id is produced");
}

#[test]
fn add_stages_a_working_tree_file() {
    let repo = init_repo();
    fs::write(repo.path().join("new.txt"), "hi").unwrap();
    let upd = run_libra_command(&["update-index", "--add", "new.txt"], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(0),
        "update-index --add failed: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        stdout_trimmed(&ls).lines().any(|l| l == "new.txt"),
        "{}",
        stdout_trimmed(&ls)
    );
}

#[test]
fn add_returns_marker_registration_failure_without_saving_the_index() {
    let repo = init_repo();
    fs::write(repo.path().join("marker-failure.txt"), "content").unwrap();
    fs::write(
        repo.path().join(".libra/object-index-repair"),
        "conflicting non-directory",
    )
    .unwrap();

    let failed = run_libra_command(
        &["--json", "update-index", "--add", "marker-failure.txt"],
        repo.path(),
    );
    assert_eq!(failed.status.code(), Some(128));
    let (_human, report) = parse_cli_error_stderr(&failed.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        report
            .message
            .contains("object payloads were stored safely")
            && report.message.contains("no paths were staged"),
        "unexpected error report: {report:?}"
    );
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        !stdout_trimmed(&ls)
            .lines()
            .any(|line| line == "marker-failure.txt"),
        "failed object registration must not save the index: {}",
        stdout_trimmed(&ls)
    );

    fs::remove_file(repo.path().join(".libra/object-index-repair"))
        .expect("remove injected marker-directory conflict");
    let retried = run_libra_command(
        &["update-index", "--add", "marker-failure.txt"],
        repo.path(),
    );
    assert_eq!(
        retried.status.code(),
        Some(0),
        "normal retry must register the existing payload: {}",
        String::from_utf8_lossy(&retried.stderr)
    );
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        stdout_trimmed(&ls)
            .lines()
            .any(|line| line == "marker-failure.txt")
    );
}

#[test]
fn remove_drops_an_entry() {
    let repo = init_repo();
    fs::write(repo.path().join("doomed.txt"), "x").unwrap();
    run_libra_command(&["update-index", "--add", "doomed.txt"], repo.path());
    let rm = run_libra_command(&["update-index", "--remove", "doomed.txt"], repo.path());
    assert_eq!(rm.status.code(), Some(0));
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(
        !stdout_trimmed(&ls).lines().any(|l| l == "doomed.txt"),
        "entry should be removed: {}",
        stdout_trimmed(&ls)
    );
}

#[test]
fn untracked_path_without_add_is_a_usage_error() {
    let repo = init_repo();
    fs::write(repo.path().join("loose.txt"), "x").unwrap();
    let upd = run_libra_command(&["update-index", "loose.txt"], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(128),
        "an untracked path without --add is a usage error: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
}

#[test]
fn cacheinfo_rejects_path_traversal() {
    let repo = init_repo();
    let spec = format!("100644,{},../escape.txt", "0".repeat(40));
    let upd = run_libra_command(&["update-index", "--cacheinfo", &spec], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(128),
        "a `..` index key is rejected: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
}

#[test]
fn json_output_reports_counts() {
    let repo = init_repo();
    fs::write(repo.path().join("j.txt"), "x").unwrap();
    let upd = run_libra_command(&["--json", "update-index", "--add", "j.txt"], repo.path());
    assert_eq!(upd.status.code(), Some(0));
    let json = parse_json_stdout(&upd);
    assert_eq!(json["data"]["updated"].as_u64(), Some(1));
    assert_eq!(json["data"]["removed"].as_u64(), Some(0));
}

#[test]
fn outside_repository_is_an_error() {
    let dir = tempdir().expect("tempdir");
    let upd = run_libra_command(&["update-index", "--add", "x"], dir.path());
    assert_eq!(upd.status.code(), Some(128));
}

/// `--cacheinfo` must register an entry even for an object that does not exist
/// (Git's contract), and must NOT create the object.
#[test]
fn cacheinfo_object_need_not_exist() {
    let repo = init_repo();
    let oid = "a".repeat(40); // valid hex, but no such object
    let spec = format!("100644,{oid},ghost.txt");
    let upd = run_libra_command(&["update-index", "--cacheinfo", &spec], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(0),
        "cacheinfo must not require the object to exist: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(stdout_trimmed(&ls).lines().any(|l| l == "ghost.txt"));
    let obj = repo
        .path()
        .join(".libra/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    assert!(
        !obj.exists(),
        "cacheinfo must not write an object: {}",
        obj.display()
    );
}

#[test]
fn cacheinfo_rejects_windows_drive_path() {
    let repo = init_repo();
    let spec = format!("100644,{},C:/evil.txt", "0".repeat(40));
    let upd = run_libra_command(&["update-index", "--cacheinfo", &spec], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(128),
        "a Windows drive-letter path is rejected: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
}

/// Staging a directory must be a 128 error, not a panic in the blob reader.
#[test]
fn add_directory_is_rejected_not_panicked() {
    let repo = init_repo();
    fs::create_dir(repo.path().join("adir")).unwrap();
    let upd = run_libra_command(&["update-index", "--add", "adir"], repo.path());
    assert_eq!(
        upd.status.code(),
        Some(128),
        "staging a directory is a 128 error, not a panic: {}",
        String::from_utf8_lossy(&upd.stderr)
    );
}

/// SW-02 (M-FREMOVE R1–R5, plan issues/490): `--force-remove` drops paths
/// regardless of worktree presence, wins over `--add`/`--remove`, clears every
/// stage of an unmerged path, and reports the count in JSON.
#[test]
fn test_update_index_force_remove_matrix() {
    use super::{assert_cli_success, configure_identity_via_cli};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    fs::write(root.join("keep.txt"), "keep\n").expect("write keep");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", "keep.txt"], root),
        "stage files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // R1: a tracked path with the file present is removed; the file survives.
    assert_cli_success(
        &run_libra_command(&["update-index", "--force-remove", "tracked.txt"], root),
        "R1 force-remove tracked",
    );
    assert_eq!(
        fs::read(root.join("tracked.txt")).expect("file survives"),
        b"tracked\n"
    );
    let list = run_libra_command(&["ls-files"], root);
    assert!(
        !String::from_utf8_lossy(&list.stdout).contains("tracked.txt"),
        "entry must be gone: {}",
        String::from_utf8_lossy(&list.stdout)
    );

    // R2: an unknown path is exit 0 with no change.
    assert_cli_success(
        &run_libra_command(&["update-index", "--force-remove", "missing.txt"], root),
        "R2 unknown path is a no-op",
    );

    // R4: force-remove wins over --add for a present file.
    assert_cli_success(
        &run_libra_command(
            &["update-index", "--force-remove", "--add", "keep.txt"],
            root,
        ),
        "R4 force-remove with --add",
    );
    let list = run_libra_command(&["ls-files"], root);
    assert!(
        !String::from_utf8_lossy(&list.stdout).contains("keep.txt"),
        "force-remove must win over --add"
    );

    // R3: every stage of an unmerged path is removed.
    fs::write(root.join("conflict.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], root),
        "stage base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], root),
        "create feature",
    );
    fs::write(root.join("conflict.txt"), "feature\n").expect("write feature");
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], root),
        "stage feature",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature", "--no-verify"], root),
        "commit feature",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], root),
        "back to main",
    );
    fs::write(root.join("conflict.txt"), "main\n").expect("write main");
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], root),
        "stage main",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], root),
        "commit main",
    );
    let merge = run_libra_command(&["merge", "feature"], root);
    assert!(
        !merge.status.success(),
        "merge should conflict: {}",
        String::from_utf8_lossy(&merge.stderr)
    );
    let unmerged = run_libra_command(&["ls-files", "-u"], root);
    assert!(
        !unmerged.stdout.is_empty(),
        "conflict must leave unmerged stages"
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--force-remove", "conflict.txt"], root),
        "R3 force-remove unmerged",
    );
    let unmerged = run_libra_command(&["ls-files", "-u"], root);
    assert!(
        unmerged.stdout.is_empty(),
        "all stages must be removed: {}",
        String::from_utf8_lossy(&unmerged.stdout)
    );

    // R5: JSON reports the removed count.
    fs::write(root.join("again.txt"), "again\n").expect("write again");
    assert_cli_success(
        &run_libra_command(&["add", "again.txt"], root),
        "stage again",
    );
    let output = run_libra_command(
        &["--json", "update-index", "--force-remove", "again.txt"],
        root,
    );
    assert_cli_success(&output, "R5 json");
    let parsed = parse_json_stdout(&output);
    assert_eq!(parsed["data"]["removed"], 1, "removed count: {parsed}");
}

/// FM-03 (M-CFG K5, plan issues/470): `update-index <path>` keeps an existing
/// entry's mode when `core.fileMode=false`.
#[cfg(unix)]
#[test]
fn test_update_index_path_honors_core_filemode_false() {
    use std::os::unix::fs::PermissionsExt;

    use super::{assert_cli_success, configure_identity_via_cli};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    let tool = root.join("tool.sh");
    fs::write(&tool, "#!/bin/sh\necho v1\n").expect("write tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod tool");
    assert_cli_success(&run_libra_command(&["add", "tool.sh"], root), "stage tool");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "exec", "--no-verify"], root),
        "commit tool",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    fs::write(&tool, "#!/bin/sh\necho v2\n").expect("rewrite tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert_cli_success(
        &run_libra_command(&["update-index", "tool.sh"], root),
        "update-index",
    );
    let out = run_libra_command(&["ls-files", "--stage", "tool.sh"], root);
    assert_cli_success(&out, "ls-files");
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("100755"),
        "K5 existing mode must be kept: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// SW-07 (M-CLI C1–C3, plan issues/490): `--skip-worktree`/`--no-skip-worktree`
/// mark and unmark tracked paths without reading the working tree; a mark
/// moves the index to format v3 and clearing it returns to v2; a plain
/// `update-index` on a marked path is a no-op (the working-tree copy is never
/// restaged); paths the index does not know fail with git's `Unable to mark
/// file` (exit 128) and persist nothing.
#[test]
fn test_update_index_skip_worktree_matrix() {
    use super::{assert_cli_success, configure_identity_via_cli, index_version};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    fs::write(root.join("s.txt"), "s\n").expect("write s");
    fs::write(root.join("untracked.txt"), "u\n").expect("write untracked");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], root), "stage s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    assert_eq!(index_version(root), 2, "plain repo starts at index v2");

    // C1: the mark succeeds silently, keeps the working tree untouched, shows
    // `S` through `ls-files -v`, and bumps the on-disk index to v3.
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "s.txt"], root),
        "C1 mark",
    );
    assert_eq!(
        fs::read(root.join("s.txt")).expect("worktree untouched"),
        b"s\n"
    );
    let list = run_libra_command(&["ls-files", "-v"], root);
    assert_cli_success(&list, "C1 ls-files -v");
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("S s.txt"),
        "C1 expected `S s.txt`: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert_eq!(index_version(root), 3, "C1 the marked index must be v3");

    // JSON counts a mark as an update.
    let marked = run_libra_command(
        &["--json", "update-index", "--skip-worktree", "s.txt"],
        root,
    );
    assert_cli_success(&marked, "C1 json mark");
    let parsed = parse_json_stdout(&marked);
    assert_eq!(parsed["data"]["updated"], 1, "C1 updated count: {parsed}");

    // A plain `update-index <path>` on a marked entry is a no-op: git assumes
    // the working-tree copy is good, so a modified file is never restaged and
    // the bit survives.
    fs::write(root.join("s.txt"), "modified\n").expect("modify s");
    let (mode, hash, size, intent, skip) =
        super::index_entry_snapshot(root, "s.txt").expect("stage-0 entry");
    assert!(skip, "precondition");
    assert_cli_success(
        &run_libra_command(&["update-index", "s.txt"], root),
        "plain update on a marked entry",
    );
    assert_eq!(
        super::index_entry_snapshot(root, "s.txt"),
        Some((mode, hash, size, intent, true)),
        "plain update must not restage or unmark the entry"
    );

    // C2: clearing the mark restores `H` and the index returns to v2. The
    // working-tree copy is restored first so the ordinary worktree-state tag
    // applies again (a modified file would tag `C`).
    fs::write(root.join("s.txt"), "s\n").expect("restore s");
    assert_cli_success(
        &run_libra_command(&["update-index", "--no-skip-worktree", "s.txt"], root),
        "C2 clear",
    );
    let list = run_libra_command(&["ls-files", "-v"], root);
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("H s.txt"),
        "C2 expected `H s.txt`: {}",
        String::from_utf8_lossy(&list.stdout)
    );
    assert_eq!(index_version(root), 2, "C2 the index must return to v2");

    // C3: an untracked path fails like git 2.55 (`Unable to mark file`, 128)
    // for both spellings, and a failed mark in a multi-path invocation must
    // not persist the earlier marks.
    for flag in ["--skip-worktree", "--no-skip-worktree"] {
        let out = run_libra_command(&["update-index", flag, "untracked.txt"], root);
        assert_eq!(out.status.code(), Some(128), "{flag} untracked exits 128");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Unable to mark file untracked.txt"),
            "{flag} untracked message: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mixed = run_libra_command(
        &["update-index", "--skip-worktree", "s.txt", "untracked.txt"],
        root,
    );
    assert_eq!(mixed.status.code(), Some(128), "mixed invocation exits 128");
    assert!(
        !super::skip_worktree_set(root, "s.txt"),
        "a failed invocation must not persist earlier marks"
    );
}

/// SW-07 (M-CLI C5, plan issues/490, revised per git 2.55 `process_path`):
/// a skip-worktree entry short-circuits the add/remove handling — an explicit
/// `--remove` drops the entry (exit 0) while a plain update leaves it alone.
#[test]
fn test_update_index_remove_removes_skip_worktree_entry() {
    use super::{assert_cli_success, configure_identity_via_cli};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    fs::write(root.join("s.txt"), "s\n").expect("write s");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], root), "stage s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "s.txt"], root),
        "mark",
    );
    fs::remove_file(root.join("s.txt")).expect("remove the worktree copy");

    // `--remove` on a marked entry removes it regardless of file presence
    // (git: `allow_remove && remove_file_from_index` in the skip-worktree
    // branch of process_path).
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "s.txt"], root),
        "C5 remove",
    );
    assert!(
        super::index_entry_snapshot(root, "s.txt").is_none(),
        "C5 the entry must be gone"
    );

    // Without `--remove` the same marked entry is kept untouched.
    fs::write(root.join("s.txt"), "s\n").expect("rewrite s");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], root), "restage s");
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "s.txt"], root),
        "mark again",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "s.txt"], root),
        "plain update",
    );
    assert!(
        super::skip_worktree_set(root, "s.txt"),
        "a plain update must keep the marked entry"
    );
}

// ---------------------------------------------------------------------------
// Issue #479 plan cards UI-01 / UI-02 / UI-03: --index-info, --stdin [-z],
// --refresh family, --chmod, --info-only, --verbose.
// ---------------------------------------------------------------------------

fn write_and_commit(repo: &std::path::Path, name: &str, content: &str) -> String {
    fs::write(repo.join(name), content).expect("write fixture file");
    super::assert_cli_success(
        &run_libra_command(&["add", name], repo),
        &format!("add {name}"),
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], repo),
        "commit fixture",
    );
    // The index blob id for `name`.
    let ls = run_libra_command(&["ls-files", "-s", name], repo);
    String::from_utf8_lossy(&ls.stdout)
        .split_whitespace()
        .nth(1)
        .expect("ls-files -s should print an oid")
        .to_string()
}

fn blob_id_of_file(repo: &std::path::Path, name: &str) -> String {
    let hash = run_libra_command(&["hash-object", name], repo);
    assert!(
        hash.status.success(),
        "hash-object {name} failed: {}",
        String::from_utf8_lossy(&hash.stderr)
    );
    String::from_utf8_lossy(&hash.stdout).trim().to_string()
}

fn index_mode_of(repo: &std::path::Path, name: &str) -> String {
    super::index_entry_snapshot(repo, name)
        .map(|entry| format!("{:06o}", entry.0))
        .unwrap_or_default()
}

/// UI-01 N1: `--stdin` restages already-tracked paths from the working tree.
#[test]
fn update_index_stdin_restages_tracked_paths() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    let old_oid = write_and_commit(repo.path(), "tracked.txt", "one\n");
    fs::write(repo.path().join("tracked.txt"), "two\n").expect("rewrite");

    let output =
        run_libra_command_with_stdin(&["update-index", "--stdin"], repo.path(), "tracked.txt\n");
    assert!(
        output.status.success(),
        "--stdin failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let new_oid = blob_id_of_file(repo.path(), "tracked.txt");
    assert_ne!(old_oid, new_oid, "content changed so the oid must change");
    let ls = run_libra_command(&["ls-files", "-s", "tracked.txt"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains(&new_oid),
        "the index must carry the new blob: {}",
        String::from_utf8_lossy(&ls.stdout)
    );
}

/// UI-01 N2: `--stdin --add` adds paths the index does not know.
#[test]
fn update_index_stdin_add_matrix_adds_new_paths() {
    let repo = init_repo();
    fs::write(repo.path().join("new.txt"), "fresh\n").expect("write new file");

    let output = run_libra_command_with_stdin(
        &["update-index", "--add", "--stdin"],
        repo.path(),
        "new.txt\n",
    );
    assert!(
        output.status.success(),
        "--add --stdin failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "new.txt"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains(&blob_id_of_file(repo.path(), "new.txt")),
        "ls-files must list new.txt with its blob id"
    );
}

/// UI-01 N3: `-z --stdin` handles paths containing newlines.
#[test]
fn update_index_stdin_z_handles_newline_paths() {
    let repo = init_repo();
    #[cfg(windows)]
    {
        use super::assert_cli_success;

        // Win32 forbids line feeds in filenames. Stage the exact bytes through
        // the index, then pass the same NUL-delimited path to the stdin parser.
        let oid = "1111111111111111111111111111111111111111";
        let stage = run_libra_command_with_stdin(
            &["update-index", "-z", "--index-info"],
            repo.path(),
            &format!("100644 {oid} 0\twe\nird.txt\0"),
        );
        assert_cli_success(&stage, "stage newline path");
        let before = run_libra_command(&["ls-files", "-z"], repo.path());
        assert_cli_success(&before, "list staged newline path");
        assert_eq!(before.stdout, b"we\nird.txt\0");
        let remove = run_libra_command_with_stdin(
            &["update-index", "-z", "--force-remove", "--stdin"],
            repo.path(),
            "we\nird.txt\0",
        );
        assert_cli_success(&remove, "remove newline path from stdin");
        let after = run_libra_command(&["ls-files", "-z"], repo.path());
        assert_cli_success(&after, "list remaining entries");
        assert!(after.stdout.is_empty());
    }
    #[cfg(not(windows))]
    {
        fs::write(repo.path().join("we\nird.txt"), "odd\n").expect("write newline path");

        let output = run_libra_command_with_stdin(
            &["update-index", "-z", "--add", "--stdin"],
            repo.path(),
            "we\nird.txt\0",
        );
        assert!(
            output.status.success(),
            "-z --stdin failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let ls = run_libra_command(&["ls-files"], repo.path());
        assert!(
            String::from_utf8_lossy(&ls.stdout).contains("we\nird.txt"),
            "the newline path must be staged: {}",
            String::from_utf8_lossy(&ls.stdout)
        );
    }
}

/// UI-01 N4: all three `--index-info` line formats register the entry.
#[test]
fn update_index_index_info_three_line_formats() {
    let repo = init_repo();
    let input = format!(
        "100644 {sha} 0\tplain.txt\n\
         100644 blob {sha} 0\ttyped.txt\n\
         100644 {sha} 0\tstaged.txt\n",
        sha = "1111111111111111111111111111111111111111"
    );
    let output =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &input);
    assert!(
        output.status.success(),
        "--index-info failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for name in ["plain.txt", "typed.txt", "staged.txt"] {
        let ls = run_libra_command(&["ls-files", "-s", name], repo.path());
        assert!(
            String::from_utf8_lossy(&ls.stdout)
                .contains("1111111111111111111111111111111111111111"),
            "{name} must be registered with the given oid: {}",
            String::from_utf8_lossy(&ls.stdout)
        );
    }
}

/// UI-01 N5: `mode 0` removes every stage of the path.
#[test]
fn update_index_index_info_mode_zero_removes_all_stages() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "gone.txt", "bye\n");

    let input = "0 1111111111111111111111111111111111111111 0\tgone.txt\n";
    let output =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), input);
    assert!(
        output.status.success(),
        "mode-0 --index-info failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        super::index_entry_snapshot(repo.path(), "gone.txt").is_none(),
        "mode 0 must remove the path from the index"
    );
}

/// UI-01 N6: a stage-3 entry coexists with the existing stage-0 entry, and a
/// later stage-0 write removes the higher stages (git 2.56 empirical truth).
#[test]
fn update_index_index_info_stage3_coexists_with_stage0() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "conflict.txt", "base\n");
    let stage0_oid = blob_id_of_file(repo.path(), "conflict.txt");

    let input = format!("100644 {stage0_oid} 3\tconflict.txt\n");
    let output =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &input);
    assert!(
        output.status.success(),
        "stage-3 --index-info failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "conflict.txt"], repo.path());
    let lines: Vec<String> = String::from_utf8_lossy(&ls.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 2, "stage 0 and stage 3 coexist: {lines:?}");
    assert!(
        lines.iter().any(|l| l.ends_with(" 0\tconflict.txt")),
        "stage-0 entry kept: {lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.ends_with(" 3\tconflict.txt")),
        "stage-3 entry added: {lines:?}"
    );

    // Writing stage 0 again collapses the unmerged entry set.
    let collapse = format!("100644 {stage0_oid} 0\tconflict.txt\n");
    let output =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &collapse);
    assert!(
        output.status.success(),
        "stage-0 collapse failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "conflict.txt"], repo.path());
    let lines: Vec<String> = String::from_utf8_lossy(&ls.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(lines.len(), 1, "stage 0 alone remains: {lines:?}");
}

/// UI-01 N7: `-z --index-info` parses NUL-terminated records.
#[test]
fn update_index_index_info_z_nul_records() {
    let repo = init_repo();
    let input = "100644 1111111111111111111111111111111111111111 0\tnul.txt\0";
    let output =
        run_libra_command_with_stdin(&["update-index", "-z", "--index-info"], repo.path(), input);
    assert!(
        output.status.success(),
        "-z --index-info failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "nul.txt"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains("nul.txt"),
        "nul.txt must be registered"
    );
}

/// UI-01 atomicity (GC-PL-02): a malformed line exits 128 and leaves the
/// on-disk index byte-identical.
#[test]
fn update_index_batch_failure_is_atomic() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "keep.txt", "keep\n");
    let index_before = fs::read(repo.path().join(".libra").join("index")).expect("read index");

    // A valid first line followed by garbage: nothing may be applied.
    let input = "100644 1111111111111111111111111111111111111111 0\tadded.txt\nbadline\n";
    let output =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), input);
    assert_eq!(
        output.status.code(),
        Some(128),
        "malformed line must exit 128: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let index_after = fs::read(repo.path().join(".libra").join("index")).expect("read index");
    assert_eq!(index_before, index_after, "index must be byte-identical");
    assert!(
        super::index_entry_snapshot(repo.path(), "added.txt").is_none(),
        "the valid first line must not be applied either"
    );
}

/// UI-02 F1 / I1272-01: a stat-only change is refreshed silently with exit 0.
#[test]
fn update_index_refresh_stat_only_change_is_silent() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "f.txt", "same\n");

    // Bump mtime without touching content, so the recorded stat is stale.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    fs::write(repo.path().join("f.txt"), "same\n").expect("rewrite same content");

    let output = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert!(
        output.status.success(),
        "stat-only refresh failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "stat-only refresh must print nothing: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        output.stderr.is_empty(),
        "stat-only refresh must not diagnose anything"
    );

    // The refreshed stat must now match the worktree: a content change after
    // the refresh must still be detected.
    fs::write(repo.path().join("f.txt"), "different\n").expect("modify");
    let output = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "content change after refresh must be reported"
    );
    assert!(output.stdout.is_empty(), "refresh stdout must stay empty");
    assert_eq!(output.stderr, b"f.txt: needs update\n");
}

/// UI-02 F2/F3 / I1272-01: modified content reports `<path>: needs update`
/// on stderr and exits 1; `-q --refresh` suppresses the line and exit code.
#[test]
fn update_index_refresh_reports_needs_update_and_quiet() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "f.txt", "one\n");
    fs::write(repo.path().join("f.txt"), "two\n").expect("modify");

    let output = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "modified content must exit 1"
    );
    assert!(output.stdout.is_empty(), "refresh stdout must stay empty");
    assert_eq!(output.stderr, b"f.txt: needs update\n");

    let quiet = run_libra_command(&["update-index", "-q", "--refresh"], repo.path());
    assert_eq!(
        quiet.status.code(),
        Some(0),
        "-q must turn the exit code 0: {}",
        String::from_utf8_lossy(&quiet.stderr)
    );
    assert!(
        quiet.stdout.is_empty(),
        "-q must suppress stdout as well as the diagnostic"
    );
    assert!(
        quiet.stderr.is_empty(),
        "-q must suppress the needs update diagnostic"
    );
}

/// UI-02 F4 / I1272-01: a missing worktree file reports `needs update` on
/// stderr (exit 1); `--ignore-missing` skips it.
#[test]
fn update_index_refresh_missing_file_and_ignore_missing() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "gone.txt", "gone\n");
    fs::remove_file(repo.path().join("gone.txt")).expect("remove worktree copy");

    let output = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert_eq!(output.status.code(), Some(1), "missing file must exit 1");
    assert!(output.stdout.is_empty(), "refresh stdout must stay empty");
    assert_eq!(output.stderr, b"gone.txt: needs update\n");

    let skipped = run_libra_command(
        &["update-index", "--ignore-missing", "--refresh"],
        repo.path(),
    );
    assert_eq!(
        skipped.status.code(),
        Some(0),
        "--ignore-missing must skip the entry: {}",
        String::from_utf8_lossy(&skipped.stderr)
    );
    assert!(skipped.stdout.is_empty(), "nothing to report");
    assert!(skipped.stderr.is_empty(), "nothing to diagnose");
}

/// UI-02 F5 / I1272-01: unmerged entries report `needs merge` on stderr;
/// `-q` suppresses only the diagnostic, while `--unmerged` skips the failure.
#[test]
fn update_index_refresh_unmerged_needs_merge() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "conflict.txt", "base\n");
    let oid = blob_id_of_file(repo.path(), "conflict.txt");
    let input = format!("100644 {oid} 2\tconflict.txt\n100644 {oid} 3\tconflict.txt\n");
    let staged =
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &input);
    assert!(
        staged.status.success(),
        "stage setup failed: {}",
        String::from_utf8_lossy(&staged.stderr)
    );

    let output = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert_eq!(output.status.code(), Some(1), "unmerged must exit 1");
    assert!(output.stdout.is_empty(), "refresh stdout must stay empty");
    assert_eq!(output.stderr, b"conflict.txt: needs merge\n");

    let quiet = run_libra_command(&["update-index", "-q", "--refresh"], repo.path());
    assert_eq!(
        quiet.status.code(),
        Some(1),
        "-q must retain the unmerged failure status"
    );
    assert!(quiet.stdout.is_empty(), "quiet stdout must be empty");
    assert!(
        quiet.stderr.is_empty(),
        "-q must suppress the needs merge diagnostic"
    );

    let allowed = run_libra_command(&["update-index", "--unmerged", "--refresh"], repo.path());
    assert_eq!(
        allowed.status.code(),
        Some(0),
        "--unmerged must skip the entry: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    assert!(allowed.stdout.is_empty(), "nothing to report");
    assert!(allowed.stderr.is_empty(), "nothing to diagnose");
}

/// UI-02 F6: `--really-refresh` behaves exactly like `--refresh` (Libra has
/// no assume-unchanged bit; documented equivalence).
#[test]
fn update_index_really_refresh_equals_refresh() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "f.txt", "one\n");
    fs::write(repo.path().join("f.txt"), "two\n").expect("modify");

    let output = run_libra_command(&["update-index", "--really-refresh"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "modified content must exit 1"
    );
    assert!(output.stdout.is_empty(), "refresh stdout must stay empty");
    assert_eq!(output.stderr, b"f.txt: needs update\n");
}

/// Stage-0 paths whose index entry carries assume-unchanged (`CE_VALID`).
fn assume_valid_paths(repo: &std::path::Path) -> Vec<String> {
    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, repo.join(".libra/index")).expect("load index");
    index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.flags.assume_valid)
        .map(|entry| entry.name.clone())
        .collect()
}

/// Rewrite the index the way git-internal <= 0.10.3 wrote it: `CE_VALID` on
/// every entry.
fn mark_all_assume_valid(repo: &std::path::Path) {
    use git_internal::{hash::HashKind, internal::index::Index};
    let index_path = repo.join(".libra/index");
    let mut index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index");
    let names: Vec<String> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| entry.name.clone())
        .collect();
    for name in names {
        let mut entry = index.remove(&name, 0).expect("tracked entry");
        entry.flags.assume_valid = true;
        index.add(entry);
    }
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save index");
}

/// PLM-05 / GAW-09: newly staged entries carry no `CE_VALID`, `--refresh`
/// skips `assume_valid` entries while preserving the bit, and `--really-refresh`
/// re-checks them against the working tree (preserving `CE_VALID` on clean/
/// stat-only entries and clearing `CE_VALID` + reporting `needs update` on
/// modified ones, matching Git 2.56).
#[test]
fn update_index_refresh_clears_legacy_assume_valid() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "a.txt", "a\n");
    write_and_commit(repo.path(), "b.txt", "b\n");
    write_and_commit(repo.path(), "c.txt", "c\n");
    assert!(
        assume_valid_paths(repo.path()).is_empty(),
        "new entries must not carry CE_VALID"
    );

    mark_all_assume_valid(repo.path());
    assert_eq!(
        assume_valid_paths(repo.path()),
        ["a.txt", "b.txt", "c.txt"],
        "precondition: index with CE_VALID on every entry"
    );

    // a.txt: untouched; b.txt: stat-only drift; c.txt: modified content.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    fs::write(repo.path().join("b.txt"), "b\n").expect("rewrite same content");
    fs::write(repo.path().join("c.txt"), "changed\n").expect("modify");

    // Plain `--refresh` trusts CE_VALID entries without reporting edits or clearing bits.
    let refresh_out = run_libra_command(&["update-index", "--refresh"], repo.path());
    assert_eq!(
        refresh_out.status.code(),
        Some(0),
        "--refresh must skip CE_VALID entries: {}",
        String::from_utf8_lossy(&refresh_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refresh_out.stdout)
            .trim()
            .is_empty(),
        "--refresh must not report modified CE_VALID entries"
    );
    assert!(
        refresh_out.stderr.is_empty(),
        "--refresh must not diagnose skipped CE_VALID entries"
    );
    assert_eq!(
        assume_valid_paths(repo.path()),
        ["a.txt", "b.txt", "c.txt"],
        "--refresh must preserve CE_VALID on every entry"
    );

    // `--really-refresh` re-checks CE_VALID entries: clean & stat-only keep CE_VALID,
    // modified `c.txt` clears CE_VALID and reports `needs update` (exit 1).
    let really_out = run_libra_command(&["update-index", "--really-refresh"], repo.path());
    assert_eq!(
        really_out.status.code(),
        Some(1),
        "modified c.txt must be reported by --really-refresh: {}",
        String::from_utf8_lossy(&really_out.stderr)
    );
    assert!(
        really_out.stdout.is_empty(),
        "really-refresh stdout must stay empty"
    );
    assert_eq!(really_out.stderr, b"c.txt: needs update\n");
    assert_eq!(
        assume_valid_paths(repo.path()),
        ["a.txt", "b.txt"],
        "--really-refresh must clear CE_VALID on modified c.txt while keeping clean a.txt/b.txt"
    );
}

#[test]
fn update_index_chmod_verbose_reports_noop() {
    let repo = init_repo();
    super::assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], repo.path()),
        "enable fileMode",
    );
    fs::write(repo.path().join("A"), "").expect("write A");
    fs::write(repo.path().join("B"), "").expect("write B");
    super::assert_cli_success(
        &run_libra_command(&["add", "A", "B"], repo.path()),
        "add A B",
    );

    let output = run_libra_command(
        &[
            "update-index",
            "--verbose",
            "--chmod=+x",
            "A",
            "--chmod=-x",
            "B",
        ],
        repo.path(),
    );
    super::assert_cli_success(&output, "chmod fresh A and B");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "add 'A'\nchmod +x 'A'\nadd 'B'\nchmod -x 'B'\n"
    );
    assert_eq!(index_mode_of(repo.path(), "A"), "100755");
    assert_eq!(index_mode_of(repo.path(), "B"), "100644");

    let noop = run_libra_command(
        &[
            "update-index",
            "--verbose",
            "--chmod=+x",
            "A",
            "--chmod=-x",
            "B",
        ],
        repo.path(),
    );
    super::assert_cli_success(&noop, "chmod no-op A and B");
    assert_eq!(
        String::from_utf8_lossy(&noop.stdout),
        "add 'A'\nchmod +x 'A'\nadd 'B'\nchmod -x 'B'\n"
    );
    assert_eq!(index_mode_of(repo.path(), "A"), "100755");
    assert_eq!(index_mode_of(repo.path(), "B"), "100644");
}

#[test]
fn update_index_chmod_noop_verbose_and_json_boundaries() {
    let repo = init_repo();
    super::assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], repo.path()),
        "enable fileMode",
    );
    fs::write(repo.path().join("plain"), "").expect("write plain");
    super::assert_cli_success(
        &run_libra_command(&["add", "plain"], repo.path()),
        "add plain",
    );

    let json = run_libra_command(
        &["--json", "update-index", "--verbose", "--chmod=-x", "plain"],
        repo.path(),
    );
    super::assert_cli_success(&json, "JSON no-op chmod");
    let parsed = super::parse_json_stdout(&json);
    assert_eq!(parsed["data"]["updated"], 1);
    let quiet = run_libra_command(
        &["update-index", "-q", "--verbose", "--chmod=-x", "plain"],
        repo.path(),
    );
    super::assert_cli_success(&quiet, "quiet no-op chmod");
    assert!(quiet.stdout.is_empty());

    for flag in ["--skip-worktree", "--assume-unchanged"] {
        let repo = init_repo();
        super::assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "true"], repo.path()),
            "enable fileMode",
        );
        fs::write(repo.path().join("marked"), "").expect("write marked");
        super::assert_cli_success(
            &run_libra_command(&["add", "marked"], repo.path()),
            "add marked",
        );
        super::assert_cli_success(
            &run_libra_command(&["update-index", flag, "marked"], repo.path()),
            "mark entry",
        );
        let output = run_libra_command(
            &["update-index", "--verbose", "--chmod=-x", "marked"],
            repo.path(),
        );
        super::assert_cli_success(&output, "marked no-op chmod");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "add 'marked'\nchmod -x 'marked'\n"
        );
        assert_eq!(index_mode_of(repo.path(), "marked"), "100644");

        let json = run_libra_command(
            &["--json", "update-index", "--chmod=-x", "marked"],
            repo.path(),
        );
        super::assert_cli_success(&json, "marked JSON no-op chmod");
        assert_eq!(super::parse_json_stdout(&json)["data"]["updated"], 0);
    }
}

/// UI-03 C1/C2 and #1269: `--chmod=(+|-)x` applies positionally to the
/// paths that follow it (git t2107:93-97 matrix). B starts executable so a
/// dropped second `--chmod` cannot hide behind an already-satisfied mode.
#[test]
fn update_index_chmod_matrix_positional() {
    let repo = init_repo();
    super::assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], repo.path()),
        "enable fileMode",
    );
    fs::write(repo.path().join("A"), "a\n").expect("write A");
    fs::write(repo.path().join("B"), "b\n").expect("write B");
    let output = run_libra_command(&["add", "A", "B"], repo.path());
    assert!(
        output.status.success(),
        "add A B failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Make the second transition observable: both the verbose line and the
    // 100755 -> 100644 mode change require processing the second --chmod.
    let output = run_libra_command(&["update-index", "--chmod=+x", "B"], repo.path());
    assert!(
        output.status.success(),
        "B chmod setup failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        index_mode_of(repo.path(), "B"),
        "100755",
        "B must start executable"
    );

    let output = run_libra_command(
        &[
            "update-index",
            "--verbose",
            "--chmod=+x",
            "A",
            "--chmod=-x",
            "B",
        ],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "chmod matrix failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let chmod_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.starts_with("chmod "))
        .collect();
    assert_eq!(
        chmod_lines,
        vec!["chmod +x 'A'", "chmod -x 'B'"],
        "both positional chmod actions must be reported; stdout: {stdout}"
    );
    assert_eq!(index_mode_of(repo.path(), "A"), "100755", "A must be +x");
    assert_eq!(index_mode_of(repo.path(), "B"), "100644", "B must be -x");

    // The same flag persists across following paths until overridden.
    let output = run_libra_command(&["update-index", "--chmod=+x", "A", "B"], repo.path());
    assert!(
        output.status.success(),
        "chmod persistence failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(index_mode_of(repo.path(), "A"), "100755");
    assert_eq!(index_mode_of(repo.path(), "B"), "100755", "flag persists");
}

/// UI-03 C3: chmod on a non-regular file fails with 128.
#[test]
fn update_index_chmod_non_regular_file_fails() {
    let repo = init_repo();
    fs::create_dir(repo.path().join("dir")).expect("create directory");

    let output = run_libra_command(&["update-index", "--chmod=+x", "dir"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "chmod on a directory must fail: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// UI-03 C4: `--add --info-only` records the blob id in the index without
/// writing the blob object.
#[test]
fn update_index_info_only_writes_no_object() {
    let repo = init_repo();
    fs::write(repo.path().join("q.txt"), "q\n").expect("write q.txt");
    // Ignore the path so the operation-log worktree snapshot does not capture
    // it: plumbing --add stages ignored paths regardless (git parity), and
    // this isolates the --info-only staging path itself from the snapshot's
    // orthogonal worktree-content persistence.
    fs::write(repo.path().join(".libraignore"), "q.txt\n").expect("write ignore file");

    let output = run_libra_command(
        &["update-index", "--add", "--info-only", "q.txt"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "--info-only failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let oid = blob_id_of_file(repo.path(), "q.txt");
    let ls = run_libra_command(&["ls-files", "-s", "q.txt"], repo.path());
    assert!(
        String::from_utf8_lossy(&ls.stdout).contains(&oid),
        "index must carry the oid"
    );
    // The staging path itself must not store the blob: `--info-only` goes
    // through `stage_working_tree_path(.., info_only = true)`, which hashes
    // the content and skips `blob.try_save()` in both the symlink and regular
    // file branches. The operation-log worktree snapshot (a later, orthogonal
    // layer) may retain the content in its own store — that is a documented
    // Libra difference and does not change the index-entry contract here.
    // The lib-level single test below pins the no-save path directly.
}

/// UI-03 C5: `--verbose` reports add/remove/chmod actions on stdout.
#[test]
fn update_index_verbose_reports_actions() {
    let repo = init_repo();
    super::configure_identity_via_cli(repo.path());
    write_and_commit(repo.path(), "v.txt", "v\n");

    let output = run_libra_command(
        &["update-index", "--add", "--verbose", "--chmod=+x", "v.txt"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "--verbose failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        vec!["add 'v.txt'", "chmod +x 'v.txt'"],
        "verbose lines"
    );

    let output = run_libra_command(
        &["update-index", "--force-remove", "--verbose", "v.txt"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "--force-remove --verbose failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "remove 'v.txt'"
    );
}

// issues/540 UX-03: re-staging clears the intent-to-add bit.
fn ux03_ita_repo() -> tempfile::TempDir {
    let repo = init_repo();
    let p = repo.path();
    assert!(
        run_libra_command(&["config", "user.name", "A U Thor"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "a@b.c"], p)
            .status
            .success()
    );
    for name in ["a", "b", "c"] {
        fs::write(p.join(name), format!("{name}\n")).unwrap();
        assert!(
            run_libra_command(&["add", "--intent-to-add", name], p)
                .status
                .success()
        );
    }
    repo
}

fn ux03_status_line(repo: &tempfile::TempDir, path: &str) -> String {
    let out = run_libra_command(&["status", "--porcelain"], repo.path());
    assert!(out.status.success());
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find(|line| line.ends_with(&format!(" {path}")))
        .unwrap_or_else(|| {
            panic!(
                "missing {path} in status:\n{}",
                String::from_utf8_lossy(&out.stdout)
            )
        })
        .to_string()
}

#[test]
fn ux03_positional_clears_ita() {
    let repo = ux03_ita_repo();
    assert!(
        run_libra_command(&["update-index", "a"], repo.path())
            .status
            .success()
    );
    assert_eq!(ux03_status_line(&repo, "a"), "A  a");
}

#[test]
fn ux03_stdin_clears_ita() {
    let repo = ux03_ita_repo();
    let out = run_libra_command_with_stdin(&["update-index", "--stdin"], repo.path(), "b\n");
    assert!(out.status.success());
    assert_eq!(ux03_status_line(&repo, "b"), "A  b");
}

#[test]
fn ux03_info_only_clears_ita() {
    let repo = ux03_ita_repo();
    let out = run_libra_command(&["update-index", "--info-only", "c"], repo.path());
    assert!(out.status.success());
    assert_eq!(ux03_status_line(&repo, "c"), "A  c");
}

// ---------------------------------------------------------------------------
// Issue #540 UX-01: `--cacheinfo` legacy 3-argument form & parameter syntax
// (GC-UX-04 fixtures, GC-UX-05 `ux_refusal_gates!` macro, 139 integration gates)
// ---------------------------------------------------------------------------

struct UxBaseFixture {
    repo: tempfile::TempDir,
    oid: String,
    oid0: String,
    extra_oid: String,
    zero: String,
    hex_len: usize,
}

fn ux_fixture_base() -> UxBaseFixture {
    let repo = tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    ux_populate_base(repo)
}

fn ux_fixture_base_256() -> UxBaseFixture {
    let repo = tempdir().expect("tempdir");
    super::init_repo_via_cli_with_format(repo.path(), "sha256");
    ux_populate_base(repo)
}

fn ux_populate_base(repo: tempfile::TempDir) -> UxBaseFixture {
    fs::write(repo.path().join("keep"), "keep\n").unwrap();
    fs::write(repo.path().join("file"), "content\n").unwrap();
    fs::write(repo.path().join("extra"), "extra\n").unwrap();
    let stage = run_libra_command(&["update-index", "--add", "keep", "file"], repo.path());
    assert!(
        stage.status.success(),
        "F-BASE stage failed: {}",
        String::from_utf8_lossy(&stage.stderr)
    );
    let hash_file = run_libra_command(&["hash-object", "-w", "file"], repo.path());
    assert!(
        hash_file.status.success(),
        "F-BASE hash-object file failed: {}",
        String::from_utf8_lossy(&hash_file.stderr)
    );
    let oid = stdout_trimmed(&hash_file);
    let hex_len = oid.len();
    let oid0 = format!("{oid}0");
    let zero = "0".repeat(hex_len);

    let hash_extra = run_libra_command(&["hash-object", "extra"], repo.path());
    assert!(
        hash_extra.status.success(),
        "F-BASE hash-object extra failed: {}",
        String::from_utf8_lossy(&hash_extra.stderr)
    );
    let extra_oid = stdout_trimmed(&hash_extra);

    UxBaseFixture {
        repo,
        oid,
        oid0,
        extra_oid,
        zero,
        hex_len,
    }
}

fn ux_inject_null_entry(index_path: &std::path::Path, name: &str) {
    use std::str::FromStr;

    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::index::{Index, IndexEntry},
    };

    let mut index = Index::load(index_path).expect("load index for null injection");
    let zero = ObjectHash::from_str(&"0".repeat(40)).expect("sha1 zero hash");
    let _ = index.remove(name, 0);
    let mut entry = IndexEntry::new_from_blob(name.to_string(), zero, 0);
    entry.mode = 0o100644;
    entry.flags.stage = 0;
    index.add(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, index_path)
        .expect("save index with null entry");
}

fn ux_fixture_null_pre() -> UxBaseFixture {
    let fx = ux_fixture_base();
    ux_inject_null_entry(&fx.repo.path().join(".libra/index"), "ghost");
    fs::write(fx.repo.path().join("two"), "two\n").unwrap();
    fx
}

fn ux_fixture_null_pre2() -> UxBaseFixture {
    let fx = ux_fixture_null_pre();
    ux_inject_null_entry(&fx.repo.path().join(".libra/index"), "ghost2");
    fx
}

fn ux_fixture_index_file_existing() -> UxBaseFixture {
    let fx = ux_fixture_base();
    let init_alt = run_libra_command(
        &["update-index", "--index-file=scratch.idx", "--add", "file"],
        fx.repo.path(),
    );
    assert!(
        init_alt.status.success(),
        "seed scratch.idx failed: {}",
        String::from_utf8_lossy(&init_alt.stderr)
    );
    fx
}

fn ux_fixture_null_alt() -> UxBaseFixture {
    let fx = ux_fixture_index_file_existing();
    ux_inject_null_entry(&fx.repo.path().join("scratch.idx"), "file");
    fx
}

fn ux_fixture_null_alt_sp() -> UxBaseFixture {
    let fx = ux_fixture_base();
    let seed_short = run_libra_command(
        &["update-index", "--index-file=scratch", "--add", "file"],
        fx.repo.path(),
    );
    assert!(
        seed_short.status.success(),
        "seed scratch failed: {}",
        String::from_utf8_lossy(&seed_short.stderr)
    );
    let seed_spaced = run_libra_command(
        &[
            "update-index",
            "--index-file=scratch copy.idx",
            "--add",
            "file",
        ],
        fx.repo.path(),
    );
    assert!(
        seed_spaced.status.success(),
        "seed scratch copy.idx failed: {}",
        String::from_utf8_lossy(&seed_spaced.stderr)
    );
    ux_inject_null_entry(&fx.repo.path().join("scratch copy.idx"), "file");
    fx
}

fn ux_fixture_null_dash() -> UxBaseFixture {
    let fx = ux_fixture_base();
    ux_inject_null_entry(&fx.repo.path().join(".libra/index"), "--skip-worktree");
    fs::write(fx.repo.path().join("two"), "two\n").unwrap();
    fx
}

fn ux_run_argv_opt_stdin(
    repo: &std::path::Path,
    prefix: &[&str],
    argv: &[String],
    stdin: Option<&str>,
) -> std::process::Output {
    let mut full: Vec<&str> = Vec::with_capacity(prefix.len() + argv.len());
    full.extend_from_slice(prefix);
    full.extend(argv.iter().map(String::as_str));
    match stdin {
        Some(input) => run_libra_command_with_stdin(&full, repo, input),
        None => run_libra_command(&full, repo),
    }
}

fn ux_file_snapshot(path: &std::path::Path) -> Option<String> {
    use sha2::{Digest, Sha256};

    if !path.exists() {
        return None;
    }
    let bytes = fs::read(path).expect("read snapshot file");
    let digest = Sha256::digest(&bytes);
    Some(hex::encode(digest))
}

fn ux_run_argv(repo: &std::path::Path, prefix: &[&str], argv: &[String]) -> std::process::Output {
    let mut full: Vec<&str> = Vec::with_capacity(prefix.len() + argv.len());
    full.extend_from_slice(prefix);
    full.extend(argv.iter().map(String::as_str));
    run_libra_command(&full, repo)
}

fn ux_assert_refusal_msg(stderr: &[u8], expected_first_line: &str) {
    let text = String::from_utf8_lossy(stderr);
    let first = text.lines().next().unwrap_or("");
    assert_eq!(first, expected_first_line, "full stderr:\n{text}");
}

fn ux_assert_refusal_code(stderr: &[u8], expected_code: &str) {
    let text = String::from_utf8_lossy(stderr);
    let second = text.lines().nth(1).unwrap_or("");
    assert_eq!(
        second,
        format!("Error-Code: {expected_code}"),
        "full stderr:\n{text}"
    );
}

fn ux_assert_refusal_hints(stderr: &[u8], expected_hints: &[String]) {
    let text = String::from_utf8_lossy(stderr);
    let actual: Vec<String> = text
        .lines()
        .filter(|line| line.starts_with("Hint: "))
        .map(ToString::to_string)
        .collect();
    let expected: Vec<String> = expected_hints
        .iter()
        .map(|h| format!("Hint: {h}"))
        .collect();
    assert_eq!(actual, expected, "full stderr:\n{text}");
}

fn ux_expected_json_u(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "error",
        "message": msg,
    })
}

fn ux_expected_json_h(
    code: &str,
    category: &str,
    msg: &str,
    hints: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": code,
        "category": category,
        "exit_code": 128,
        "severity": "fatal",
        "message": msg,
        "hints": hints,
    })
}

macro_rules! ux_refusal_gates {
    // U-type: 8 gates (msg, code, exit, stdout, index, json, machine_lines, machine_json)
    (U, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], |$fx:ident| $argv:expr, $msg:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            ux_assert_refusal_msg(&out.stderr, &format!("error: {msg}"));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            ux_assert_refusal_code(&out.stderr, "LBR-CLI-002");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let idx = $fx.repo.path().join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = ux_run_argv($fx.repo.path(), &[], &argv);
            let after = ux_file_snapshot(&idx);
            assert_eq!(before, after, "default index must remain unchanged");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let out = ux_run_argv($fx.repo.path(), &["--json"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|e| panic!("invalid JSON stderr: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_u(&msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &["--machine"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
            assert_eq!(lines.len(), 1, "machine stderr must be 1 line: {stderr}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let out = ux_run_argv($fx.repo.path(), &["--machine"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let actual: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid machine JSON: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_u(&msg));
        }
    };
    // UA-type: U-type + __alt_index (9 gates)
    (UA, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_alt:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], alt = $alt:expr, |$fx:ident| $argv:expr, $msg:expr) => {
        ux_refusal_gates!(
            U,
            [
                $f_msg, $f_code, $f_exit, $f_stdout, $f_index, $f_json, $f_mlines, $f_mjson
            ],
            |$fx| $argv,
            $msg
        );
        #[allow(non_snake_case)]
        #[test]
        fn $f_alt() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let alt_path = $fx.repo.path().join($alt);
            let before = ux_file_snapshot(&alt_path);
            let _ = ux_run_argv($fx.repo.path(), &[], &argv);
            let after = ux_file_snapshot(&alt_path);
            assert_eq!(before, after, "alt index '{}' must remain unchanged", $alt);
        }
    };
    // H-type: 9 gates (msg, code, exit, stdout, index, hint, json, machine_lines, machine_json)
    (H, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_hint:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], code = $code:expr, cat = $cat:expr, |$fx:ident| $argv:expr, $msg:expr, $hint:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            ux_assert_refusal_msg(&out.stderr, &format!("fatal: {msg}"));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let idx = $fx.repo.path().join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = ux_run_argv($fx.repo.path(), &[], &argv);
            let after = ux_file_snapshot(&idx);
            assert_eq!(before, after, "default index must remain unchanged");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_hint() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let hint: String = ($hint).into();
            let out = ux_run_argv($fx.repo.path(), &[], &argv);
            ux_assert_refusal_hints(&out.stderr, &[hint]);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let hint: String = ($hint).into();
            let out = ux_run_argv($fx.repo.path(), &["--json"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|e| panic!("invalid JSON stderr: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_h($code, $cat, &msg, &[hint]));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let out = ux_run_argv($fx.repo.path(), &["--machine"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
            assert_eq!(lines.len(), 1, "machine stderr must be 1 line: {stderr}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let $fx = ux_fixture_base();
            let argv: Vec<String> = $argv;
            let msg: String = ($msg).into();
            let hint: String = ($hint).into();
            let out = ux_run_argv($fx.repo.path(), &["--machine"], &argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let actual: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid machine JSON: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_h($code, $cat, &msg, &[hint]));
        }
    };
    // H_FX-type: H-type with custom fixture & optional stdin (9 gates)
    (H_FX, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_hint:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], fixture = $fixture:expr, code = $code:expr, cat = $cat:expr, |$fx:ident| ($argv:expr, $stdin:expr), $msg:expr, $hint:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let msg: String = ($msg).into();
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            ux_assert_refusal_msg(&out.stderr, &format!("fatal: {msg}"));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let idx = $fx.repo.path().join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            let after = ux_file_snapshot(&idx);
            assert_eq!(before, after, "default index must remain unchanged");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_hint() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let hint: String = ($hint).into();
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            ux_assert_refusal_hints(&out.stderr, &[hint]);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let msg: String = ($msg).into();
            let hint: String = ($hint).into();
            let out = ux_run_argv_opt_stdin($fx.repo.path(), &["--json"], &argv, stdin.as_deref());
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|e| panic!("invalid JSON stderr: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_h($code, $cat, &msg, &[hint]));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let out =
                ux_run_argv_opt_stdin($fx.repo.path(), &["--machine"], &argv, stdin.as_deref());
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
            assert_eq!(lines.len(), 1, "machine stderr must be 1 line: {stderr}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let msg: String = ($msg).into();
            let hint: String = ($hint).into();
            let out =
                ux_run_argv_opt_stdin($fx.repo.path(), &["--machine"], &argv, stdin.as_deref());
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let actual: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid machine JSON: {e}\n{stderr}"));
            assert_eq!(actual, ux_expected_json_h($code, $cat, &msg, &[hint]));
        }
    };
    // HA_FX-type: H_FX + __alt_index (10 gates)
    (HA_FX, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_alt:ident, $f_hint:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], fixture = $fixture:expr, alt = $alt:expr, code = $code:expr, cat = $cat:expr, |$fx:ident| ($argv:expr, $stdin:expr), $msg:expr, $hint:expr) => {
        ux_refusal_gates!(
            H_FX,
            [
                $f_msg, $f_code, $f_exit, $f_stdout, $f_index, $f_hint, $f_json, $f_mlines,
                $f_mjson
            ],
            fixture = $fixture,
            code = $code,
            cat = $cat,
            |$fx| ($argv, $stdin),
            $msg,
            $hint
        );
        #[allow(non_snake_case)]
        #[test]
        fn $f_alt() {
            let $fx = $fixture;
            let argv: Vec<String> = $argv;
            let stdin: Option<String> = $stdin;
            let alt_path = $fx.repo.path().join($alt);
            let before = ux_file_snapshot(&alt_path);
            let _ = ux_run_argv_opt_stdin($fx.repo.path(), &[], &argv, stdin.as_deref());
            let after = ux_file_snapshot(&alt_path);
            assert_eq!(before, after, "alt index '{}' must remain unchanged", $alt);
        }
    };
}

// 6 U-type refusals (48 gates)
ux_refusal_gates!(
    U,
    [
        ux01_missing_all__msg,
        ux01_missing_all__code,
        ux01_missing_all__exit,
        ux01_missing_all__stdout,
        ux01_missing_all__index,
        ux01_missing_all__json,
        ux01_missing_all__machine_lines,
        ux01_missing_all__machine_json
    ],
    |_fx| vec!["update-index".into(), "--cacheinfo".into()],
    "option 'cacheinfo' expects <mode>,<sha1>,<path>"
);
ux_refusal_gates!(
    U,
    [
        ux01_missing_two__msg,
        ux01_missing_two__code,
        ux01_missing_two__exit,
        ux01_missing_two__stdout,
        ux01_missing_two__index,
        ux01_missing_two__json,
        ux01_missing_two__machine_lines,
        ux01_missing_two__machine_json
    ],
    |_fx| vec!["update-index".into(), "--cacheinfo".into(), "100644".into()],
    "option 'cacheinfo' expects <mode>,<sha1>,<path>"
);
ux_refusal_gates!(
    U,
    [
        ux01_missing_one__msg,
        ux01_missing_one__code,
        ux01_missing_one__exit,
        ux01_missing_one__stdout,
        ux01_missing_one__index,
        ux01_missing_one__json,
        ux01_missing_one__machine_lines,
        ux01_missing_one__machine_json
    ],
    |fx| vec![
        "update-index".into(),
        "--cacheinfo".into(),
        "100644".into(),
        fx.oid.clone()
    ],
    "option 'cacheinfo' expects <mode>,<sha1>,<path>"
);
ux_refusal_gates!(
    U,
    [
        ux01_malformed_comma__msg,
        ux01_malformed_comma__code,
        ux01_malformed_comma__exit,
        ux01_malformed_comma__stdout,
        ux01_malformed_comma__index,
        ux01_malformed_comma__json,
        ux01_malformed_comma__machine_lines,
        ux01_malformed_comma__machine_json
    ],
    |fx| vec![
        "update-index".into(),
        "--cacheinfo".into(),
        format!("100644,{}x,p", fx.oid)
    ],
    "option 'cacheinfo' expects <mode>,<sha1>,<path>"
);
ux_refusal_gates!(
    U,
    [
        ux01_equals_form__msg,
        ux01_equals_form__code,
        ux01_equals_form__exit,
        ux01_equals_form__stdout,
        ux01_equals_form__index,
        ux01_equals_form__json,
        ux01_equals_form__machine_lines,
        ux01_equals_form__machine_json
    ],
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        format!("--cacheinfo=100644,{},eq", fx.oid)
    ],
    "option `cacheinfo' takes no value"
);
ux_refusal_gates!(
    U,
    [
        ux01_legacy_operand_flag__msg,
        ux01_legacy_operand_flag__code,
        ux01_legacy_operand_flag__exit,
        ux01_legacy_operand_flag__stdout,
        ux01_legacy_operand_flag__index,
        ux01_legacy_operand_flag__json,
        ux01_legacy_operand_flag__machine_lines,
        ux01_legacy_operand_flag__machine_json
    ],
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "100644".into(),
        fx.oid.clone(),
        "--verbose".into()
    ],
    "option 'cacheinfo' operand '--verbose' starts with '-'; use --cacheinfo <mode>,<object>,<path>"
);

// 1 UA-type refusal (9 gates)
ux_refusal_gates!(
    UA,
    [
        ux01_legacy_operand_index_file__msg,
        ux01_legacy_operand_index_file__code,
        ux01_legacy_operand_index_file__exit,
        ux01_legacy_operand_index_file__stdout,
        ux01_legacy_operand_index_file__index,
        ux01_legacy_operand_index_file__alt_index,
        ux01_legacy_operand_index_file__json,
        ux01_legacy_operand_index_file__machine_lines,
        ux01_legacy_operand_index_file__machine_json
    ],
    alt = "scratch.idx",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "100644".into(),
        fx.oid.clone(),
        "--index-file=scratch.idx".into()
    ],
    "option 'cacheinfo' operand '--index-file=scratch.idx' starts with '-'; use --cacheinfo <mode>,<object>,<path>"
);

// 8 H-type (C-class) refusals (72 gates)
ux_refusal_gates!(
    H,
    [
        ux01_bad_mode_digit__msg,
        ux01_bad_mode_digit__code,
        ux01_bad_mode_digit__exit,
        ux01_bad_mode_digit__stdout,
        ux01_bad_mode_digit__index,
        ux01_bad_mode_digit__hint,
        ux01_bad_mode_digit__json,
        ux01_bad_mode_digit__machine_lines,
        ux01_bad_mode_digit__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "9".into(),
        fx.oid.clone(),
        "m9".into()
    ],
    "git update-index: --cacheinfo cannot add 9",
    "invalid mode '9'"
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_mode_hyphen__msg,
        ux01_bad_mode_hyphen__code,
        ux01_bad_mode_hyphen__exit,
        ux01_bad_mode_hyphen__stdout,
        ux01_bad_mode_hyphen__index,
        ux01_bad_mode_hyphen__hint,
        ux01_bad_mode_hyphen__json,
        ux01_bad_mode_hyphen__machine_lines,
        ux01_bad_mode_hyphen__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "-1".into(),
        fx.oid.clone(),
        "mn".into()
    ],
    "git update-index: --cacheinfo cannot add -1",
    "invalid mode '-1'"
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_mode_overflow__msg,
        ux01_bad_mode_overflow__code,
        ux01_bad_mode_overflow__exit,
        ux01_bad_mode_overflow__stdout,
        ux01_bad_mode_overflow__index,
        ux01_bad_mode_overflow__hint,
        ux01_bad_mode_overflow__json,
        ux01_bad_mode_overflow__machine_lines,
        ux01_bad_mode_overflow__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "40000000000".into(),
        fx.oid.clone(),
        "mo".into()
    ],
    "git update-index: --cacheinfo cannot add 40000000000",
    "invalid mode '40000000000'"
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_oid_hex__msg,
        ux01_bad_oid_hex__code,
        ux01_bad_oid_hex__exit,
        ux01_bad_oid_hex__stdout,
        ux01_bad_oid_hex__index,
        ux01_bad_oid_hex__hint,
        ux01_bad_oid_hex__json,
        ux01_bad_oid_hex__machine_lines,
        ux01_bad_oid_hex__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "100644".into(),
        "zzzz".into(),
        "bo".into()
    ],
    "git update-index: --cacheinfo cannot add zzzz",
    format!(
        "invalid object id 'zzzz' (expected {} hex digits)",
        fx.hex_len
    )
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_oid_trailing__msg,
        ux01_bad_oid_trailing__code,
        ux01_bad_oid_trailing__exit,
        ux01_bad_oid_trailing__stdout,
        ux01_bad_oid_trailing__index,
        ux01_bad_oid_trailing__hint,
        ux01_bad_oid_trailing__json,
        ux01_bad_oid_trailing__machine_lines,
        ux01_bad_oid_trailing__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "100644".into(),
        fx.oid0.clone(),
        "bt".into()
    ],
    format!("git update-index: --cacheinfo cannot add {}", fx.oid0),
    format!(
        "invalid object id '{}' (expected {} hex digits)",
        fx.oid0, fx.hex_len
    )
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_path_legacy__msg,
        ux01_bad_path_legacy__code,
        ux01_bad_path_legacy__exit,
        ux01_bad_path_legacy__stdout,
        ux01_bad_path_legacy__index,
        ux01_bad_path_legacy__hint,
        ux01_bad_path_legacy__json,
        ux01_bad_path_legacy__machine_lines,
        ux01_bad_path_legacy__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "100644".into(),
        fx.oid.clone(),
        "../x".into()
    ],
    "git update-index: --cacheinfo cannot add ../x",
    "invalid path '../x' (empty, absolute, drive-letter or '..' components are not allowed)"
);
ux_refusal_gates!(
    H,
    [
        ux01_bad_path_comma__msg,
        ux01_bad_path_comma__code,
        ux01_bad_path_comma__exit,
        ux01_bad_path_comma__stdout,
        ux01_bad_path_comma__index,
        ux01_bad_path_comma__hint,
        ux01_bad_path_comma__json,
        ux01_bad_path_comma__machine_lines,
        ux01_bad_path_comma__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        format!("100644,{},dir/", fx.oid)
    ],
    "git update-index: --cacheinfo cannot add dir/",
    "invalid path 'dir/' (empty, absolute, drive-letter or '..' components are not allowed)"
);

// 10 success gates
#[test]
fn ux01_legacy_add() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "n1",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "n1"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tn1", fx.oid));
}

#[test]
fn ux01_legacy_white_space() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "white space",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "white space"], fx.repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {} 0\twhite space", fx.oid)
    );
}

#[test]
fn ux01_legacy_comma_path() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "a,b",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "a,b"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\ta,b", fx.oid));
}

#[test]
fn ux01_legacy_then_positional() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "x1",
            "extra",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "x1", "extra"], fx.repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {} 0\textra\n100644 {} 0\tx1", fx.extra_oid, fx.oid)
    );
}

#[test]
fn ux01_comma_then_positional() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},x2", fx.oid);
    let out = run_libra_command(
        &["update-index", "--add", "--cacheinfo", &spec, "extra"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "x2", "extra"], fx.repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {} 0\textra\n100644 {} 0\tx2", fx.extra_oid, fx.oid)
    );
}

#[test]
fn ux01_two_forms() {
    let fx = ux_fixture_base();
    let spec2 = format!("100644,{},t2", fx.oid);
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "t1",
            "--cacheinfo",
            &spec2,
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "t1", "t2"], fx.repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {} 0\tt1\n100644 {} 0\tt2", fx.oid, fx.oid)
    );
}

#[test]
fn ux01_legacy_uppercase_oid() {
    let fx = ux_fixture_base();
    let upper = fx.oid.to_ascii_uppercase();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &upper,
            "up",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "up"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tup", fx.oid));
}

#[test]
fn ux01_legacy_mode_plus() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "+100644",
            &fx.oid,
            "mplus",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "mplus"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tmplus", fx.oid));
}

#[test]
fn ux01_legacy_mode_leading_space() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            " 100644",
            &fx.oid,
            "mspace",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "mspace"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tmspace", fx.oid));
}

#[test]
fn ux01_no_add_still_accepted() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},fresh", fx.oid);
    let out = run_libra_command(&["update-index", "--cacheinfo", &spec], fx.repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "fresh"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tfresh", fx.oid));
}

// ---------------------------------------------------------------------------
// Issue #540 UX-06: `--cacheinfo` mode normalization (ADR-UX-03)
// (2 H-type refusals = 18 gates + 11 success gates = 29 gates)
// ---------------------------------------------------------------------------

ux_refusal_gates!(
    H,
    [
        ux06_dir_mode__msg,
        ux06_dir_mode__code,
        ux06_dir_mode__exit,
        ux06_dir_mode__stdout,
        ux06_dir_mode__index,
        ux06_dir_mode__hint,
        ux06_dir_mode__json,
        ux06_dir_mode__machine_lines,
        ux06_dir_mode__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        "040000".into(),
        fx.oid.clone(),
        "d4".into()
    ],
    "git update-index: --cacheinfo cannot add d4",
    "unsupported mode 40000 (directory entries cannot be registered)"
);
ux_refusal_gates!(
    H,
    [
        ux06_dir_mode_comma__msg,
        ux06_dir_mode_comma__code,
        ux06_dir_mode_comma__exit,
        ux06_dir_mode_comma__stdout,
        ux06_dir_mode_comma__index,
        ux06_dir_mode_comma__hint,
        ux06_dir_mode_comma__json,
        ux06_dir_mode_comma__machine_lines,
        ux06_dir_mode_comma__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    |fx| vec![
        "update-index".into(),
        "--add".into(),
        "--cacheinfo".into(),
        format!("40755,{},d5", fx.oid)
    ],
    "git update-index: --cacheinfo cannot add d5",
    "unsupported mode 40755 (directory entries cannot be registered)"
);

#[test]
fn ux06_mode_0644() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &["update-index", "--cacheinfo", "0644", &fx.oid, "file"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "file"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tfile", fx.oid));
}

#[test]
fn ux06_mode_644() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "644",
            &fx.oid,
            "m644",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "m644"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tm644", fx.oid));
}

#[test]
fn ux06_mode_0() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &["update-index", "--add", "--cacheinfo", "0", &fx.oid, "m0"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "m0"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tm0", fx.oid));
}

#[test]
fn ux06_mode_777() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "777",
            &fx.oid,
            "m777",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "m777"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100755 {} 0\tm777", fx.oid));
}

#[test]
fn ux06_mode_100600() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100600",
            &fx.oid,
            "m600",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "m600"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tm600", fx.oid));
}

#[test]
fn ux06_mode_10644() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "10644",
            &fx.oid,
            "mfifo",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "mfifo"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tmfifo", fx.oid));
}

#[test]
fn ux06_mode_170000() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "170000",
            &fx.oid,
            "m17",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "m17"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tm17", fx.oid));
}

#[test]
fn ux06_mode_120755() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "120755",
            &fx.oid,
            "mlink",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "mlink"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("120000 {} 0\tmlink", fx.oid));
}

#[test]
fn ux06_mode_160644() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160644",
            &fx.oid,
            "mgit",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "mgit"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("160000 {} 0\tmgit", fx.oid));
}

#[test]
fn ux06_comma_mode_644() {
    let fx = ux_fixture_base();
    let spec = format!("644,{},n644", fx.oid);
    let out = run_libra_command(
        &["update-index", "--add", "--cacheinfo", &spec],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "n644"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tn644", fx.oid));
}

#[test]
fn ux06_comma_mode_100600() {
    let fx = ux_fixture_base();
    let spec = format!("100600,{},n600", fx.oid);
    let out = run_libra_command(
        &["update-index", "--add", "--cacheinfo", &spec],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "n600"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {} 0\tn600", fx.oid));
}

/// I1041-08: `src/command/update_index.rs` routes production index publishing
/// through `index_tx::publish` (updating the per-index epoch file).
#[test]
fn update_index_routes_index_publish() {
    let fx = ux_fixture_base();
    let index_path = fx.repo.path().join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "routed.txt",
        ],
        fx.repo.path(),
    );
    super::assert_cli_success(&out, "update-index --add --cacheinfo");
    let after = read_epoch();
    assert!(
        after > before,
        "update-index must publish through index_tx::publish (epoch before={before}, after={after})"
    );
}

// ---------------------------------------------------------------------------
// Issue #540 UX-02: Null object-id refusal before saving the index (ADR-UX-04)
// (9 H-type = 81 gates + 4 HA-type = 40 gates + 9 success gates = 130 gates)
// ---------------------------------------------------------------------------

const UX02_HINT_DEFAULT: &str =
    "remove them in one call: libra update-index --force-remove -- <path>...";
const UX02_HINT_SCRATCH: &str = "remove them in one call: libra update-index --index-file=scratch.idx --force-remove -- <path>...";
const UX02_HINT_SPACED: &str = "remove them in one call: libra update-index '--index-file=scratch copy.idx' --force-remove -- <path>...";

// 9 H-type refusals (81 gates)
ux_refusal_gates!(
    H_FX,
    [
        ux02_comma_null__msg,
        ux02_comma_null__code,
        ux02_comma_null__exit,
        ux02_comma_null__stdout,
        ux02_comma_null__index,
        ux02_comma_null__hint,
        ux02_comma_null__json,
        ux02_comma_null__machine_lines,
        ux02_comma_null__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--cacheinfo".into(),
            format!("100644,{},file", fx.zero),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: file",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_legacy_null__msg,
        ux02_legacy_null__code,
        ux02_legacy_null__exit,
        ux02_legacy_null__stdout,
        ux02_legacy_null__index,
        ux02_legacy_null__hint,
        ux02_legacy_null__json,
        ux02_legacy_null__machine_lines,
        ux02_legacy_null__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--cacheinfo".into(),
            "100644".into(),
            fx.zero.clone(),
            "file".into(),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: file",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_index_info_null__msg,
        ux02_index_info_null__code,
        ux02_index_info_null__exit,
        ux02_index_info_null__stdout,
        ux02_index_info_null__index,
        ux02_index_info_null__hint,
        ux02_index_info_null__json,
        ux02_index_info_null__machine_lines,
        ux02_index_info_null__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec!["update-index".into(), "--index-info".into()],
        Some(format!("100644 {}\tnewp\n", fx.zero))
    ),
    "Unable to write new index file: cache entry has null sha1: newp",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_stage2_null__msg,
        ux02_stage2_null__code,
        ux02_stage2_null__exit,
        ux02_stage2_null__stdout,
        ux02_stage2_null__index,
        ux02_stage2_null__hint,
        ux02_stage2_null__json,
        ux02_stage2_null__machine_lines,
        ux02_stage2_null__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec!["update-index".into(), "--index-info".into()],
        Some(format!("100644 {} 2\tconf\n", fx.zero))
    ),
    "Unable to write new index file: cache entry has null sha1: conf",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_two_nulls__msg,
        ux02_two_nulls__code,
        ux02_two_nulls__exit,
        ux02_two_nulls__stdout,
        ux02_two_nulls__index,
        ux02_two_nulls__hint,
        ux02_two_nulls__json,
        ux02_two_nulls__machine_lines,
        ux02_two_nulls__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec!["update-index".into(), "--index-info".into()],
        Some(format!("100644 {}\tn1\n100644 {}\tn2\n", fx.zero, fx.zero))
    ),
    "Unable to write new index file: cache entry has null sha1: n1, n2",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_gitlink_null__msg,
        ux02_gitlink_null__code,
        ux02_gitlink_null__exit,
        ux02_gitlink_null__stdout,
        ux02_gitlink_null__index,
        ux02_gitlink_null__hint,
        ux02_gitlink_null__json,
        ux02_gitlink_null__machine_lines,
        ux02_gitlink_null__machine_json
    ],
    fixture = ux_fixture_base(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--add".into(),
            "--cacheinfo".into(),
            format!("160000,{},sub", fx.zero),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: sub",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_preexisting_null__msg,
        ux02_preexisting_null__code,
        ux02_preexisting_null__exit,
        ux02_preexisting_null__stdout,
        ux02_preexisting_null__index,
        ux02_preexisting_null__hint,
        ux02_preexisting_null__json,
        ux02_preexisting_null__machine_lines,
        ux02_preexisting_null__machine_json
    ],
    fixture = ux_fixture_null_pre(),
    code = "LBR-CLI-003",
    cat = "cli",
    |_fx| (
        vec!["update-index".into(), "--add".into(), "two".into()],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: ghost",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_sha256_null__msg,
        ux02_sha256_null__code,
        ux02_sha256_null__exit,
        ux02_sha256_null__stdout,
        ux02_sha256_null__index,
        ux02_sha256_null__hint,
        ux02_sha256_null__json,
        ux02_sha256_null__machine_lines,
        ux02_sha256_null__machine_json
    ],
    fixture = ux_fixture_base_256(),
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--cacheinfo".into(),
            format!("100644,{},file", fx.zero),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: file",
    UX02_HINT_DEFAULT
);

ux_refusal_gates!(
    H_FX,
    [
        ux02_dash_null__msg,
        ux02_dash_null__code,
        ux02_dash_null__exit,
        ux02_dash_null__stdout,
        ux02_dash_null__index,
        ux02_dash_null__hint,
        ux02_dash_null__json,
        ux02_dash_null__machine_lines,
        ux02_dash_null__machine_json
    ],
    fixture = ux_fixture_null_dash(),
    code = "LBR-CLI-003",
    cat = "cli",
    |_fx| (
        vec!["update-index".into(), "--add".into(), "two".into()],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: --skip-worktree",
    UX02_HINT_DEFAULT
);

// 4 HA-type refusals (40 gates)
ux_refusal_gates!(
    HA_FX,
    [
        ux02_index_file_absent_null__msg,
        ux02_index_file_absent_null__code,
        ux02_index_file_absent_null__exit,
        ux02_index_file_absent_null__stdout,
        ux02_index_file_absent_null__index,
        ux02_index_file_absent_null__alt_index,
        ux02_index_file_absent_null__hint,
        ux02_index_file_absent_null__json,
        ux02_index_file_absent_null__machine_lines,
        ux02_index_file_absent_null__machine_json
    ],
    fixture = ux_fixture_base(),
    alt = "scratch.idx",
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--index-file=scratch.idx".into(),
            "--cacheinfo".into(),
            format!("100644,{},f", fx.zero),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: f",
    UX02_HINT_SCRATCH
);

ux_refusal_gates!(
    HA_FX,
    [
        ux02_index_file_existing_null__msg,
        ux02_index_file_existing_null__code,
        ux02_index_file_existing_null__exit,
        ux02_index_file_existing_null__stdout,
        ux02_index_file_existing_null__index,
        ux02_index_file_existing_null__alt_index,
        ux02_index_file_existing_null__hint,
        ux02_index_file_existing_null__json,
        ux02_index_file_existing_null__machine_lines,
        ux02_index_file_existing_null__machine_json
    ],
    fixture = ux_fixture_index_file_existing(),
    alt = "scratch.idx",
    code = "LBR-CLI-003",
    cat = "cli",
    |fx| (
        vec![
            "update-index".into(),
            "--index-file=scratch.idx".into(),
            "--cacheinfo".into(),
            format!("100644,{},f", fx.zero),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: f",
    UX02_HINT_SCRATCH
);

ux_refusal_gates!(
    HA_FX,
    [
        ux02_index_file_preexisting_null__msg,
        ux02_index_file_preexisting_null__code,
        ux02_index_file_preexisting_null__exit,
        ux02_index_file_preexisting_null__stdout,
        ux02_index_file_preexisting_null__index,
        ux02_index_file_preexisting_null__alt_index,
        ux02_index_file_preexisting_null__hint,
        ux02_index_file_preexisting_null__json,
        ux02_index_file_preexisting_null__machine_lines,
        ux02_index_file_preexisting_null__machine_json
    ],
    fixture = ux_fixture_null_alt(),
    alt = "scratch.idx",
    code = "LBR-CLI-003",
    cat = "cli",
    |_fx| (
        vec![
            "update-index".into(),
            "--index-file=scratch.idx".into(),
            "--add".into(),
            "extra".into(),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: file",
    UX02_HINT_SCRATCH
);

ux_refusal_gates!(
    HA_FX,
    [
        ux02_spaced_index_file_null__msg,
        ux02_spaced_index_file_null__code,
        ux02_spaced_index_file_null__exit,
        ux02_spaced_index_file_null__stdout,
        ux02_spaced_index_file_null__index,
        ux02_spaced_index_file_null__alt_index,
        ux02_spaced_index_file_null__hint,
        ux02_spaced_index_file_null__json,
        ux02_spaced_index_file_null__machine_lines,
        ux02_spaced_index_file_null__machine_json
    ],
    fixture = ux_fixture_null_alt_sp(),
    alt = "scratch copy.idx",
    code = "LBR-CLI-003",
    cat = "cli",
    |_fx| (
        vec![
            "update-index".into(),
            "--index-file=scratch copy.idx".into(),
            "--add".into(),
            "extra".into(),
        ],
        None
    ),
    "Unable to write new index file: cache entry has null sha1: file",
    UX02_HINT_SPACED
);

// 9 UX-02 success gates
#[test]
fn ux02_verbose_before_failure() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--verbose",
            "--cacheinfo",
            "100644",
            &fx.zero,
            "file",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "precondition: must exit 128, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "add 'file'\n");
}

#[test]
fn ux02_force_remove_recovers() {
    let fx = ux_fixture_null_pre();
    let out = run_libra_command(
        &["update-index", "--force-remove", "--", "ghost"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "ghost"], fx.repo.path());
    assert!(stdout_trimmed(&ls).is_empty(), "ghost must be removed");
}

#[test]
fn ux02_force_remove_recovers_two() {
    let fx = ux_fixture_null_pre2();
    let out = run_libra_command(
        &["update-index", "--force-remove", "--", "ghost", "ghost2"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "ghost", "ghost2"], fx.repo.path());
    assert!(
        stdout_trimmed(&ls).is_empty(),
        "both ghost and ghost2 must be removed"
    );
}

#[test]
fn ux02_alt_recovery_target() {
    let fx = ux_fixture_null_alt();
    let out = run_libra_command(
        &[
            "update-index",
            "--index-file=scratch.idx",
            "--force-remove",
            "--",
            "file",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let alt = git_internal::internal::index::Index::load(fx.repo.path().join("scratch.idx"))
        .expect("load scratch.idx");
    assert!(
        alt.tracked_entries(0).iter().all(|e| e.name != "file"),
        "scratch.idx must no longer contain file"
    );
}

#[test]
fn ux02_alt_recovery_default_untouched() {
    let fx = ux_fixture_null_alt();
    let default_idx = fx.repo.path().join(".libra/index");
    let before = ux_file_snapshot(&default_idx);
    let out = run_libra_command(
        &[
            "update-index",
            "--index-file=scratch.idx",
            "--force-remove",
            "--",
            "file",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = ux_file_snapshot(&default_idx);
    assert_eq!(before, after, "default .libra/index must remain untouched");
}

#[test]
fn ux02_spaced_recovery_target() {
    let fx = ux_fixture_null_alt_sp();
    let out = run_libra_command(
        &[
            "update-index",
            "--index-file=scratch copy.idx",
            "--force-remove",
            "--",
            "file",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let spaced =
        git_internal::internal::index::Index::load(fx.repo.path().join("scratch copy.idx"))
            .expect("load scratch copy.idx");
    assert!(
        spaced.tracked_entries(0).iter().all(|e| e.name != "file"),
        "scratch copy.idx must no longer contain file"
    );
}

#[test]
fn ux02_spaced_recovery_other_untouched() {
    let fx = ux_fixture_null_alt_sp();
    let other_idx = fx.repo.path().join("scratch");
    let before = ux_file_snapshot(&other_idx);
    let out = run_libra_command(
        &[
            "update-index",
            "--index-file=scratch copy.idx",
            "--force-remove",
            "--",
            "file",
        ],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = ux_file_snapshot(&other_idx);
    assert_eq!(before, after, "sibling 'scratch' index must be untouched");
}

#[test]
fn ux02_dash_recovery() {
    let fx = ux_fixture_null_dash();
    let idx_path = fx.repo.path().join(".libra/index");
    let before_names: Vec<String> = git_internal::internal::index::Index::load(&idx_path)
        .expect("load index before")
        .tracked_entries(0)
        .into_iter()
        .map(|e| e.name.clone())
        .filter(|name| name != "--skip-worktree")
        .collect();
    let out = run_libra_command(
        &["update-index", "--force-remove", "--", "--skip-worktree"],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after_names: Vec<String> = git_internal::internal::index::Index::load(&idx_path)
        .expect("load index after")
        .tracked_entries(0)
        .into_iter()
        .map(|e| e.name.clone())
        .collect();
    assert_eq!(
        after_names, before_names,
        "--skip-worktree must be removed and remaining entries unchanged"
    );
}

#[test]
fn ux02_phantom_oid_accepted() {
    let fx = ux_fixture_base();
    let phantom = "1111111111111111111111111111111111111111";
    let spec = format!("100644,{phantom},ph");
    let out = run_libra_command(
        &["update-index", "--add", "--cacheinfo", &spec],
        fx.repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = run_libra_command(&["ls-files", "-s", "--", "ph"], fx.repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {phantom} 0\tph"));
}

// ---------------------------------------------------------------------------
// Issue #540 UX-04: `--again` (149 integration gates: 36 success + 113 refusal)
// ---------------------------------------------------------------------------

fn ux_hash_object(repo: &std::path::Path, path: &str) -> String {
    let out = run_libra_command(&["hash-object", path], repo);
    assert!(
        out.status.success(),
        "hash-object {path} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout_trimmed(&out)
}

fn ux_rev_parse(repo: &std::path::Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert!(
        out.status.success(),
        "rev-parse {rev} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout_trimmed(&out)
}

fn ux_loose_object_path(repo: &std::path::Path, oid: &str) -> std::path::PathBuf {
    repo.join(".libra/objects").join(&oid[..2]).join(&oid[2..])
}

fn ux_fixture_a0() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), "hello world\n").unwrap();
    fs::write(repo.path().join("file2"), "goodbye people\n").unwrap();
    let out = run_libra_command(&["update-index", "--add", "file1", "file2"], repo.path());
    assert!(
        out.status.success(),
        "F-A0 stage failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    repo
}

fn ux_fixture_a1() -> tempfile::TempDir {
    let repo = ux_fixture_a0();
    super::configure_identity_via_cli(repo.path());
    let commit = run_libra_command(&["commit", "-m", "initial", "--no-verify"], repo.path());
    assert!(
        commit.status.success(),
        "F-A1 commit failed: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    fs::write(repo.path().join("file2"), "staged\n").unwrap();
    let stage = run_libra_command(&["update-index", "file2"], repo.path());
    assert!(
        stage.status.success(),
        "F-A1 stage file2 failed: {}",
        String::from_utf8_lossy(&stage.stderr)
    );
    fs::write(repo.path().join("file2"), "latest\n").unwrap();
    fs::write(repo.path().join("file1"), "wt-only\n").unwrap();
    repo
}

fn ux_fixture_a1_dir() -> tempfile::TempDir {
    let repo = ux_fixture_a1();
    fs::create_dir_all(repo.path().join("dir1")).unwrap();
    fs::write(repo.path().join("dir1/file3"), "d1\n").unwrap();
    let stage = run_libra_command(&["update-index", "--add", "dir1/file3"], repo.path());
    assert!(
        stage.status.success(),
        "F-A1-DIR stage failed: {}",
        String::from_utf8_lossy(&stage.stderr)
    );
    fs::write(repo.path().join("dir1/file3"), "d2\n").unwrap();
    repo
}

fn ux_fixture_a1_sub() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    fs::write(repo.path().join("file1"), "hello world\n").unwrap();
    fs::write(repo.path().join("file2"), "goodbye people\n").unwrap();
    fs::create_dir_all(repo.path().join("dir1")).unwrap();
    fs::write(repo.path().join("dir1/file3"), "d1\n").unwrap();
    let stage = run_libra_command(
        &["update-index", "--add", "file1", "file2", "dir1/file3"],
        repo.path(),
    );
    assert!(stage.status.success());
    super::configure_identity_via_cli(repo.path());
    let commit = run_libra_command(&["commit", "-m", "initial", "--no-verify"], repo.path());
    assert!(commit.status.success());
    fs::write(repo.path().join("file2"), "staged\n").unwrap();
    fs::write(repo.path().join("dir1/file3"), "d2\n").unwrap();
    let restage = run_libra_command(&["update-index", "file2", "dir1/file3"], repo.path());
    assert!(restage.status.success());
    fs::write(repo.path().join("file2"), "latest\n").unwrap();
    fs::write(repo.path().join("file1"), "wt-only\n").unwrap();
    fs::write(repo.path().join("dir1/file3"), "d3\n").unwrap();
    repo
}

fn ux_fixture_a1_det() -> tempfile::TempDir {
    let repo = ux_fixture_a0();
    super::configure_identity_via_cli(repo.path());
    let commit = run_libra_command(&["commit", "-m", "initial", "--no-verify"], repo.path());
    assert!(commit.status.success());
    let detach = run_libra_command(&["switch", "--detach", "HEAD"], repo.path());
    assert!(
        detach.status.success(),
        "F-A1-DET detach failed: {}",
        String::from_utf8_lossy(&detach.stderr)
    );
    fs::write(repo.path().join("file2"), "staged\n").unwrap();
    let stage = run_libra_command(&["update-index", "file2"], repo.path());
    assert!(stage.status.success());
    fs::write(repo.path().join("file2"), "latest\n").unwrap();
    fs::write(repo.path().join("file1"), "wt-only\n").unwrap();
    repo
}

struct UxCountingServer {
    endpoint: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl UxCountingServer {
    fn start() -> Self {
        use std::{
            net::TcpListener,
            sync::{
                Arc,
                atomic::{AtomicBool, AtomicUsize, Ordering},
            },
            time::Duration,
        };

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind counting listener");
        listener
            .set_nonblocking(true)
            .expect("set_nonblocking listener");
        let addr = listener.local_addr().expect("local_addr");
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_clone = Arc::clone(&hits);
        let stop_clone = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !stop_clone.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        hits_clone.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            endpoint: format!("http://{addr}"),
            hits,
            stop,
            handle: Some(handle),
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn env_pairs(&self) -> Vec<(&str, &str)> {
        vec![
            ("LIBRA_STORAGE_TYPE", "r2"),
            ("LIBRA_STORAGE_ENDPOINT", self.endpoint.as_str()),
            ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
            ("LIBRA_STORAGE_BUCKET", "b"),
            ("LIBRA_STORAGE_REGION", "auto"),
            ("LIBRA_STORAGE_ACCESS_KEY", "k"),
            ("LIBRA_STORAGE_SECRET_KEY", "s"),
        ]
    }
}

impl Drop for UxCountingServer {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

struct Ux04Case {
    _repo: tempfile::TempDir,
    repo_root: std::path::PathBuf,
    cwd: std::path::PathBuf,
    argv: Vec<String>,
    env: Vec<(String, String)>,
    expected_msg: String,
    expected_hints: Vec<String>,
    #[cfg(unix)]
    restore_chmod: Option<std::path::PathBuf>,
    skip: bool,
}

impl Drop for Ux04Case {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(ref dir) = self.restore_chmod {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o755));
        }
    }
}

impl Ux04Case {
    fn run(&self, prefix: &[&str]) -> std::process::Output {
        let mut full: Vec<&str> = Vec::with_capacity(prefix.len() + self.argv.len());
        full.extend_from_slice(prefix);
        full.extend(self.argv.iter().map(String::as_str));
        let env_refs: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        super::run_libra_command_with_env(&full, &self.cwd, &env_refs)
    }
}

fn ux_expected_json_uf(code: &str, msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": code,
        "category": "cli",
        "exit_code": 128,
        "severity": "fatal",
        "message": msg,
    })
}

macro_rules! ux04_refusal_gates {
    // U-type (8 gates: exit 129, LBR-CLI-002, severity error)
    (U, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], $setup:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_msg(&out.stderr, &format!("error: {}", case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_code(&out.stderr, "LBR-CLI-002");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let case: Ux04Case = $setup();
            let idx = case.repo_root.join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = case.run(&[]);
            assert_eq!(
                before,
                ux_file_snapshot(&idx),
                "index must remain unchanged"
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--json"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON on stderr");
            assert_eq!(actual, ux_expected_json_u(&case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(text.lines().count(), 1, "expected 1 line, got:\n{text}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid machine JSON");
            assert_eq!(actual, ux_expected_json_u(&case.expected_msg));
        }
    };
    // UF-type (8 gates: exit 128, fatal, no hints)
    (UF, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], code = $code:expr, $setup:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_msg(&out.stderr, &format!("fatal: {}", case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let case: Ux04Case = $setup();
            let idx = case.repo_root.join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = case.run(&[]);
            assert_eq!(
                before,
                ux_file_snapshot(&idx),
                "index must remain unchanged"
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--json"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON on stderr");
            assert_eq!(actual, ux_expected_json_uf($code, &case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(text.lines().count(), 1, "expected 1 line, got:\n{text}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid machine JSON");
            assert_eq!(actual, ux_expected_json_uf($code, &case.expected_msg));
        }
    };
    // H-type (9 gates: exit 128, fatal, with hints)
    (H, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident, $f_hint:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident], code = $code:expr, cat = $cat:expr, $setup:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_msg(&out.stderr, &format!("fatal: {}", case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let case: Ux04Case = $setup();
            let idx = case.repo_root.join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = case.run(&[]);
            assert_eq!(
                before,
                ux_file_snapshot(&idx),
                "index must remain unchanged"
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_hint() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_hints(&out.stderr, &case.expected_hints);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_json() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--json"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid JSON on stderr");
            assert_eq!(
                actual,
                ux_expected_json_h($code, $cat, &case.expected_msg, &case.expected_hints)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mlines() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let text = String::from_utf8_lossy(&out.stderr);
            assert_eq!(text.lines().count(), 1, "expected 1 line, got:\n{text}");
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_mjson() {
            let case: Ux04Case = $setup();
            let out = case.run(&["--machine"]);
            let actual: serde_json::Value =
                serde_json::from_slice(&out.stderr).expect("valid machine JSON");
            assert_eq!(
                actual,
                ux_expected_json_h($code, $cat, &case.expected_msg, &case.expected_hints)
            );
        }
    };
    // S-type prefix match (5 gates: N class)
    (SPrefix, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident], code = $code:expr, $setup:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let case: Ux04Case = $setup();
            if case.skip {
                eprintln!("skipped (root)");
                return;
            }
            let out = case.run(&[]);
            let text = String::from_utf8_lossy(&out.stderr);
            let first = text.lines().next().unwrap_or("");
            assert!(
                first.starts_with(&case.expected_msg),
                "expected prefix {:?}, got {:?}\nfull stderr:\n{text}",
                case.expected_msg,
                first
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let case: Ux04Case = $setup();
            if case.skip {
                eprintln!("skipped (root)");
                return;
            }
            let out = case.run(&[]);
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let case: Ux04Case = $setup();
            if case.skip {
                eprintln!("skipped (root)");
                return;
            }
            let out = case.run(&[]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let case: Ux04Case = $setup();
            if case.skip {
                eprintln!("skipped (root)");
                return;
            }
            let out = case.run(&[]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let case: Ux04Case = $setup();
            if case.skip {
                eprintln!("skipped (root)");
                return;
            }
            let idx = case.repo_root.join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = case.run(&[]);
            assert_eq!(
                before,
                ux_file_snapshot(&idx),
                "index must remain unchanged"
            );
        }
    };
    // S-type exact match (5 gates: F class)
    (SExact, [$f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_index:ident], code = $code:expr, $setup:expr) => {
        #[allow(non_snake_case)]
        #[test]
        fn $f_msg() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_msg(&out.stderr, &format!("fatal: {}", case.expected_msg));
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_code() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            ux_assert_refusal_code(&out.stderr, $code);
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_exit() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_stdout() {
            let case: Ux04Case = $setup();
            let out = case.run(&[]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }
        #[allow(non_snake_case)]
        #[test]
        fn $f_index() {
            let case: Ux04Case = $setup();
            let idx = case.repo_root.join(".libra/index");
            let before = ux_file_snapshot(&idx);
            let _ = case.run(&[]);
            assert_eq!(
                before,
                ux_file_snapshot(&idx),
                "index must remain unchanged"
            );
        }
    };
}

fn ux04_case_again_equals() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    fs::write(root.join("--again=file2"), "x\n").unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec![
            "update-index".into(),
            "--add".into(),
            "--again=file2".into(),
        ],
        env: vec![],
        expected_msg: "option `again' takes no value".into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_empty_pathspec_root() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into(), String::new()],
        env: vec![],
        expected_msg:
            "empty string is not a valid pathspec. please use . instead if you meant to match all paths"
                .into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_empty_pathspec_subdir() -> Ux04Case {
    let repo = ux_fixture_a1_dir();
    let root = repo.path().to_path_buf();
    let cwd = root.join("dir1");
    Ux04Case {
        _repo: repo,
        repo_root: root,
        cwd,
        argv: vec![
            "update-index".into(),
            "--force-remove".into(),
            "--again".into(),
            String::new(),
        ],
        env: vec![],
        expected_msg:
            "empty string is not a valid pathspec. please use . instead if you meant to match all paths"
                .into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_missing_without_remove() -> Ux04Case {
    let repo = ux_fixture_a0();
    let root = repo.path().to_path_buf();
    fs::remove_file(root.join("file1")).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![],
        expected_msg: "fatal: cannot stage 'file1': ".into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_remove_again_stat_error() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let is_root = unsafe { libc::geteuid() == 0 };
        let zdir = root.join("zdir");
        fs::create_dir_all(&zdir).unwrap();
        fs::write(zdir.join("f"), "z1\n").unwrap();
        let stage = run_libra_command(&["update-index", "--add", "zdir/f"], &root);
        assert!(stage.status.success());
        fs::write(zdir.join("f"), "z2\n").unwrap();
        if !is_root {
            fs::set_permissions(&zdir, fs::Permissions::from_mode(0o000)).unwrap();
        }
        Ux04Case {
            _repo: repo,
            repo_root: root.clone(),
            cwd: root,
            argv: vec!["update-index".into(), "--remove".into(), "--again".into()],
            env: vec![],
            expected_msg: "fatal: cannot stat 'zdir/f': ".into(),
            expected_hints: vec![],
            restore_chmod: if is_root { None } else { Some(zdir) },
            skip: is_root,
        }
    }
    #[cfg(not(unix))]
    {
        Ux04Case {
            _repo: repo,
            repo_root: root.clone(),
            cwd: root,
            argv: vec!["update-index".into(), "--remove".into(), "--again".into()],
            env: vec![],
            expected_msg: "fatal: cannot stat 'zdir/f': ".into(),
            expected_hints: vec![],
            skip: true,
        }
    }
}

fn ux04_case_partial_failure_atomic() -> Ux04Case {
    let repo = ux_fixture_a0();
    let root = repo.path().to_path_buf();
    fs::write(root.join("file1"), "a\n").unwrap();
    fs::remove_file(root.join("file2")).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![],
        expected_msg: "fatal: cannot stage 'file2': ".into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_prior_op_then_failure() -> Ux04Case {
    let repo = ux_fixture_a0();
    let root = repo.path().to_path_buf();
    fs::write(root.join("extra"), "extra\n").unwrap();
    fs::remove_file(root.join("file2")).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec![
            "update-index".into(),
            "--add".into(),
            "extra".into(),
            "--again".into(),
        ],
        env: vec![],
        expected_msg: "fatal: cannot stage 'file2': ".into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_head_resolve_failpoint() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![(
            "LIBRA_TEST_UPDATE_INDEX_FAIL_HEAD_RESOLVE".into(),
            "1".into(),
        )],
        expected_msg: "failed to resolve HEAD: LIBRA_TEST_UPDATE_INDEX_FAIL_HEAD_RESOLVE failpoint"
            .into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_persist_failure_keeps_index() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![("LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST".into(), "1".into())],
        expected_msg:
            "failed to store object for 'file2': LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST failpoint"
                .into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_positional_persist_failure_keeps_index() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "file2".into()],
        env: vec![("LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST".into(), "1".into())],
        expected_msg:
            "failed to store object for 'file2': LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST failpoint"
                .into(),
        expected_hints: vec![],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_pathspec_bad_magic() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into(), ":(foo)x".into()],
        env: vec![],
        expected_msg: "unsupported pathspec magic 'foo' in ':(foo)x'".into(),
        expected_hints: vec!["use supported magic: top, exclude, icase, literal, glob".into()],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_pathspec_outside() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    let toplevel = stdout_trimmed(&run_libra_command(&["rev-parse", "--show-toplevel"], &root));
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into(), "../x".into()],
        env: vec![],
        expected_msg: format!("pathspec '../x' is outside repository at '{toplevel}'"),
        expected_hints: vec!["all pathspecs must stay within the repository working tree".into()],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_pathspec_invalid_pattern() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into(), ":(glob".into()],
        env: vec![],
        expected_msg: "invalid pathspec pattern ':(glob': missing ')' after pathspec magic".into(),
        expected_hints: vec!["use supported magic: top, exclude, icase, literal, glob".into()],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_head_commit_unreadable() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    let head = ux_rev_parse(&root, "HEAD");
    fs::remove_file(ux_loose_object_path(&root, &head)).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![],
        expected_msg: format!("unable to read HEAD commit {head}"),
        expected_hints: vec![
            "the HEAD objects must be in the local object store; run 'libra fsck' to inspect it"
                .into(),
        ],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_head_tree_unreadable() -> Ux04Case {
    let repo = ux_fixture_a1();
    let root = repo.path().to_path_buf();
    let head = ux_rev_parse(&root, "HEAD");
    let tree = ux_rev_parse(&root, "HEAD^{tree}");
    fs::remove_file(ux_loose_object_path(&root, &tree)).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![],
        expected_msg: format!("unable to read the tree of HEAD commit {head}"),
        expected_hints: vec![
            "the HEAD objects must be in the local object store; run 'libra fsck' to inspect it"
                .into(),
        ],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

fn ux04_case_head_subtree_unreadable() -> Ux04Case {
    let repo = ux_fixture_a1_sub();
    let root = repo.path().to_path_buf();
    let head = ux_rev_parse(&root, "HEAD");
    let subtree = ux_rev_parse(&root, "HEAD:dir1");
    fs::remove_file(ux_loose_object_path(&root, &subtree)).unwrap();
    Ux04Case {
        _repo: repo,
        repo_root: root.clone(),
        cwd: root,
        argv: vec!["update-index".into(), "--again".into()],
        env: vec![],
        expected_msg: format!("unable to read the tree of HEAD commit {head}"),
        expected_hints: vec![
            "the HEAD objects must be in the local object store; run 'libra fsck' to inspect it"
                .into(),
        ],
        #[cfg(unix)]
        restore_chmod: None,
        skip: false,
    }
}

// 3 U/UF families (24 gates)
ux04_refusal_gates!(
    U,
    [
        ux04_again_equals__msg,
        ux04_again_equals__code,
        ux04_again_equals__exit,
        ux04_again_equals__stdout,
        ux04_again_equals__index,
        ux04_again_equals__json,
        ux04_again_equals__machine_lines,
        ux04_again_equals__machine_json
    ],
    ux04_case_again_equals
);
ux04_refusal_gates!(
    UF,
    [
        ux04_empty_pathspec_root__msg,
        ux04_empty_pathspec_root__code,
        ux04_empty_pathspec_root__exit,
        ux04_empty_pathspec_root__stdout,
        ux04_empty_pathspec_root__index,
        ux04_empty_pathspec_root__json,
        ux04_empty_pathspec_root__machine_lines,
        ux04_empty_pathspec_root__machine_json
    ],
    code = "LBR-CLI-003",
    ux04_case_empty_pathspec_root
);
ux04_refusal_gates!(
    UF,
    [
        ux04_empty_pathspec_subdir__msg,
        ux04_empty_pathspec_subdir__code,
        ux04_empty_pathspec_subdir__exit,
        ux04_empty_pathspec_subdir__stdout,
        ux04_empty_pathspec_subdir__index,
        ux04_empty_pathspec_subdir__json,
        ux04_empty_pathspec_subdir__machine_lines,
        ux04_empty_pathspec_subdir__machine_json
    ],
    code = "LBR-CLI-003",
    ux04_case_empty_pathspec_subdir
);

// 7 S families (35 gates)
ux04_refusal_gates!(
    SPrefix,
    [
        ux04_missing_without_remove__msg,
        ux04_missing_without_remove__code,
        ux04_missing_without_remove__exit,
        ux04_missing_without_remove__stdout,
        ux04_missing_without_remove__index
    ],
    code = "LBR-CLI-003",
    ux04_case_missing_without_remove
);
ux04_refusal_gates!(
    SPrefix,
    [
        ux04_remove_again_stat_error__msg,
        ux04_remove_again_stat_error__code,
        ux04_remove_again_stat_error__exit,
        ux04_remove_again_stat_error__stdout,
        ux04_remove_again_stat_error__index
    ],
    code = "LBR-IO-001",
    ux04_case_remove_again_stat_error
);
ux04_refusal_gates!(
    SPrefix,
    [
        ux04_partial_failure_atomic__msg,
        ux04_partial_failure_atomic__code,
        ux04_partial_failure_atomic__exit,
        ux04_partial_failure_atomic__stdout,
        ux04_partial_failure_atomic__index
    ],
    code = "LBR-CLI-003",
    ux04_case_partial_failure_atomic
);
ux04_refusal_gates!(
    SPrefix,
    [
        ux04_prior_op_then_failure__msg,
        ux04_prior_op_then_failure__code,
        ux04_prior_op_then_failure__exit,
        ux04_prior_op_then_failure__stdout,
        ux04_prior_op_then_failure__index
    ],
    code = "LBR-CLI-003",
    ux04_case_prior_op_then_failure
);
ux04_refusal_gates!(
    SExact,
    [
        ux04_head_resolve_failpoint__msg,
        ux04_head_resolve_failpoint__code,
        ux04_head_resolve_failpoint__exit,
        ux04_head_resolve_failpoint__stdout,
        ux04_head_resolve_failpoint__index
    ],
    code = "LBR-REPO-002",
    ux04_case_head_resolve_failpoint
);
ux04_refusal_gates!(
    SExact,
    [
        ux04_persist_failure_keeps_index__msg,
        ux04_persist_failure_keeps_index__code,
        ux04_persist_failure_keeps_index__exit,
        ux04_persist_failure_keeps_index__stdout,
        ux04_persist_failure_keeps_index__index
    ],
    code = "LBR-IO-002",
    ux04_case_persist_failure_keeps_index
);
ux04_refusal_gates!(
    SExact,
    [
        ux04_positional_persist_failure_keeps_index__msg,
        ux04_positional_persist_failure_keeps_index__code,
        ux04_positional_persist_failure_keeps_index__exit,
        ux04_positional_persist_failure_keeps_index__stdout,
        ux04_positional_persist_failure_keeps_index__index
    ],
    code = "LBR-IO-002",
    ux04_case_positional_persist_failure_keeps_index
);

// 6 H families (54 gates)
ux04_refusal_gates!(
    H,
    [
        ux04_pathspec_bad_magic__msg,
        ux04_pathspec_bad_magic__code,
        ux04_pathspec_bad_magic__exit,
        ux04_pathspec_bad_magic__stdout,
        ux04_pathspec_bad_magic__index,
        ux04_pathspec_bad_magic__hint,
        ux04_pathspec_bad_magic__json,
        ux04_pathspec_bad_magic__machine_lines,
        ux04_pathspec_bad_magic__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    ux04_case_pathspec_bad_magic
);
ux04_refusal_gates!(
    H,
    [
        ux04_pathspec_outside__msg,
        ux04_pathspec_outside__code,
        ux04_pathspec_outside__exit,
        ux04_pathspec_outside__stdout,
        ux04_pathspec_outside__index,
        ux04_pathspec_outside__hint,
        ux04_pathspec_outside__json,
        ux04_pathspec_outside__machine_lines,
        ux04_pathspec_outside__machine_json
    ],
    code = "LBR-CLI-003",
    cat = "cli",
    ux04_case_pathspec_outside
);
ux04_refusal_gates!(
    H,
    [
        ux04_pathspec_invalid_pattern__msg,
        ux04_pathspec_invalid_pattern__code,
        ux04_pathspec_invalid_pattern__exit,
        ux04_pathspec_invalid_pattern__stdout,
        ux04_pathspec_invalid_pattern__index,
        ux04_pathspec_invalid_pattern__hint,
        ux04_pathspec_invalid_pattern__json,
        ux04_pathspec_invalid_pattern__machine_lines,
        ux04_pathspec_invalid_pattern__machine_json
    ],
    code = "LBR-CLI-002",
    cat = "cli",
    ux04_case_pathspec_invalid_pattern
);
ux04_refusal_gates!(
    H,
    [
        ux04_head_commit_unreadable__msg,
        ux04_head_commit_unreadable__code,
        ux04_head_commit_unreadable__exit,
        ux04_head_commit_unreadable__stdout,
        ux04_head_commit_unreadable__index,
        ux04_head_commit_unreadable__hint,
        ux04_head_commit_unreadable__json,
        ux04_head_commit_unreadable__machine_lines,
        ux04_head_commit_unreadable__machine_json
    ],
    code = "LBR-REPO-002",
    cat = "repo",
    ux04_case_head_commit_unreadable
);
ux04_refusal_gates!(
    H,
    [
        ux04_head_tree_unreadable__msg,
        ux04_head_tree_unreadable__code,
        ux04_head_tree_unreadable__exit,
        ux04_head_tree_unreadable__stdout,
        ux04_head_tree_unreadable__index,
        ux04_head_tree_unreadable__hint,
        ux04_head_tree_unreadable__json,
        ux04_head_tree_unreadable__machine_lines,
        ux04_head_tree_unreadable__machine_json
    ],
    code = "LBR-REPO-002",
    cat = "repo",
    ux04_case_head_tree_unreadable
);
ux04_refusal_gates!(
    H,
    [
        ux04_head_subtree_unreadable__msg,
        ux04_head_subtree_unreadable__code,
        ux04_head_subtree_unreadable__exit,
        ux04_head_subtree_unreadable__stdout,
        ux04_head_subtree_unreadable__index,
        ux04_head_subtree_unreadable__hint,
        ux04_head_subtree_unreadable__json,
        ux04_head_subtree_unreadable__machine_lines,
        ux04_head_subtree_unreadable__machine_json
    ],
    code = "LBR-REPO-002",
    cat = "repo",
    ux04_case_head_subtree_unreadable
);

// 36 UX-04 success gates
#[test]
fn ux04_no_head_updates_all() {
    let repo = ux_fixture_a0();
    fs::write(repo.path().join("file1"), "a\n").unwrap();
    fs::write(repo.path().join("file2"), "b\n").unwrap();
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b1 = ux_hash_object(repo.path(), "file1");
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {b1} 0\tfile1\n100644 {b2} 0\tfile2")
    );
}

#[test]
fn ux04_verbose_lines() {
    let repo = ux_fixture_a0();
    fs::write(repo.path().join("file1"), "a\n").unwrap();
    fs::write(repo.path().join("file2"), "b\n").unwrap();
    let out = run_libra_command(&["update-index", "--verbose", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "add 'file1'\nadd 'file2'\n"
    );
}

#[test]
fn ux04_remove_again_restages_present() {
    let repo = ux_fixture_a0();
    fs::remove_file(repo.path().join("file1")).unwrap();
    fs::write(repo.path().join("file2"), "hello everybody\n").unwrap();
    let out = run_libra_command(&["update-index", "--remove", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[test]
fn ux04_only_entries_differing_from_head() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {h1} 0\tfile1\n100644 {b2} 0\tfile2")
    );
}

#[test]
fn ux04_trailing_tokens_are_pathspecs() {
    let repo = ux_fixture_a1();
    let before = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    let out = run_libra_command(&["update-index", "--again", "--verbose"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    assert_eq!(after, before);
}

#[test]
fn ux04_double_dash_is_pathspec() {
    let repo = ux_fixture_a1();
    fs::write(repo.path().join("--"), "x\n").unwrap();
    assert!(
        run_libra_command(&["update-index", "--add", "--", "--"], repo.path())
            .status
            .success()
    );
    fs::write(repo.path().join("--"), "y\n").unwrap();
    let out = run_libra_command(&["update-index", "--again", "--", "file2"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b_dash = ux_hash_object(repo.path(), "./--");
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {b_dash} 0\t--\n100644 {h1} 0\tfile1\n100644 {b2} 0\tfile2")
    );
}

#[test]
fn ux04_scoped_skips_unrelated_subtree() {
    let repo = ux_fixture_a1_sub();
    let subtree = ux_rev_parse(repo.path(), "HEAD:dir1");
    fs::remove_file(ux_loose_object_path(repo.path(), &subtree)).unwrap();
    let out = run_libra_command(&["update-index", "--again", "file2"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[test]
fn ux04_scoped_missing_subtree_still_absent() {
    let repo = ux_fixture_a1_sub();
    let subtree = ux_rev_parse(repo.path(), "HEAD:dir1");
    let loose = ux_loose_object_path(repo.path(), &subtree);
    fs::remove_file(&loose).unwrap();
    let out = run_libra_command(&["update-index", "--again", "file2"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !loose.exists(),
        "HEAD:dir1 loose object must remain absent after scoped --again"
    );
}

#[test]
fn ux04_remote_control_contacts_endpoint() {
    let repo = ux_fixture_a1();
    let tree = ux_rev_parse(repo.path(), "HEAD^{tree}");
    fs::remove_file(ux_loose_object_path(repo.path(), &tree)).unwrap();
    let server = UxCountingServer::start();
    let _ =
        super::run_libra_command_with_env(&["ls-tree", "HEAD"], repo.path(), &server.env_pairs());
    assert!(
        server.hits() > 0,
        "positive control: ls-tree HEAD must contact tiered remote endpoint"
    );
}

#[test]
fn ux04_again_skips_remote_endpoint() {
    let repo = ux_fixture_a1();
    let tree = ux_rev_parse(repo.path(), "HEAD^{tree}");
    fs::remove_file(ux_loose_object_path(repo.path(), &tree)).unwrap();
    let server = UxCountingServer::start();
    let out = super::run_libra_command_with_env(
        &["update-index", "--again"],
        repo.path(),
        &server.env_pairs(),
    );
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        server.hits(),
        0,
        "update-index --again must never query remote endpoint for HEAD objects"
    );
}

#[test]
fn ux04_trailing_machine_is_literal() {
    let repo = ux_fixture_a1();
    let toplevel = stdout_trimmed(&run_libra_command(
        &["rev-parse", "--show-toplevel"],
        repo.path(),
    ));
    let out = run_libra_command(
        &["update-index", "--again", "--machine", "../x"],
        repo.path(),
    );
    ux_assert_refusal_msg(
        &out.stderr,
        &format!("fatal: pathspec '../x' is outside repository at '{toplevel}'"),
    );
}

#[test]
fn ux04_trailing_json_is_literal() {
    let repo = ux_fixture_a1();
    let toplevel = stdout_trimmed(&run_libra_command(
        &["rev-parse", "--show-toplevel"],
        repo.path(),
    ));
    let out = run_libra_command(&["update-index", "--again", "--json", "../x"], repo.path());
    ux_assert_refusal_msg(
        &out.stderr,
        &format!("fatal: pathspec '../x' is outside repository at '{toplevel}'"),
    );
}

#[test]
fn ux04_outside_repo_trailing_machine_human() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(&["update-index", "--again", "--machine"], dir.path());
    ux_assert_refusal_msg(
        &out.stderr,
        "fatal: not a libra repository (or any of the parent directories): .libra",
    );
}

#[test]
fn ux04_outside_repo_global_machine_control() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(&["--machine", "update-index", "--again"], dir.path());
    let text = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        text.lines().count(),
        1,
        "global --machine must render 1 line:\n{text}"
    );
}

#[test]
fn ux04_trailing_machine_success_stdout_empty() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--again", "--machine"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn ux04_again_local_head_no_remote() {
    let repo = ux_fixture_a1();
    assert!(
        run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path())
            .status
            .success()
    );
    let server = UxCountingServer::start();
    let out = super::run_libra_command_with_env(
        &["update-index", "--again"],
        repo.path(),
        &server.env_pairs(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(server.hits(), 0, "local HEAD check must not contact remote");
}

#[test]
fn ux04_again_stages_under_tiered_config() {
    let repo = ux_fixture_a1();
    let server = UxCountingServer::start();
    let out = super::run_libra_command_with_env(
        &["update-index", "--again"],
        repo.path(),
        &server.env_pairs(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[test]
fn ux04_positional_stages_under_tiered_config() {
    let repo = ux_fixture_a1();
    let server = UxCountingServer::start();
    let out = super::run_libra_command_with_env(
        &["update-index", "file2"],
        repo.path(),
        &server.env_pairs(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[test]
fn ux04_again_persists_evicted_blob() {
    let repo = ux_fixture_a1();
    let b2 = ux_hash_object(repo.path(), "file2");
    let out = super::run_libra_command_with_env(
        &["update-index", "--again"],
        repo.path(),
        &[("LIBRA_TEST_UPDATE_INDEX_EVICT_BLOB", "1")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!("update-index test: persisted {b2}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr.lines().filter(|line| *line == expected).count();
    assert_eq!(
        matches, 1,
        "expected exact line {expected:?} in stderr:\n{stderr}"
    );
}

#[test]
fn ux04_positional_persists_evicted_blob() {
    let repo = ux_fixture_a1();
    let b2 = ux_hash_object(repo.path(), "file2");
    let out = super::run_libra_command_with_env(
        &["update-index", "file2"],
        repo.path(),
        &[("LIBRA_TEST_UPDATE_INDEX_EVICT_BLOB", "1")],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!("update-index test: persisted {b2}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr.lines().filter(|line| *line == expected).count();
    assert_eq!(
        matches, 1,
        "expected exact line {expected:?} in stderr:\n{stderr}"
    );
}

#[test]
fn ux04_bare_color_again_restages() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--color", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[test]
fn ux04_bare_color_outside_repo_human() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(
        &["--color", "update-index", "--again", "--machine"],
        dir.path(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line == "Error-Code: LBR-REPO-001"),
        "expected human rendering with Error-Code: LBR-REPO-001, got:\n{stderr}"
    );
}

#[test]
fn ux04_bare_json_before_again() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--json", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON on stdout");
    assert_eq!(json["data"]["updated"], 1);
}

#[test]
fn ux04_cacheinfo_operand_again_machine() {
    let repo = ux_fixture_a1();
    let oid = ux_hash_object(repo.path(), "file1");
    let out = run_libra_command(
        &[
            "update-index",
            "--cacheinfo",
            "--again",
            &oid,
            "file",
            "--machine",
        ],
        repo.path(),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().count(),
        1,
        "expected 1-line machine rendering:\n{stderr}"
    );
}

#[test]
fn ux04_subdir_defaults_to_cwd() {
    let repo = ux_fixture_a1_dir();
    let staged_f2 = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "file2"],
        repo.path(),
    ));
    let out = run_libra_command(&["update-index", "--again"], &repo.path().join("dir1"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b3 = ux_hash_object(repo.path(), "dir1/file3");
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {b3} 0\tdir1/file3\n100644 {h1} 0\tfile1\n{staged_f2}")
    );
}

#[test]
fn ux04_subdir_relative_pathspec() {
    let repo = ux_fixture_a1_dir();
    let staged_f2 = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "file2"],
        repo.path(),
    ));
    let out = run_libra_command(
        &["update-index", "--again", "file3"],
        &repo.path().join("dir1"),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b3 = ux_hash_object(repo.path(), "dir1/file3");
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {b3} 0\tdir1/file3\n100644 {h1} 0\tfile1\n{staged_f2}")
    );
}

#[test]
fn ux04_pathspec_directory() {
    let repo = ux_fixture_a1_dir();
    let staged_f2 = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "file2"],
        repo.path(),
    ));
    let out = run_libra_command(&["update-index", "--again", "dir1/"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b3 = ux_hash_object(repo.path(), "dir1/file3");
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {b3} 0\tdir1/file3\n100644 {h1} 0\tfile1\n{staged_f2}")
    );
}

#[test]
fn ux04_chmod_not_applied() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--chmod=+x", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {b2} 0\tfile2"));
}

#[cfg(unix)]
#[test]
fn ux04_mode_only_change_restaged() {
    let repo = ux_fixture_a1();
    fs::write(repo.path().join("file2"), "goodbye people\n").unwrap();
    assert!(
        run_libra_command(&["update-index", "file2"], repo.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["update-index", "--chmod=+x", "file2"], repo.path())
            .status
            .success()
    );
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let h2 = ux_rev_parse(repo.path(), "HEAD:file2");
    let ls = run_libra_command(&["ls-files", "-s", "--", "file2"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {h2} 0\tfile2"));
}

#[test]
fn ux04_unmerged_entries_skipped() {
    let repo = ux_fixture_a1();
    let b1 = ux_hash_object(repo.path(), "file1");
    let stdin = format!("100644 {b1} 1\tconf\n100644 {b1} 2\tconf\n");
    assert!(
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &stdin)
            .status
            .success()
    );
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!(
            "100644 {b1} 1\tconf\n100644 {b1} 2\tconf\n100644 {h1} 0\tfile1\n100644 {b2} 0\tfile2"
        )
    );
}

#[test]
fn ux04_mixed_stage_entry_restaged() {
    let repo = ux_fixture_a1();
    fs::write(repo.path().join("mix"), "m1\n").unwrap();
    let m1 = ux_hash_object(repo.path(), "mix");
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let stdin = format!("100644 {m1} 0\tmix\n100644 {h1} 2\tmix\n");
    assert!(
        run_libra_command_with_stdin(&["update-index", "--index-info"], repo.path(), &stdin)
            .status
            .success()
    );
    fs::write(repo.path().join("mix"), "m2\n").unwrap();
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let m2 = ux_hash_object(repo.path(), "mix");
    let ls = run_libra_command(&["ls-files", "-s", "--", "mix"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {m2} 0\tmix"),
        "DEFER-UX-04: staging stage-0 resolves/removes higher stages matching Git"
    );
}

#[test]
fn ux04_skip_worktree_entry_kept() {
    let repo = ux_fixture_a1();
    assert!(
        run_libra_command(&["update-index", "--skip-worktree", "file2"], repo.path())
            .status
            .success()
    );
    let before = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "file2"],
        repo.path(),
    ));
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "file2"],
        repo.path(),
    ));
    assert_eq!(after, before);
}

#[test]
fn ux04_intent_to_add_restaged() {
    let repo = ux_fixture_a1();
    fs::write(repo.path().join("new"), "n\n").unwrap();
    assert!(
        run_libra_command(&["add", "-N", "new"], repo.path())
            .status
            .success()
    );
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(ux03_status_line(&repo, "new"), "A  new");
}

#[test]
fn ux04_json_counts() {
    let repo = ux_fixture_a0();
    fs::write(repo.path().join("file1"), "a\n").unwrap();
    fs::write(repo.path().join("file2"), "b\n").unwrap();
    let out = run_libra_command(&["--json", "update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON on stdout");
    assert_eq!(json["data"]["updated"], 2);
}

#[test]
fn ux04_detached_head() {
    let repo = ux_fixture_a1_det();
    let out = run_libra_command(&["update-index", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let b2 = ux_hash_object(repo.path(), "file2");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {h1} 0\tfile1\n100644 {b2} 0\tfile2")
    );
}

#[test]
fn ux04_force_remove_again() {
    let repo = ux_fixture_a1();
    let out = run_libra_command(&["update-index", "--force-remove", "--again"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let h1 = ux_rev_parse(repo.path(), "HEAD:file1");
    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(stdout_trimmed(&ls), format!("100644 {h1} 0\tfile1"));
}

#[test]
fn ux04_again_nested_sibling_directories() {
    let repo = ux_fixture_a0();
    let p = repo.path();
    assert!(
        run_libra_command(&["config", "user.name", "UX Tester"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "ux@example.com"], p)
            .status
            .success()
    );
    fs::create_dir_all(p.join("a/b")).unwrap();
    fs::create_dir_all(p.join("a/c")).unwrap();
    fs::create_dir_all(p.join("d/e")).unwrap();
    fs::write(p.join("a/b/f1"), "v1\n").unwrap();
    fs::write(p.join("a/b/f2"), "v1\n").unwrap();
    fs::write(p.join("a/c/f3"), "v1\n").unwrap();
    fs::write(p.join("d/e/f4"), "v1\n").unwrap();
    let add_out = run_libra_command(&["add", "a/b/f1", "a/b/f2", "a/c/f3", "d/e/f4"], p);
    assert!(
        add_out.status.success(),
        "{}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let commit_out = run_libra_command(&["commit", "-m", "nested", "--no-verify"], p);
    assert!(
        commit_out.status.success(),
        "{}",
        String::from_utf8_lossy(&commit_out.stderr)
    );

    // Stage changes in two sibling subtrees (`a/b/f2` and `d/e/f4`), leave
    // `a/b/f1` and `a/c/f3` matching HEAD in the index, then modify all four in
    // the working tree. `--again` must re-stage ONLY the two entries that
    // differed from HEAD in the index.
    fs::write(p.join("a/b/f2"), "v2\n").unwrap();
    fs::write(p.join("d/e/f4"), "v2\n").unwrap();
    let stage_out = run_libra_command(&["add", "a/b/f2", "d/e/f4"], p);
    assert!(
        stage_out.status.success(),
        "{}",
        String::from_utf8_lossy(&stage_out.stderr)
    );
    fs::write(p.join("a/b/f1"), "wt-only\n").unwrap();
    fs::write(p.join("a/b/f2"), "v3\n").unwrap();
    fs::write(p.join("a/c/f3"), "wt-only\n").unwrap();
    fs::write(p.join("d/e/f4"), "v3\n").unwrap();

    let out = run_libra_command(&["update-index", "--again"], p);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let h_ab1 = ux_rev_parse(p, "HEAD:a/b/f1");
    let h_ac3 = ux_rev_parse(p, "HEAD:a/c/f3");
    let b_ab2 = ux_hash_object(p, "a/b/f2");
    let b_de4 = ux_hash_object(p, "d/e/f4");
    let ls = run_libra_command(&["ls-files", "-s", "--", "a", "d"], p);
    assert_eq!(
        stdout_trimmed(&ls),
        format!(
            "100644 {h_ab1} 0\ta/b/f1\n100644 {b_ab2} 0\ta/b/f2\n100644 {h_ac3} 0\ta/c/f3\n100644 {b_de4} 0\td/e/f4"
        )
    );
}

// ---------------------------------------------------------------------------
// Issue #540 UX-07: `--verbose` reports `--cacheinfo` entries (6 gates)
// ---------------------------------------------------------------------------

#[test]
fn ux07_verbose_legacy() {
    let fx = ux_fixture_base();
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--verbose",
            "--cacheinfo",
            "100644",
            &fx.oid,
            "elif",
        ],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_legacy failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "add 'elif'\n");
}

#[test]
fn ux07_verbose_comma() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},elif2", fx.oid);
    let out = run_libra_command(
        &["update-index", "--add", "--verbose", "--cacheinfo", &spec],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_comma failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "add 'elif2'\n");
}

#[test]
fn ux07_verbose_after_flag_only() {
    let fx = ux_fixture_base();
    let spec1 = format!("100644,{},q1", fx.oid);
    let spec2 = format!("100644,{},q2", fx.oid);
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &spec1,
            "--verbose",
            "--cacheinfo",
            &spec2,
        ],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_after_flag_only failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "add 'q2'\n");
}

#[test]
fn ux07_verbose_json_stdout() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},j1", fx.oid);
    let out = run_libra_command(
        &[
            "--json",
            "update-index",
            "--add",
            "--verbose",
            "--cacheinfo",
            &spec,
        ],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_json_stdout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout must parse as a single JSON value ({err}): {:?}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(parsed["ok"], true);
}

#[test]
fn ux07_verbose_machine_stdout() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},j2", fx.oid);
    let out = run_libra_command(
        &[
            "--machine",
            "update-index",
            "--add",
            "--verbose",
            "--cacheinfo",
            &spec,
        ],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_machine_stdout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|err| {
        panic!(
            "stdout must parse as a single JSON value ({err}): {:?}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert_eq!(parsed["ok"], true);
}

#[test]
fn ux07_verbose_quiet_stdout() {
    let fx = ux_fixture_base();
    let spec = format!("100644,{},j3", fx.oid);
    let out = run_libra_command(
        &[
            "-q",
            "update-index",
            "--add",
            "--verbose",
            "--cacheinfo",
            &spec,
        ],
        fx.repo.path(),
    );
    assert!(
        out.status.success(),
        "ux07_verbose_quiet_stdout failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "stdout under -q must be 0 bytes, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-32): `update-index` core.fileMode `-c` override acceptance
// ---------------------------------------------------------------------------

#[test]
fn cfg32_update_index_mode() {
    #[cfg(unix)]
    use super::assert_cli_success;
    use super::create_committed_repo_via_cli;

    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Invalid core.fileMode fails closed.
    let invalid = run_libra_command(
        &["-c", "core.fileMode=notabool", "update-index", "--refresh"],
        root,
    );
    assert_eq!(
        invalid.status.code(),
        Some(129),
        "invalid core.fileMode must fail update-index closed; stderr={}",
        String::from_utf8_lossy(&invalid.stderr)
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // 1. `-c core.fileMode=false` records new executable path as 100644.
        let exec_a = root.join("ux_false.sh");
        std::fs::write(&exec_a, "#!/bin/sh\necho a\n").expect("write ux_false.sh");
        std::fs::set_permissions(&exec_a, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_cli_success(
            &run_libra_command(
                &[
                    "-c",
                    "core.fileMode=false",
                    "update-index",
                    "--add",
                    "ux_false.sh",
                ],
                root,
            ),
            "-c core.fileMode=false update-index --add",
        );
        let stage_a = run_libra_command(&["ls-files", "--stage", "ux_false.sh"], root);
        assert_cli_success(&stage_a, "ls-files --stage ux_false.sh");
        assert!(
            String::from_utf8_lossy(&stage_a.stdout).starts_with("100644 "),
            "expected 100644 under -c core.fileMode=false, got: {}",
            String::from_utf8_lossy(&stage_a.stdout)
        );

        // 2. Explicit `--cacheinfo 100755,...` still takes precedence under `-c core.fileMode=false`.
        let hash_out = run_libra_command(&["hash-object", "-w", "ux_false.sh"], root);
        assert_cli_success(&hash_out, "hash-object -w");
        let oid = String::from_utf8_lossy(&hash_out.stdout).trim().to_string();
        let spec = format!("100755,{oid},ux_explicit.sh");
        assert_cli_success(
            &run_libra_command(
                &[
                    "-c",
                    "core.fileMode=false",
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &spec,
                ],
                root,
            ),
            "-c core.fileMode=false update-index --cacheinfo 100755",
        );
        let stage_explicit = run_libra_command(&["ls-files", "--stage", "ux_explicit.sh"], root);
        assert_cli_success(&stage_explicit, "ls-files --stage ux_explicit.sh");
        assert!(
            String::from_utf8_lossy(&stage_explicit.stdout).starts_with("100755 "),
            "explicit --cacheinfo mode must not be masked by -c core.fileMode=false, got: {}",
            String::from_utf8_lossy(&stage_explicit.stdout)
        );

        // 3. Persisted `core.fileMode=false` is overridden by `-c core.filemode=true`.
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
            "persist core.fileMode=false",
        );
        let exec_b = root.join("ux_true.sh");
        std::fs::write(&exec_b, "#!/bin/sh\necho b\n").expect("write ux_true.sh");
        std::fs::set_permissions(&exec_b, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_cli_success(
            &run_libra_command(
                &[
                    "-c",
                    "core.filemode=true",
                    "update-index",
                    "--add",
                    "ux_true.sh",
                ],
                root,
            ),
            "-c core.filemode=true update-index --add",
        );
        let stage_b = run_libra_command(&["ls-files", "--stage", "ux_true.sh"], root);
        assert_cli_success(&stage_b, "ls-files --stage ux_true.sh");
        assert!(
            String::from_utf8_lossy(&stage_b.stdout).starts_with("100755 "),
            "expected 100755 under -c core.filemode=true, got: {}",
            String::from_utf8_lossy(&stage_b.stdout)
        );
    }
}

// ---------------------------------------------------------------------------
// PLM-05 (#540) + GAW-09 (#918): --assume-unchanged / --no-assume-unchanged,
// distinct --really-refresh, --unresolve, and DEFER-UX-03..09 residuals
// ---------------------------------------------------------------------------

#[test]
fn plm05_assume_unchanged_mark_clear_status_and_errors() {
    use super::{assert_cli_success, configure_identity_via_cli};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    write_and_commit(root, "a.txt", "original\n");
    write_and_commit(root, "b.txt", "keep\n");
    fs::write(root.join("untracked.txt"), "u\n").expect("write untracked");

    // 1. Mark with `--assume-unchanged` (with `--verbose` line).
    let mark = run_libra_command(
        &["update-index", "--verbose", "--assume-unchanged", "a.txt"],
        root,
    );
    assert_cli_success(&mark, "mark --assume-unchanged");
    assert_eq!(
        String::from_utf8_lossy(&mark.stdout).trim(),
        "assume-unchanged 'a.txt'"
    );
    assert_eq!(assume_valid_paths(root), vec!["a.txt"]);

    // 2. Worktree modifications & deletions on an assume-unchanged file are ignored by `status`
    //    and plain `update-index` (while `--verbose a.txt` emits `add 'a.txt'`, DEFER-UX-08).
    fs::write(root.join("a.txt"), "modified in worktree\n").expect("modify a.txt");
    let st = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&st, "status --short with modified assume-unchanged");
    let st_out = String::from_utf8_lossy(&st.stdout);
    assert!(
        !st_out.contains("a.txt"),
        "status must treat modified assume-unchanged entry as clean, got:\n{st_out}"
    );

    let plain_upd = run_libra_command(&["update-index", "--verbose", "a.txt"], root);
    assert_cli_success(
        &plain_upd,
        "plain update-index --verbose on assume-unchanged",
    );
    assert_eq!(
        String::from_utf8_lossy(&plain_upd.stdout).trim(),
        "add 'a.txt'"
    );
    // Index content must NOT have been restaged from worktree.
    let diff_cached = run_libra_command(&["diff", "--cached"], root);
    assert_cli_success(&diff_cached, "diff --cached");
    assert!(
        diff_cached.stdout.is_empty(),
        "plain update-index must not restage assume-unchanged edits"
    );

    // 3. Clearing with `--no-assume-unchanged` makes worktree edits visible again.
    let unmark = run_libra_command(
        &[
            "update-index",
            "--verbose",
            "--no-assume-unchanged",
            "a.txt",
        ],
        root,
    );
    assert_cli_success(&unmark, "unmark --no-assume-unchanged");
    assert_eq!(
        String::from_utf8_lossy(&unmark.stdout).trim(),
        "no-assume-unchanged 'a.txt'"
    );
    assert!(assume_valid_paths(root).is_empty());
    let st_after = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&st_after, "status after unmark");
    assert!(
        String::from_utf8_lossy(&st_after.stdout).contains(" M a.txt"),
        "expected modified a.txt after clearing CE_VALID, got:\n{}",
        String::from_utf8_lossy(&st_after.stdout)
    );

    // 4. Untracked / missing paths fail closed with exit 128 and persist no earlier marks.
    for flag in ["--assume-unchanged", "--no-assume-unchanged"] {
        let out = run_libra_command(&["update-index", flag, "untracked.txt"], root);
        assert_eq!(out.status.code(), Some(128), "{flag} untracked exits 128");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Unable to mark file untracked.txt"),
            "stderr mismatch for {flag}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let mixed = run_libra_command(
        &[
            "update-index",
            "--assume-unchanged",
            "b.txt",
            "untracked.txt",
        ],
        root,
    );
    assert_eq!(mixed.status.code(), Some(128));
    assert!(
        assume_valid_paths(root).is_empty(),
        "failed multi-path mark must not persist earlier marks"
    );
}

#[test]
fn plm05_unresolve_restores_conflict_stages_from_journal_and_merge_head() {
    use super::{assert_cli_success, configure_identity_via_cli};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);

    write_and_commit(root, "f.txt", "base\n");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch -c side",
    );
    write_and_commit(root, "f.txt", "theirs\n");
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    write_and_commit(root, "f.txt", "ours\n");

    let merge_out = run_libra_command(&["merge", "side"], root);
    assert!(!merge_out.status.success(), "merge must conflict on f.txt");
    let before_unmerged = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], root));
    assert_eq!(
        before_unmerged.lines().count(),
        3,
        "expected 3 conflict stages before resolve:\n{before_unmerged}"
    );

    // Path 1: Resolve via `libra add` (writes resolve-undo journal) then `--unresolve`.
    fs::write(root.join("f.txt"), "resolved\n").expect("write resolved");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], root),
        "resolve via add",
    );
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-u"], root)).is_empty(),
        "conflict must be resolved after add"
    );
    let unres1 = run_libra_command(&["update-index", "--unresolve", "f.txt"], root);
    assert_cli_success(&unres1, "update-index --unresolve via journal");
    let after_unres1 = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], root));
    assert_eq!(
        after_unres1, before_unmerged,
        "--unresolve must restore exact stages 1/2/3"
    );

    // Path 2: Resolve via `update-index` (removing resolve-undo journal afterwards) to
    // exercise MERGE_HEAD tree-reconstruction fallback.
    assert_cli_success(
        &run_libra_command(&["update-index", "f.txt"], root),
        "DEFER-UX-04: positional update-index resolves unmerged without --add",
    );
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-u"], root)).is_empty(),
        "positional update-index must clear stages 1..=3"
    );
    let journal = root.join(".libra/index.resolve-undo");
    if journal.exists() {
        fs::remove_file(&journal).expect("remove journal to test MERGE_HEAD fallback");
    }
    let unres2 = run_libra_command(&["update-index", "--unresolve", "f.txt"], root);
    assert_cli_success(&unres2, "update-index --unresolve via MERGE_HEAD fallback");
    let after_unres2 = stdout_trimmed(&run_libra_command(&["ls-files", "-u"], root));
    assert_eq!(
        after_unres2, before_unmerged,
        "MERGE_HEAD fallback must restore exact stages 1/2/3"
    );

    // Path 3: When not merging and no resolve-undo exists, `--unresolve` fails cleanly (exit 128).
    let clean_repo = init_repo();
    configure_identity_via_cli(clean_repo.path());
    write_and_commit(clean_repo.path(), "plain.txt", "p\n");
    let fail = run_libra_command(
        &["update-index", "--unresolve", "plain.txt"],
        clean_repo.path(),
    );
    assert_eq!(
        fail.status.code(),
        Some(128),
        "expected exit 128 when unresolve metadata unavailable, stderr:\n{}",
        String::from_utf8_lossy(&fail.stderr)
    );
}

#[test]
fn plm05_defer_ux_03_to_09_residuals() {
    use super::{assert_cli_success, configure_identity_via_cli, run_libra_command_with_env};

    let repo = init_repo();
    let root = repo.path();
    configure_identity_via_cli(root);
    fs::create_dir_all(root.join("sub")).expect("mkdir sub");
    write_and_commit(root, "top.txt", "v1\n");
    write_and_commit(root, "sub/child.txt", "c1\n");

    // DEFER-UX-03: `-g` short alias for `--again`.
    fs::write(root.join("top.txt"), "v2\n").expect("write v2");
    assert_cli_success(&run_libra_command(&["add", "top.txt"], root), "stage v2");
    fs::write(root.join("top.txt"), "v3\n").expect("write v3");
    let short_g = run_libra_command(&["update-index", "--verbose", "-g"], root);
    assert_cli_success(&short_g, "update-index -g");
    assert_eq!(stdout_trimmed(&short_g), "add 'top.txt'");
    assert_eq!(
        ux_hash_object(root, "top.txt"),
        stdout_trimmed(&run_libra_command(&["ls-files", "-s", "top.txt"], root))
            .split_whitespace()
            .nth(1)
            .expect("oid")
    );

    // DEFER-UX-05: CWD-relative positional path inside subdirectory.
    fs::write(root.join("sub/child.txt"), "c2\n").expect("modify sub/child.txt");
    let sub_upd = run_libra_command(
        &["update-index", "--verbose", "child.txt"],
        &root.join("sub"),
    );
    assert_cli_success(&sub_upd, "cwd-relative update-index from sub/");
    assert_eq!(stdout_trimmed(&sub_upd), "add 'sub/child.txt'");

    // DEFER-UX-04: `--cacheinfo` clears skip-worktree & assume-unchanged and higher stages.
    let oid = ux_hash_object(root, "top.txt");
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "top.txt"], root),
        "mark skip-worktree",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "top.txt"], root),
        "mark assume-unchanged",
    );
    let ci_spec = format!("100644,{oid},top.txt");
    assert_cli_success(
        &run_libra_command(&["update-index", "--cacheinfo", &ci_spec], root),
        "--cacheinfo clears flags",
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-v", "top.txt"], root)),
        "H top.txt",
        "--cacheinfo must clear skip-worktree and assume-unchanged"
    );

    // DEFER-UX-06 & DEFER-UX-07: `--index-info` normalizes `100600`/`0644` modes and rejects `./` & `.git/`.
    let ii_input = format!(
        "100600 {oid}\tnorm600.txt\n0644 {oid}\tnorm644.txt\n100644 {oid}\t./bad.txt\n100644 {oid}\t.git/x\n"
    );
    let ii_out = run_libra_command_with_stdin(&["update-index", "--index-info"], root, &ii_input);
    assert_cli_success(&ii_out, "--index-info mode norm & verify_path");
    let ii_err = String::from_utf8_lossy(&ii_out.stderr);
    assert!(
        ii_err.contains("Ignoring path ./bad.txt"),
        "stderr:\n{ii_err}"
    );
    assert!(ii_err.contains("Ignoring path .git/x"), "stderr:\n{ii_err}");
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-s", "norm600.txt"], root))
            .starts_with("100644 ")
    );
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-s", "norm644.txt"], root))
            .starts_with("100644 ")
    );

    // DEFER-UX-08: `--verbose` on an already skip-worktree entry prints `add '<path>'`.
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "top.txt"], root),
        "mark skip-worktree again",
    );
    let sw_verbose = run_libra_command(&["update-index", "--verbose", "top.txt"], root);
    assert_cli_success(&sw_verbose, "--verbose on skip-worktree entry");
    assert_eq!(stdout_trimmed(&sw_verbose), "add 'top.txt'");

    // DEFER-UX-09: `GIT_ALLOW_NULL_SHA1=1` allows writing a null OID with warning on stderr.
    let zero_oid = "0".repeat(oid.len());
    let null_spec = format!("100644,{zero_oid},null_allowed.txt");
    let allow_out = run_libra_command_with_env(
        &["update-index", "--add", "--cacheinfo", &null_spec],
        root,
        &[("GIT_ALLOW_NULL_SHA1", "1")],
    );
    assert_cli_success(&allow_out, "GIT_ALLOW_NULL_SHA1=1");
    assert!(
        String::from_utf8_lossy(&allow_out.stderr).contains("warning: cache entry has null sha1"),
        "expected warning on stderr, got:\n{}",
        String::from_utf8_lossy(&allow_out.stderr)
    );
}
