//! Integration tests for `libra read-tree`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

fn stdout_trimmed(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[test]
fn read_tree_head_replaces_the_index() {
    let repo = create_committed_repo_via_cli();

    // The committed index's tree.
    let head_tree = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(head_tree.status.code(), Some(0));
    let head_tree = stdout_trimmed(&head_tree);

    // Dirty the index with a new staged file.
    fs::write(repo.path().join("extra.txt"), "extra").unwrap();
    let add = run_libra_command(&["add", "extra.txt"], repo.path());
    assert!(
        add.status.success(),
        "{}",
        String::from_utf8_lossy(&add.stderr)
    );
    let dirty = stdout_trimmed(&run_libra_command(&["write-tree"], repo.path()));
    assert_ne!(dirty, head_tree, "staging a file changes the index tree");

    // read-tree HEAD resets the index back to HEAD's tree.
    let read = run_libra_command(&["read-tree", "HEAD"], repo.path());
    assert_eq!(
        read.status.code(),
        Some(0),
        "read-tree HEAD failed: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    let restored = stdout_trimmed(&run_libra_command(&["write-tree"], repo.path()));
    assert_eq!(
        restored, head_tree,
        "read-tree HEAD restores the committed tree"
    );
}

#[test]
fn read_tree_by_explicit_tree_id() {
    let repo = create_committed_repo_via_cli();
    let tree_id = stdout_trimmed(&run_libra_command(&["write-tree"], repo.path()));

    // Stage a change, then read the captured tree id back.
    fs::write(repo.path().join("more.txt"), "more").unwrap();
    run_libra_command(&["add", "more.txt"], repo.path());
    let read = run_libra_command(&["read-tree", &tree_id], repo.path());
    assert_eq!(
        read.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["write-tree"], repo.path())),
        tree_id,
        "reading a tree id restores that exact tree"
    );
}

#[test]
fn read_tree_json_reports_tree_and_entry_count() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["--json", "read-tree", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let json = super::parse_json_stdout(&out);
    assert_eq!(json["data"]["tree"].as_str().map(str::len), Some(40));
    assert!(
        json["data"]["entries"].as_u64().is_some_and(|n| n >= 1),
        "HEAD has at least one entry: {json}"
    );
}

#[test]
fn read_tree_invalid_treeish_is_an_error() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["read-tree", "no-such-ref"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "an invalid tree-ish is fatal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn read_tree_missing_argument_is_a_usage_error() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["read-tree"], repo.path());
    assert!(
        !out.status.success(),
        "read-tree requires a tree-ish argument"
    );
}

#[test]
fn read_tree_outside_repository_is_an_error() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(&["read-tree", "HEAD"], dir.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "read-tree outside a repository is fatal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #543 RT-01: single-tree `read-tree --reset` index semantics
// ---------------------------------------------------------------------------

fn rt01_snapshot_worktree(root: &std::path::Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let name = entry.file_name();
            if name == ".libra" || name == ".libra-test-home" {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let ft = entry.file_type().unwrap();
            if ft.is_dir() {
                stack.push(path);
            } else {
                out.push((rel, fs::read(&path).unwrap()));
            }
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn rt01_two_commit_repo() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    super::configure_identity_via_cli(repo.path());

    fs::write(repo.path().join("a.txt"), "a1\n").unwrap();
    fs::write(repo.path().join("s.txt"), "s1\n").unwrap();
    super::assert_cli_success(
        &run_libra_command(&["add", "a.txt", "s.txt"], repo.path()),
        "add c1",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], repo.path()));

    fs::write(repo.path().join("a.txt"), "a2\n").unwrap();
    fs::write(repo.path().join("s.txt"), "s2\n").unwrap();
    fs::write(repo.path().join("extra.txt"), "extra2\n").unwrap();
    super::assert_cli_success(
        &run_libra_command(&["add", "a.txt", "s.txt", "extra.txt"], repo.path()),
        "add c2",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], repo.path()),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], repo.path()));
    (repo, c1, c2)
}

#[test]
fn rt01_reset_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_a = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:a.txt")],
        repo.path(),
    ));
    let expected_s = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:s.txt")],
        repo.path(),
    ));

    let out = run_libra_command(&["read-tree", "--reset", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "read-tree --reset must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "text mode must be silent");

    let ls = run_libra_command(&["ls-files", "-s"], repo.path());
    assert_eq!(
        stdout_trimmed(&ls),
        format!("100644 {expected_a} 0\ta.txt\n100644 {expected_s} 0\ts.txt")
    );
}

#[test]
fn rt01_worktree_unchanged() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "local-dirty\n").unwrap();
    fs::write(repo.path().join("untracked.txt"), "keep-me\n").unwrap();
    let before = rt01_snapshot_worktree(repo.path());

    let out = run_libra_command(&["read-tree", "--reset", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = rt01_snapshot_worktree(repo.path());
    assert_eq!(
        before, after,
        "reset-only read-tree must not touch working tree files"
    );
}

#[test]
fn rt01_unmerged() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let oid = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:a.txt")],
        repo.path(),
    ));

    // Inject unmerged stages 1/2/3 for a.txt and an extra unmerged-only path.
    let index_info = format!(
        "0 {oid}\ta.txt\n100644 {oid} 1\ta.txt\n100644 {oid} 2\ta.txt\n100644 {oid} 3\ta.txt\n100644 {oid} 1\tconflict_only.txt\n"
    );
    let inject = super::run_libra_command_with_stdin(
        &["update-index", "--index-info"],
        repo.path(),
        &index_info,
    );
    assert_eq!(inject.status.code(), Some(0));
    assert!(
        !stdout_trimmed(&run_libra_command(&["ls-files", "-u"], repo.path())).is_empty(),
        "fixture must contain unmerged stages before --reset"
    );

    let out = run_libra_command(&["read-tree", "--reset", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-u"], repo.path())).is_empty(),
        "read-tree --reset must clear all unmerged stages 1/2/3"
    );
    let ls = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    assert!(ls.contains(&format!("100644 {oid} 0\ta.txt")));
    assert!(!ls.contains("conflict_only.txt"));
}

#[test]
fn rt01_intent_to_add() {
    let (repo, c1, c2) = rt01_two_commit_repo();

    // Case A: intent-to-add path NOT in target tree (c1) is dropped.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", &c1], repo.path()),
        "load c1",
    );
    fs::write(repo.path().join("ita.txt"), "ita\n").unwrap();
    super::assert_cli_success(
        &run_libra_command(&["add", "-N", "ita.txt"], repo.path()),
        "add -N",
    );
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", &c1], repo.path()),
        "reset c1 drops absent ita",
    );
    let idx_a = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index");
    assert!(
        idx_a.get("ita.txt", 0).is_none(),
        "intent-to-add absent from target tree must be dropped"
    );

    // Case B: intent-to-add path PRESENT in target tree (c2: extra.txt) becomes
    // a normal stage-0 entry with `intent_to_add == false`.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", &c1], repo.path()),
        "load c1 again",
    );
    super::assert_cli_success(
        &run_libra_command(&["add", "-N", "extra.txt"], repo.path()),
        "add -N extra.txt",
    );
    let before = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index before");
    assert!(before.get("extra.txt", 0).unwrap().flags.intent_to_add);

    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", &c2], repo.path()),
        "reset c2 clears ita",
    );
    let after = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index after");
    let entry = after
        .get("extra.txt", 0)
        .expect("extra.txt must exist in index after reset c2");
    assert!(
        !entry.flags.intent_to_add,
        "intent-to-add bit must be cleared when entry comes from target tree"
    );
}

#[test]
fn rt01_skip_worktree() {
    let (repo, c1, c2) = rt01_two_commit_repo();

    // Mark both s.txt (in c1 & c2, different OID) and extra.txt (only in c2)
    // as skip-worktree.
    super::assert_cli_success(
        &run_libra_command(
            &["update-index", "--skip-worktree", "s.txt", "extra.txt"],
            repo.path(),
        ),
        "mark skip-worktree",
    );

    // Git 2.56.0 golden: `read-tree --reset c1` preserves skip-worktree on
    // `s.txt` (still present in c1, with c1's OID) and drops `extra.txt`
    // (absent from c1).
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", &c1], repo.path()),
        "reset c1 preserves skip-worktree on remaining path",
    );
    let idx1 = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index after reset c1");
    assert!(!idx1.get("a.txt", 0).unwrap().flags.skip_worktree);
    assert!(idx1.get("s.txt", 0).unwrap().flags.skip_worktree);
    assert!(idx1.get("extra.txt", 0).is_none());
    let ls_v = stdout_trimmed(&run_libra_command(&["ls-files", "-v"], repo.path()));
    assert!(
        ls_v.lines().any(|line| line == "S s.txt"),
        "ls-files -v: {ls_v}"
    );
    assert!(
        !ls_v.lines().any(|line| line == "S a.txt"),
        "ls-files -v: {ls_v}"
    );

    // Resetting forward to c2 preserves `S s.txt` even though s.txt's OID changes.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", &c2], repo.path()),
        "reset c2 preserves skip-worktree across OID change",
    );
    let idx2 = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index after reset c2");
    assert!(!idx2.get("a.txt", 0).unwrap().flags.skip_worktree);
    assert!(!idx2.get("extra.txt", 0).unwrap().flags.skip_worktree);
    assert!(idx2.get("s.txt", 0).unwrap().flags.skip_worktree);
    let ls_v2 = stdout_trimmed(&run_libra_command(&["ls-files", "-v"], repo.path()));
    assert!(
        ls_v2.lines().any(|line| line == "S s.txt"),
        "ls-files -v2: {ls_v2}"
    );
    assert!(
        !ls_v2.lines().any(|line| line == "S extra.txt"),
        "ls-files -v2: {ls_v2}"
    );
    let expected_s2 = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c2}:s.txt")],
        repo.path(),
    ));
    let s2_line = stdout_trimmed(&run_libra_command(
        &["ls-files", "-s", "--", "s.txt"],
        repo.path(),
    ));
    assert_eq!(s2_line, format!("100644 {expected_s2} 0\ts.txt"));
}

#[test]
fn rt01_scratch_shared_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let shared_idx = repo.path().join(".libra/index");
    let shared_before = fs::read(&shared_idx).unwrap();

    // 1. Relative `--index-file` resolves against process CWD (a subdirectory).
    let subdir = repo.path().join("sub");
    fs::create_dir_all(&subdir).unwrap();
    let rel_out = run_libra_command(
        &["read-tree", "--index-file", "scratch.idx", "--reset", &c1],
        &subdir,
    );
    assert_eq!(
        rel_out.status.code(),
        Some(0),
        "relative --index-file must succeed: {}",
        String::from_utf8_lossy(&rel_out.stderr)
    );
    assert!(
        subdir.join("scratch.idx").exists(),
        "relative --index-file must be created relative to CWD"
    );
    assert_eq!(
        fs::read(&shared_idx).unwrap(),
        shared_before,
        "shared index must be unchanged after relative --index-file"
    );

    // 2. Missing parent directory fails closed without touching shared index.
    let missing_parent = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            "no-such-dir/scratch.idx",
            "--reset",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(missing_parent.status.code(), Some(128));
    assert_eq!(fs::read(&shared_idx).unwrap(), shared_before);

    // 3. Symlink `--index-file`: valid target preserves symlink and writes target;
    //    dangling symlink fails closed without touching shared index.
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let real_target = subdir.join("real.idx");
        fs::copy(&shared_idx, &real_target).unwrap();
        let sym_path = subdir.join("link.idx");
        symlink(&real_target, &sym_path).unwrap();

        let sym_out = run_libra_command(
            &["read-tree", "--index-file", "link.idx", "--reset", &c1],
            &subdir,
        );
        assert_eq!(
            sym_out.status.code(),
            Some(0),
            "symlink --index-file should update target: {}",
            String::from_utf8_lossy(&sym_out.stderr)
        );
        assert!(
            fs::symlink_metadata(&sym_path)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink --index-file must remain a symlink"
        );
        let loaded = git_internal::internal::index::Index::load(&real_target)
            .expect("target index must be valid");
        assert_eq!(loaded.tracked_entries(0).len(), 2);

        let dangling = subdir.join("dangling.idx");
        symlink(subdir.join("missing-target.idx"), &dangling).unwrap();
        let dangling_out = run_libra_command(
            &["read-tree", "--index-file", "dangling.idx", "--reset", &c1],
            &subdir,
        );
        assert_eq!(dangling_out.status.code(), Some(128));
        assert_eq!(fs::read(&shared_idx).unwrap(), shared_before);
    }
}

#[test]
fn rt01_reset_merge_rejected() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let idx = repo.path().join(".libra/index");
    let before = fs::read(&idx).unwrap();

    let out = run_libra_command(&["read-tree", "--reset", "-m", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "--reset -m must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Which one? -m, --reset, or --prefix?"),
        "expected Git mutual-exclusion message, got: {stderr}"
    );
    assert_eq!(
        fs::read(&idx).unwrap(),
        before,
        "rejected --reset -m must leave index unchanged"
    );
}

#[test]
fn rt01_invalid_tree() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    let idx = repo.path().join(".libra/index");
    let before = fs::read(&idx).unwrap();

    let out = run_libra_command(
        &["read-tree", "--reset", "nonexistent-tree-ish-xyz"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "invalid tree-ish must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(&idx).unwrap(),
        before,
        "invalid tree-ish must leave index unchanged"
    );
}

/// I1041-07: `src/command/read_tree.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn read_tree_routes_index_publish() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    super::assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    super::assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], p),
        "name",
    );
    super::assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], p),
        "email",
    );

    std::fs::write(p.join("a.txt"), "hello\n").expect("write");
    super::assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };
    let before = read_epoch();

    super::assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], p),
        "read-tree HEAD",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "read-tree must bump index-tx epoch (before={before}, after={after})"
    );
}

// ---------------------------------------------------------------------------
// Issue #543 RT-02: single-tree `read-tree -u` guarded working-tree update
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum RtFsEntry {
    File(Vec<u8>, Option<u32>),
    Symlink(std::path::PathBuf),
    Dir(Option<u32>),
}

fn rt_snapshot_worktree_full(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, RtFsEntry> {
    let mut out = std::collections::BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).expect("read_dir") {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            let name = entry.file_name();
            if name == ".libra" || name == ".libra-test-home" {
                continue;
            }
            let rel = path
                .strip_prefix(root)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                Some(meta.permissions().mode() & 0o7777)
            };
            #[cfg(not(unix))]
            let mode = None;
            if meta.file_type().is_symlink() {
                out.insert(
                    rel,
                    RtFsEntry::Symlink(fs::read_link(&path).expect("read_link")),
                );
            } else if meta.is_dir() {
                out.insert(rel, RtFsEntry::Dir(mode));
                stack.push(path);
            } else {
                out.insert(rel, RtFsEntry::File(fs::read(&path).expect("read"), mode));
            }
        }
    }
    out
}

pub(super) fn rt_snapshot_dir_bytes(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, Vec<u8>> {
    let mut out = std::collections::BTreeMap::new();
    if !root.exists() {
        return out;
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("strip prefix")
                .to_string_lossy()
                .replace('\\', "/");
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            if meta.file_type().is_symlink() {
                out.insert(
                    rel,
                    fs::read_link(&path)
                        .expect("read_link")
                        .to_string_lossy()
                        .into_owned()
                        .into_bytes(),
                );
            } else if meta.is_dir() {
                stack.push(path);
            } else {
                out.insert(rel, fs::read(&path).expect("read file"));
            }
        }
    }
    out
}

pub(super) fn rt_run_with_env(
    args: &[&str],
    cwd: &std::path::Path,
    envs: &[(&str, &str)],
) -> std::process::Output {
    super::spawn_libra_command_with_env(args, cwd, envs)
        .wait_with_output()
        .expect("wait libra child")
}

fn rt02_double_overwrite_fixture() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("a_dirty.txt"), "dirty-c1\n").unwrap();
    fs::write(p.join("z_trigger.txt"), "trigger-c1\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    fs::write(p.join("a_dirty.txt"), "dirty-c2\n").unwrap();
    fs::write(p.join("b_untracked.txt"), "target-b-c2\n").unwrap();
    fs::write(p.join("z_trigger.txt"), "trigger-c2\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Reset back to c1 cleanly so c2 will update a_dirty, create b_untracked, and update z_trigger.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset to c1",
    );
    assert!(!p.join("b_untracked.txt").exists());

    // Create local dirty modification (with distinct mode 0o755) on a_dirty.txt
    // and an untracked file (with distinct mode 0o750) at b_untracked.txt.
    fs::write(p.join("a_dirty.txt"), "LOCAL-DIRTY-BYTES\n").unwrap();
    fs::write(p.join("b_untracked.txt"), "LOCAL-UNTRACKED-BYTES\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(p.join("a_dirty.txt"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(p.join("b_untracked.txt"), fs::Permissions::from_mode(0o750)).unwrap();
    }

    (repo, c1, c2)
}

fn rt02_run_double_overwrite_fault(
    repo: &std::path::Path,
    c2: &str,
) -> (std::process::Output, String) {
    let trace_dir = tempdir().expect("trace tempdir");
    let trace_file = trace_dir.path().join("applied.trace");
    let trace_str = trace_file.to_string_lossy().to_string();
    let out = rt_run_with_env(
        &["read-tree", "--reset", "-u", c2],
        repo,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_trigger.txt"),
            ("LIBRA_TEST_READ_TREE_TRACE_PATH", &trace_str),
        ],
    );
    let trace = fs::read_to_string(&trace_file).unwrap_or_default();
    (out, trace)
}

#[test]
fn rt02_target_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_tree = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}^{{tree}}")],
        repo.path(),
    ));
    let out = run_libra_command(&["read-tree", "-u", "--reset", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["write-tree"], repo.path())),
        expected_tree
    );
    assert!(!repo.path().join("extra.txt").exists());
}

#[test]
fn rt02_tracked_content() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "local-dirty-edit\n").unwrap();
    let out = run_libra_command(&["read-tree", "-u", "--reset", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a2\n"
    );
}

#[test]
fn rt02_tracked_exit() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "local-dirty-edit\n").unwrap();
    let out = run_libra_command(&["read-tree", "-u", "--reset", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "tracked overwrite under --reset -u must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt02_untracked_content() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], repo.path()),
        "reset to c1",
    );
    assert!(!repo.path().join("extra.txt").exists());
    fs::write(repo.path().join("extra.txt"), "untracked-collision\n").unwrap();
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c2], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("extra.txt")).unwrap(),
        "extra2\n"
    );
}

#[test]
fn rt02_untracked_exit() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], repo.path()),
        "reset to c1",
    );
    fs::write(repo.path().join("extra.txt"), "untracked-collision\n").unwrap();
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c2], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "untracked target collision under --reset -u must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt02_deleted_path() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::create_dir_all(p.join("gone_dir/sub")).unwrap();
    fs::write(p.join("gone_dir/sub/drop.txt"), "drop\n").unwrap();
    fs::create_dir_all(p.join("keep_dir")).unwrap();
    fs::write(p.join("keep_dir/drop2.txt"), "drop2\n").unwrap();
    fs::write(p.join("stay.txt"), "stay\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(
        &run_libra_command(&["rm", "gone_dir/sub/drop.txt", "keep_dir/drop2.txt"], p),
        "rm",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Reset back to c1, add an unrelated untracked file inside keep_dir and at root.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    fs::write(p.join("keep_dir/untracked.txt"), "keep-me\n").unwrap();
    fs::write(p.join("unrelated.txt"), "untouched\n").unwrap();

    let out = run_libra_command(&["read-tree", "--reset", "-u", &c2], p);
    assert_eq!(out.status.code(), Some(0));
    assert!(!p.join("gone_dir/sub/drop.txt").exists());
    assert!(
        !p.join("gone_dir").exists(),
        "empty parent dir chain must be pruned"
    );
    assert!(!p.join("keep_dir/drop2.txt").exists());
    assert!(
        p.join("keep_dir/untracked.txt").exists(),
        "non-empty parent dir with untracked file must survive"
    );
    assert_eq!(
        fs::read_to_string(p.join("unrelated.txt")).unwrap(),
        "untouched\n"
    );
}

#[test]
fn rt02_unrelated() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    fs::create_dir_all(repo.path().join("notes/sub")).unwrap();
    fs::write(repo.path().join("notes/sub/keep.txt"), "my-notes\n").unwrap();
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("notes/sub/keep.txt")).unwrap(),
        "my-notes\n"
    );
}

#[test]
fn rt02_file() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("item"), "plain-file-content\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "item"], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(&run_libra_command(&["rm", "item"], p), "rm item");
    fs::create_dir_all(p.join("item")).unwrap();
    fs::write(p.join("item/child.txt"), "child\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "item/child.txt"], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    // Also place an untracked file inside dir `item` to verify Git's dir->file replacement.
    fs::write(p.join("item/untracked.txt"), "u\n").unwrap();

    let out = run_libra_command(&["read-tree", "--reset", "-u", &c1], p);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(p.join("item").is_file());
    assert_eq!(
        fs::read_to_string(p.join("item")).unwrap(),
        "plain-file-content\n"
    );
}

#[test]
fn rt02_directory() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("item"), "plain-file-content\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "item"], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(&run_libra_command(&["rm", "item"], p), "rm item");
    fs::create_dir_all(p.join("item")).unwrap();
    fs::write(p.join("item/child.txt"), "child-content\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "item/child.txt"], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    assert!(p.join("item").is_file());

    let out = run_libra_command(&["read-tree", "--reset", "-u", &c2], p);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(p.join("item").is_dir());
    assert_eq!(
        fs::read_to_string(p.join("item/child.txt")).unwrap(),
        "child-content\n"
    );
}

#[cfg(unix)]
#[test]
fn rt02_symlink() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("target.txt"), "real\n").unwrap();
    symlink("target.txt", p.join("lnk")).unwrap();
    super::assert_cli_success(
        &run_libra_command(&["add", "target.txt", "lnk"], p),
        "add c1",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Replace symlink with a regular file and commit c2.
    fs::remove_file(p.join("lnk")).unwrap();
    fs::write(p.join("lnk"), "regular-file\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "lnk"], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Switch back to c1: regular file -> symlink.
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c1], p);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        fs::symlink_metadata(p.join("lnk"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(p.join("lnk")).unwrap(),
        std::path::PathBuf::from("target.txt")
    );

    // Switch to c2: symlink -> regular file without following symlink target.
    let out2 = run_libra_command(&["read-tree", "--reset", "-u", &c2], p);
    assert_eq!(out2.status.code(), Some(0));
    assert!(
        !fs::symlink_metadata(p.join("lnk"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_to_string(p.join("lnk")).unwrap(), "regular-file\n");
    assert_eq!(
        fs::read_to_string(p.join("target.txt")).unwrap(),
        "real\n",
        "symlink target must never be overwritten through the symlink"
    );
}

#[cfg(unix)]
#[test]
fn rt02_mode() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("run.sh"), "#!/bin/sh\necho hi\n").unwrap();
    fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "run.sh"], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    fs::set_permissions(p.join("run.sh"), fs::Permissions::from_mode(0o644)).unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "run.sh"], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Reset back to c1: 644 -> 755.
    assert_eq!(
        run_libra_command(&["read-tree", "--reset", "-u", &c1], p)
            .status
            .code(),
        Some(0)
    );
    let m1 = fs::metadata(p.join("run.sh")).unwrap().permissions().mode() & 0o777;
    assert_ne!(m1 & 0o111, 0, "c1 run.sh must be executable: {m1:o}");

    // Reset to c2: 755 -> 644.
    assert_eq!(
        run_libra_command(&["read-tree", "--reset", "-u", &c2], p)
            .status
            .code(),
        Some(0)
    );
    let m2 = fs::metadata(p.join("run.sh")).unwrap().permissions().mode() & 0o777;
    assert_eq!(m2 & 0o111, 0, "c2 run.sh must clear execute bit: {m2:o}");
}

#[test]
fn rt02_fault_dirty_bytes() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(
        trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"),
        "both overwrites must occur before fault injection: {trace}"
    );
    assert_eq!(
        fs::read(repo.path().join("a_dirty.txt")).unwrap(),
        b"LOCAL-DIRTY-BYTES\n"
    );
}

#[test]
fn rt02_fault_dirty_type() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    let meta = fs::symlink_metadata(repo.path().join("a_dirty.txt")).unwrap();
    assert!(meta.is_file() && !meta.file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn rt02_fault_dirty_mode() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    let mode = fs::symlink_metadata(repo.path().join("a_dirty.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o755, "dirty tracked original mode must be restored");
}

#[test]
fn rt02_fault_untracked_bytes() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    assert_eq!(
        fs::read(repo.path().join("b_untracked.txt")).unwrap(),
        b"LOCAL-UNTRACKED-BYTES\n"
    );
}

#[test]
fn rt02_fault_untracked_type() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    let meta = fs::symlink_metadata(repo.path().join("b_untracked.txt")).unwrap();
    assert!(meta.is_file() && !meta.file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn rt02_fault_untracked_mode() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    let mode = fs::symlink_metadata(repo.path().join("b_untracked.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(mode, 0o750, "untracked original mode must be restored");
}

#[test]
fn rt02_fault_old_index() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let old_index_bytes = fs::read(repo.path().join(".libra/index")).unwrap();
    let (out, trace) = rt02_run_double_overwrite_fault(repo.path(), &c2);
    assert!(!out.status.success());
    assert!(trace.contains("a_dirty.txt") && trace.contains("b_untracked.txt"));
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        old_index_bytes,
        "old index bytes must remain intact after rollback"
    );
}

#[test]
fn rt02_fault_nonzero() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let out = rt_run_with_env(
        &["--json", "read-tree", "--reset", "-u", &c2],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_trigger.txt"),
        ],
    );
    assert!(
        !out.status.success(),
        "rolled-back write fault must still exit non-zero"
    );
    assert!(
        out.stdout.is_empty(),
        "failed read-tree must never emit success JSON on stdout"
    );
}

fn rt02_run_restore_fault(repo: &std::path::Path, c2: &str) -> std::process::Output {
    rt_run_with_env(
        &["read-tree", "--reset", "-u", c2],
        repo,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_trigger.txt"),
            ("LIBRA_TEST_READ_TREE_FAIL_RESTORE_PATH", "a_dirty.txt"),
        ],
    )
}

#[test]
fn rt02_fault_restore_nonzero() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let out = rt02_run_restore_fault(repo.path(), &c2);
    assert!(!out.status.success());
}

#[test]
fn rt02_fault_restore_path() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let out = rt02_run_restore_fault(repo.path(), &c2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unrestored path") && stderr.contains("a_dirty.txt"),
        "restore failure must name the unrestored path: {stderr}"
    );
}

#[test]
fn rt02_fault_restore_residue() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let out = rt02_run_restore_fault(repo.path(), &c2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("residue:"),
        "restore failure must report disk residue: {stderr}"
    );
}

#[test]
fn rt02_fault_restore_guidance() {
    let (repo, _c1, c2) = rt02_double_overwrite_fixture();
    let out = rt02_run_restore_fault(repo.path(), &c2);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Hint:") && stderr.contains("libra status"),
        "restore failure must provide actionable recovery guidance: {stderr}"
    );
}

fn rt02_linked_worktree_fixture() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    std::path::PathBuf,
    String,
    String,
) {
    let (repo, c1, c2) = rt01_two_commit_repo();
    let linked_holder = tempdir().expect("linked worktree holder");
    let linked_dir = linked_holder.path().join("linked-rt02");
    let linked_str = linked_dir.to_string_lossy().to_string();
    let add_wt = run_libra_command(
        &[
            "worktree",
            "add",
            "linked-rt02",
            "--path",
            &linked_str,
            "-b",
            "wt-rt02",
        ],
        repo.path(),
    );
    super::assert_cli_success(&add_wt, "worktree add");
    (repo, linked_holder, linked_dir, c1, c2)
}

#[test]
fn rt02_linked_other_index() {
    let (repo, _linked_holder, linked_dir, c1, _c2) = rt02_linked_worktree_fixture();
    let main_index_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c1], &linked_dir);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        main_index_before,
        "linked worktree read-tree -u must not mutate main index"
    );
    let _ = fs::remove_dir_all(&linked_dir);
}

#[test]
fn rt02_linked_other_worktree() {
    let (repo, _linked_holder, linked_dir, c1, _c2) = rt02_linked_worktree_fixture();
    fs::write(repo.path().join("a.txt"), "main-local-edit\n").unwrap();
    let main_wt_before = rt_snapshot_worktree_full(repo.path());
    let out = run_libra_command(&["read-tree", "--reset", "-u", &c1], &linked_dir);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        rt_snapshot_worktree_full(repo.path()),
        main_wt_before,
        "linked worktree read-tree -u must not touch main worktree"
    );
    assert_eq!(
        fs::read_to_string(linked_dir.join("a.txt")).unwrap(),
        "a1\n"
    );
    let _ = fs::remove_dir_all(&linked_dir);
}

#[test]
fn rt02_scratch_target_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let scratch_dir = tempdir().expect("scratch tempdir");
    let scratch = scratch_dir.path().join("scratch.idx");
    let scratch_str = scratch.to_string_lossy().to_string();
    let out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &scratch_str,
            "--reset",
            "-u",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let idx = git_internal::internal::index::Index::load(&scratch).expect("load scratch index");
    assert_eq!(idx.tracked_entries(0).len(), 2);
    assert!(idx.get("a.txt", 0).is_some());
    assert!(idx.get("s.txt", 0).is_some());
    assert!(idx.get("extra.txt", 0).is_none());
}

#[test]
fn rt02_scratch_target_worktree() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let scratch_dir = tempdir().expect("scratch tempdir");
    let scratch = scratch_dir.path().join("scratch.idx");
    fs::copy(repo.path().join(".libra/index"), &scratch).unwrap();
    let scratch_str = scratch.to_string_lossy().to_string();
    let out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &scratch_str,
            "--reset",
            "-u",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a1\n"
    );
    assert!(!repo.path().join("extra.txt").exists());
}

#[test]
fn rt02_scratch_shared_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let shared_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let scratch_dir = tempdir().expect("scratch tempdir");
    let scratch = scratch_dir.path().join("scratch.idx");
    let scratch_str = scratch.to_string_lossy().to_string();
    let out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &scratch_str,
            "--reset",
            "-u",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        shared_before,
        "--index-file --reset -u must not touch shared .libra/index"
    );
}

#[test]
fn rt02_single_merge_state() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    // Clean `-m -u c1` succeeds and updates index + worktree.
    let out = run_libra_command(&["read-tree", "-m", "-u", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "a1\n"
    );
    assert!(!repo.path().join("extra.txt").exists());

    // Dirty tracked file under `-m -u c2` is rejected without modifying worktree or index.
    fs::write(repo.path().join("a.txt"), "dirty-merge\n").unwrap();
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let rej = run_libra_command(&["read-tree", "-m", "-u", &c2], repo.path());
    assert_eq!(rej.status.code(), Some(128));
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "dirty-merge\n"
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        idx_before
    );
}

#[test]
fn rt02_single_merge_exit() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    assert_eq!(
        run_libra_command(&["read-tree", "-m", "-u", &c1], repo.path())
            .status
            .code(),
        Some(0)
    );
    // Untracked collision at extra.txt under `-m -u c2` exits 128 (Git golden).
    fs::write(repo.path().join("extra.txt"), "untracked-block\n").unwrap();
    let rej = run_libra_command(&["read-tree", "-m", "-u", &c2], repo.path());
    assert_eq!(
        rej.status.code(),
        Some(128),
        "untracked collision under -m -u must exit 128: {}",
        String::from_utf8_lossy(&rej.stderr)
    );
}

#[test]
fn rt02_no_mode_rejected() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let out = run_libra_command(&["read-tree", "-u", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "bare -u without mode must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        idx_before
    );
}

fn rt02_pristine_detach_setup_witness(tag: &str) {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::write(p.join("foo"), format!("base-{tag}\n")).unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "foo"], p), "add base");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit base",
    );
    let base = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    fs::write(p.join("foo"), format!("tip-{tag}\n")).unwrap();
    fs::write(p.join("picked"), format!("picked-{tag}\n")).unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add tip");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "tip", "--no-verify"], p),
        "commit tip",
    );

    // Detach at base, dirty worktree & inject unmerged stages, then run
    // t3510 `pristine_detach` core step `libra read-tree -u --reset HEAD`.
    super::assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &base], p),
        "detach",
    );
    fs::write(p.join("foo"), "conflicted-working-copy\n").unwrap();
    let base_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD:foo"], p));
    let unmerged = format!(
        "0 {base_oid}\tfoo\n100644 {base_oid} 1\tfoo\n100644 {base_oid} 2\tfoo\n100644 {base_oid} 3\tfoo\n"
    );
    super::assert_cli_success(
        &super::run_libra_command_with_stdin(&["update-index", "--index-info"], p, &unmerged),
        "inject conflict",
    );

    let reset_u = run_libra_command(&["read-tree", "-u", "--reset", "HEAD"], p);
    assert_eq!(
        reset_u.status.code(),
        Some(0),
        "{tag} pristine_detach read-tree -u --reset HEAD failed: {}",
        String::from_utf8_lossy(&reset_u.stderr)
    );
    assert!(
        stdout_trimmed(&run_libra_command(&["ls-files", "-u"], p)).is_empty(),
        "{tag}: unmerged stages must be cleared"
    );
    assert_eq!(
        fs::read_to_string(p.join("foo")).unwrap(),
        format!("base-{tag}\n"),
        "{tag}: worktree must match detached HEAD"
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["write-tree"], p)),
        stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p)),
        "{tag}: index tree must match detached HEAD^{{tree}}"
    );
}

#[test]
fn rt02_xfail_setup_0450() {
    rt02_pristine_detach_setup_witness("tc0450-signoff-resolved-conflict");
}

#[test]
fn rt02_xfail_setup_0451() {
    rt02_pristine_detach_setup_witness("tc0451-signoff-multipick");
}

#[test]
fn rt02_xfail_setup_0452() {
    rt02_pristine_detach_setup_witness("tc0452-signoff-singlepick");
}

#[test]
fn rt02_perf_changed_only() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    // 40 unchanged tracked files + 15 files to be modified + 6 files to be deleted.
    for i in 0..40 {
        fs::write(
            p.join(format!("unchanged_{i:02}.txt")),
            format!("keep-{i}\n"),
        )
        .unwrap();
    }
    for i in 0..15 {
        fs::write(p.join(format!("mod_{i:02}.txt")), format!("v1-{i}\n")).unwrap();
    }
    for i in 0..6 {
        fs::write(p.join(format!("del_{i:02}.txt")), format!("del-{i}\n")).unwrap();
    }
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // c2: modify 15, delete 6, add 10 => exactly 31 changed paths!
    for i in 0..15 {
        fs::write(p.join(format!("mod_{i:02}.txt")), format!("v2-{i}\n")).unwrap();
    }
    for i in 0..6 {
        super::assert_cli_success(
            &run_libra_command(&["rm", &format!("del_{i:02}.txt")], p),
            "rm del",
        );
    }
    for i in 0..10 {
        fs::write(p.join(format!("add_{i:02}.txt")), format!("new-{i}\n")).unwrap();
    }
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Reset cleanly back to c1, then plant 50 unrelated untracked files.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    for i in 0..50 {
        fs::write(
            p.join(format!("unrelated_{i:02}.txt")),
            format!("unrel-{i}\n"),
        )
        .unwrap();
    }

    let stats_dir = tempdir().expect("stats dir");
    let stats_file = stats_dir.path().join("stats.json");
    let stats_str = stats_file.to_string_lossy().to_string();
    let out = rt_run_with_env(
        &["read-tree", "--reset", "-u", &c2],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_STATS_PATH", &stats_str),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stats: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&stats_file).expect("read stats")).unwrap();
    assert_eq!(stats["changed_only"].as_u64(), Some(31), "stats={stats}");
    assert_eq!(stats["unrelated_access"].as_u64(), Some(0), "stats={stats}");
    let stat_map = stats["per_path_stats"].as_object().unwrap();
    let blob_map = stats["per_path_blob_reads"].as_object().unwrap();
    for i in 0..50 {
        let key = format!("unrelated_{i:02}.txt");
        assert!(!stat_map.contains_key(&key), "must not stat {key}");
        assert!(!blob_map.contains_key(&key), "must not read blob {key}");
    }
    for i in 0..40 {
        let key = format!("unchanged_{i:02}.txt");
        assert!(
            !blob_map.contains_key(&key),
            "unchanged tracked path {key} must have 0 blob reads"
        );
    }
}

#[test]
fn rt02_gitlink_add_atomic() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let p = repo.path();
    let sub_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Build a tree containing a new `160000` gitlink entry alongside modified a.txt.
    super::assert_cli_success(
        &super::run_libra_command_with_stdin(
            &["update-index", "--index-info"],
            p,
            &format!("160000 {sub_oid}\tsubmod\n"),
        ),
        "stage gitlink",
    );
    let gitlink_tree = stdout_trimmed(&run_libra_command(&["write-tree"], p));

    // Reset back to c1 (no gitlink) cleanly.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", &c1], p),
        "reset c1",
    );
    let idx_before = fs::read(p.join(".libra/index")).unwrap();
    let wt_before = rt_snapshot_worktree_full(p);

    let out = run_libra_command(&["read-tree", "--reset", "-u", &gitlink_tree], p);
    assert_eq!(
        out.status.code(),
        Some(128),
        "adding 160000 gitlink under -u must fail atomically: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), idx_before);
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);
}

#[test]
fn rt02_gitlink_remove_replace_atomic() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let p = repo.path();
    let sub_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Seed index with a `160000` gitlink entry.
    super::assert_cli_success(
        &super::run_libra_command_with_stdin(
            &["update-index", "--index-info"],
            p,
            &format!("160000 {sub_oid}\tsubmod\n"),
        ),
        "stage gitlink",
    );
    let gitlink_tree = stdout_trimmed(&run_libra_command(&["write-tree"], p));
    let idx_before = fs::read(p.join(".libra/index")).unwrap();
    let wt_before = rt_snapshot_worktree_full(p);

    // 1. Removing gitlink under `-u` fails atomically before first write.
    let rem = run_libra_command(&["read-tree", "--reset", "-u", &c1], p);
    assert_eq!(rem.status.code(), Some(128));
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), idx_before);
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);

    // 2. Replacing gitlink with a regular file under `-u` fails atomically.
    // Build a tree where `submod` is a regular 100644 file, then restore the gitlink index.
    let blob_oid = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD:a.txt"], p));
    super::assert_cli_success(
        &super::run_libra_command_with_stdin(
            &["update-index", "--index-info"],
            p,
            &format!("100644 {blob_oid}\tsubmod\n"),
        ),
        "stage regular submod",
    );
    let replace_tree = stdout_trimmed(&run_libra_command(&["write-tree"], p));
    fs::write(p.join(".libra/index"), &idx_before).unwrap();

    let rep = run_libra_command(&["read-tree", "--reset", "-u", &replace_tree], p);
    assert_eq!(
        rep.status.code(),
        Some(128),
        "replacing 160000 gitlink with regular file under -u must fail atomically: {}",
        String::from_utf8_lossy(&rep.stderr)
    );
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), idx_before);
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);

    // 3. Unchanged gitlink in `gitlink_tree` is a worktree no-op (exit 0).
    let noop = run_libra_command(&["read-tree", "--reset", "-u", &gitlink_tree], p);
    assert_eq!(
        noop.status.code(),
        Some(0),
        "unchanged 160000 gitlink must be a no-op: {}",
        String::from_utf8_lossy(&noop.stderr)
    );
}

#[cfg(unix)]
#[test]
fn rt02_fault_dir_subtree_restore() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::create_dir_all(p.join("boxdir/sub/empty")).unwrap();
    fs::write(p.join("boxdir/tracked.txt"), "tracked-orig\n").unwrap();
    fs::write(p.join("z_fail.txt"), "v1\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // c2 replaces `boxdir` directory with a regular file `boxdir` AND updates `z_fail.txt`.
    super::assert_cli_success(&run_libra_command(&["rm", "boxdir/tracked.txt"], p), "rm");
    fs::remove_dir_all(p.join("boxdir")).unwrap();
    fs::write(p.join("boxdir"), "now-a-file\n").unwrap();
    fs::write(p.join("z_fail.txt"), "v2\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // Reset back to c1 and populate rich non-empty subtree under `boxdir`:
    // nested untracked file, executable script, symlink, empty subdir.
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    fs::create_dir_all(p.join("boxdir/sub/empty_sub")).unwrap();
    fs::write(p.join("boxdir/tracked.txt"), "dirty-tracked-inside-dir\n").unwrap();
    fs::write(p.join("boxdir/sub/untracked.sh"), "#!/bin/sh\necho ok\n").unwrap();
    fs::set_permissions(
        p.join("boxdir/sub/untracked.sh"),
        fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    symlink("../tracked.txt", p.join("boxdir/sub/lnk")).unwrap();

    let before_wt = rt_snapshot_worktree_full(p);
    let before_idx = fs::read(p.join(".libra/index")).unwrap();

    let out = rt_run_with_env(
        &["read-tree", "--reset", "-u", &c2],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_fail.txt"),
        ],
    );
    assert!(!out.status.success());
    assert_eq!(
        rt_snapshot_worktree_full(p),
        before_wt,
        "full non-empty directory subtree must be restored exactly on mid-write fault"
    );
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), before_idx);
}

#[cfg(unix)]
#[test]
fn rt02_fault_dir_parent_restore() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    fs::create_dir_all(p.join("nested/child")).unwrap();
    fs::write(p.join("nested/child/drop.txt"), "drop-me\n").unwrap();
    fs::write(p.join("nested/sibling.txt"), "keep-sibling\n").unwrap();
    fs::write(p.join("parent_file"), "was-file\n").unwrap();
    fs::write(p.join("z_fail.txt"), "z1\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    // c2 deletes `nested/child/drop.txt` (pruning empty `nested/child`), turns
    // `parent_file` into directory `parent_file/inside.txt`, and updates `z_fail.txt`.
    super::assert_cli_success(
        &run_libra_command(&["rm", "nested/child/drop.txt", "parent_file"], p),
        "rm",
    );
    fs::create_dir_all(p.join("parent_file")).unwrap();
    fs::write(p.join("parent_file/inside.txt"), "inside\n").unwrap();
    fs::write(p.join("z_fail.txt"), "z2\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    fs::set_permissions(p.join("parent_file"), fs::Permissions::from_mode(0o600)).unwrap();

    let before_wt = rt_snapshot_worktree_full(p);
    let before_idx = fs::read(p.join(".libra/index")).unwrap();

    let out = rt_run_with_env(
        &["read-tree", "--reset", "-u", &c2],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_fail.txt"),
        ],
    );
    assert!(!out.status.success());
    assert_eq!(
        rt_snapshot_worktree_full(p),
        before_wt,
        "pruned parent dir, replaced file->dir parent, and sibling must all restore exactly"
    );
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), before_idx);
}

#[cfg(unix)]
#[test]
fn rt02_scratch_invalid_path_no_mutation() {
    use std::os::unix::fs::PermissionsExt;

    let (repo, c1, _c2) = rt01_two_commit_repo();
    let p = repo.path();
    let before_wt = rt_snapshot_worktree_full(p);
    let before_shared = fs::read(p.join(".libra/index")).unwrap();

    let ro_dir = tempdir().expect("ro dir");
    let ro_sub = ro_dir.path().join("readonly");
    fs::create_dir_all(&ro_sub).unwrap();
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o555)).unwrap();

    // 1. Unwritable parent dir fails before first write.
    let bad_path = ro_sub.join("scratch.idx");
    let out1 = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &bad_path.to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
    );
    assert_eq!(out1.status.code(), Some(128));
    assert_eq!(rt_snapshot_worktree_full(p), before_wt);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), before_shared);

    // 2. Directory as `--index-file` fails before first write.
    let out2 = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &ro_dir.path().to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
    );
    assert_eq!(out2.status.code(), Some(128));
    assert_eq!(rt_snapshot_worktree_full(p), before_wt);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), before_shared);

    // Restore permissions so tempdir cleans up cleanly.
    fs::set_permissions(&ro_sub, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn rt02_scratch_save_fault_rollback() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let p = repo.path();
    fs::write(p.join("a.txt"), "local-before-save-fault\n").unwrap();

    let scratch_dir = tempdir().expect("scratch");
    let scratch = scratch_dir.path().join("scratch.idx");
    fs::copy(p.join(".libra/index"), &scratch).unwrap();
    let scratch_before = fs::read(&scratch).unwrap();
    let shared_before = fs::read(p.join(".libra/index")).unwrap();
    let wt_before = rt_snapshot_worktree_full(p);

    let out = rt_run_with_env(
        &[
            "read-tree",
            "--index-file",
            &scratch.to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_INDEX_SAVE", "1"),
        ],
    );
    assert!(!out.status.success());
    assert_eq!(
        rt_snapshot_worktree_full(p),
        wt_before,
        "worktree must roll back when scratch index save fails"
    );
    assert_eq!(fs::read(&scratch).unwrap(), scratch_before);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), shared_before);
}

#[cfg(unix)]
#[test]
fn rt02_scratch_symlink_preserve_and_rollback() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let (repo, c1, _c2) = rt01_two_commit_repo();
    let p = repo.path();
    let shared_before = fs::read(p.join(".libra/index")).unwrap();

    let ext = tempdir().expect("ext dir");
    let real_target = ext.path().join("real.idx");
    fs::copy(p.join(".libra/index"), &real_target).unwrap();
    fs::set_permissions(&real_target, fs::Permissions::from_mode(0o600)).unwrap();
    let link_path = ext.path().join("link.idx");
    symlink(&real_target, &link_path).unwrap();

    // 1. Dangling symlink fails closed before first write.
    let dangling = ext.path().join("dangling.idx");
    symlink(ext.path().join("missing.idx"), &dangling).unwrap();
    let wt_before = rt_snapshot_worktree_full(p);
    let dang_out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &dangling.to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
    );
    assert_eq!(dang_out.status.code(), Some(128));
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), shared_before);

    // 2. Save-fault rollback preserves symlink, target bytes, target 0600 mode, worktree, and shared index.
    let target_before = fs::read(&real_target).unwrap();
    let fail_out = rt_run_with_env(
        &[
            "read-tree",
            "--index-file",
            &link_path.to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_INDEX_SAVE", "1"),
        ],
    );
    assert!(!fail_out.status.success());
    assert!(
        fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink must remain a symlink after rollback"
    );
    assert_eq!(fs::read(&real_target).unwrap(), target_before);
    assert_eq!(
        fs::metadata(&real_target).unwrap().permissions().mode() & 0o7777,
        0o600,
        "target 0600 mode must be preserved after rollback"
    );
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), shared_before);

    // 3. Success path preserves symlink, preserves 0600 target mode, updates target atomically, leaves shared index untouched.
    let ok_out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &link_path.to_string_lossy(),
            "--reset",
            "-u",
            &c1,
        ],
        p,
    );
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert!(
        fs::symlink_metadata(&link_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "symlink must remain a symlink after successful save"
    );
    assert_eq!(
        fs::metadata(&real_target).unwrap().permissions().mode() & 0o7777,
        0o600,
        "target 0600 mode must be preserved after successful save"
    );
    let updated = git_internal::internal::index::Index::load(&real_target).unwrap();
    assert_eq!(updated.tracked_entries(0).len(), 2);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), shared_before);
}

// ---------------------------------------------------------------------------
// Issue #543 RT-03: `read-tree -n` zero-write dry-run
// ---------------------------------------------------------------------------

#[test]
fn rt03_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        idx_before
    );
}

#[test]
fn rt03_worktree() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "dirty-dry-run\n").unwrap();
    let wt_before = rt_snapshot_worktree_full(repo.path());
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(rt_snapshot_worktree_full(repo.path()), wt_before);
}

#[test]
fn rt03_linked_scope() {
    let (repo, _linked_holder, linked_dir, c1, _c2) = rt02_linked_worktree_fixture();
    let main_wt_before = rt_snapshot_worktree_full(repo.path());
    let linked_wt_before = rt_snapshot_worktree_full(&linked_dir);
    let main_idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], &linked_dir);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(rt_snapshot_worktree_full(repo.path()), main_wt_before);
    assert_eq!(rt_snapshot_worktree_full(&linked_dir), linked_wt_before);
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        main_idx_before
    );
    let _ = fs::remove_dir_all(&linked_dir);
}

#[test]
fn rt03_objects() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let objs_before = rt_snapshot_dir_bytes(&repo.path().join(".libra/objects"));
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        rt_snapshot_dir_bytes(&repo.path().join(".libra/objects")),
        objs_before
    );
}

#[test]
fn rt03_refs() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let refs_before = stdout_trimmed(&run_libra_command(&["show-ref"], repo.path()));
    let head_before = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], repo.path()));
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["show-ref"], repo.path())),
        refs_before
    );
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], repo.path())),
        head_before
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn rt03_sqlite() {
    use sea_orm::{ConnectionTrait, Statement};

    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];

    // Fixture 1: pending SQLite schema migration (remove latest schema_versions row).
    let repo1 = tempdir().expect("tempdir sqlite1");
    let p1 = repo1.path();
    super::assert_cli_success(
        &rt_run_with_env(&["init", "--vault=false"], p1, &sqlite_env),
        "init sqlite1",
    );
    super::assert_cli_success(
        &rt_run_with_env(&["config", "user.name", "RT03"], p1, &sqlite_env),
        "cfg name",
    );
    super::assert_cli_success(
        &rt_run_with_env(
            &["config", "user.email", "rt03@example.test"],
            p1,
            &sqlite_env,
        ),
        "cfg email",
    );
    fs::write(p1.join("a.txt"), "hello\n").unwrap();
    super::assert_cli_success(&rt_run_with_env(&["add", "a.txt"], p1, &sqlite_env), "add");
    super::assert_cli_success(
        &rt_run_with_env(&["commit", "-m", "init", "--no-verify"], p1, &sqlite_env),
        "commit",
    );

    let db_path1 = p1.join(".libra/libra.db");
    let conn = libra::internal::db::open_database_without_migrations(&db_path1)
        .await
        .expect("open sqlite1");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM schema_versions WHERE version = (SELECT MAX(version) FROM schema_versions)"
            .to_string(),
    ))
    .await
    .expect("delete latest schema_versions row");
    conn.execute_raw(Statement::from_string(
        backend,
        "PRAGMA wal_checkpoint(TRUNCATE)".to_string(),
    ))
    .await
    .expect("checkpoint");
    let versions_before: Vec<i64> = conn
        .query_all_raw(Statement::from_string(
            backend,
            "SELECT version FROM schema_versions ORDER BY version".to_string(),
        ))
        .await
        .expect("select versions before")
        .into_iter()
        .map(|row| row.try_get_by_index::<i64>(0).unwrap())
        .collect();
    conn.close().await.expect("close sqlite1");

    let _ = fs::remove_file(p1.join(".libra/maintenance.lock"));
    let db_bytes_before = fs::read(&db_path1).unwrap();
    let wal_before = p1.join(".libra/libra.db-wal").exists();

    let out1 = rt_run_with_env(
        &["read-tree", "-n", "--reset", "-u", "HEAD"],
        p1,
        &sqlite_env,
    );
    assert_eq!(
        out1.status.code(),
        Some(0),
        "dry-run on pending-migration SQLite must exit 0: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(
        fs::read(&db_path1).unwrap() == db_bytes_before,
        "pending-migration SQLite DB bytes must remain unchanged"
    );
    assert_eq!(p1.join(".libra/libra.db-wal").exists(), wal_before);
    assert!(!p1.join(".libra/maintenance.lock").exists());

    let conn_after = libra::internal::db::open_database_readonly_without_migrations(&db_path1)
        .await
        .expect("reopen readonly sqlite1");
    let versions_after: Vec<i64> = conn_after
        .query_all_raw(Statement::from_string(
            conn_after.get_database_backend(),
            "SELECT version FROM schema_versions ORDER BY version".to_string(),
        ))
        .await
        .expect("select versions after")
        .into_iter()
        .map(|row| row.try_get_by_index::<i64>(0).unwrap())
        .collect();
    conn_after.close().await.expect("close readonly sqlite1");
    assert_eq!(
        versions_after, versions_before,
        "schema_versions rows must not be migrated by read-tree -n"
    );

    // Fixture 2: pending durable object-index repair queue marker.
    let repo2 = tempdir().expect("tempdir sqlite2");
    let p2 = repo2.path();
    super::assert_cli_success(
        &rt_run_with_env(&["init", "--vault=false"], p2, &sqlite_env),
        "init sqlite2",
    );
    super::assert_cli_success(
        &rt_run_with_env(&["config", "user.name", "RT03"], p2, &sqlite_env),
        "cfg name",
    );
    super::assert_cli_success(
        &rt_run_with_env(
            &["config", "user.email", "rt03@example.test"],
            p2,
            &sqlite_env,
        ),
        "cfg email",
    );
    fs::write(p2.join("a.txt"), "hi\n").unwrap();
    super::assert_cli_success(&rt_run_with_env(&["add", "a.txt"], p2, &sqlite_env), "add");
    super::assert_cli_success(
        &rt_run_with_env(&["commit", "-m", "init", "--no-verify"], p2, &sqlite_env),
        "commit",
    );
    let blob_oid = stdout_trimmed(&rt_run_with_env(
        &["rev-parse", "HEAD:a.txt"],
        p2,
        &sqlite_env,
    ));
    let repair_dir = p2.join(".libra/object-index-repair");
    fs::create_dir_all(&repair_dir).unwrap();
    let marker_file = repair_dir.join(format!("{blob_oid}-blob.json"));
    let marker_body =
        format!(r#"{{"schema_version":1,"o_id":"{blob_oid}","o_type":"blob","o_size":3}}"#);
    fs::write(&marker_file, &marker_body).unwrap();

    let _ = fs::remove_file(p2.join(".libra/maintenance.lock"));
    let repair_before = rt_snapshot_dir_bytes(&repair_dir);
    let db2_before = fs::read(p2.join(".libra/libra.db")).unwrap();

    let out2 = rt_run_with_env(
        &["read-tree", "-n", "--reset", "-u", "HEAD"],
        p2,
        &sqlite_env,
    );
    assert_eq!(
        out2.status.code(),
        Some(0),
        "dry-run on pending repair-queue fixture must exit 0: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(
        rt_snapshot_dir_bytes(&repair_dir),
        repair_before,
        "durable object-index repair queue must remain untouched under read-tree -n"
    );
    assert!(
        fs::read(p2.join(".libra/libra.db")).unwrap() == db2_before,
        "pending repair-queue SQLite DB bytes must remain unchanged"
    );
    assert!(!p2.join(".libra/maintenance.lock").exists());
}

#[test]
fn rt03_operation_log() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let op_before = stdout_trimmed(&run_libra_command(&["op", "log"], repo.path()));
    let ptr_path = repo.path().join(".libra/info/operation-pointer.json");
    let ptr_before = fs::read(&ptr_path).ok();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        stdout_trimmed(&run_libra_command(&["op", "log"], repo.path())),
        op_before
    );
    assert_eq!(fs::read(&ptr_path).ok(), ptr_before);
}

#[test]
fn rt03_untracked() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], repo.path()),
        "reset c1",
    );
    fs::write(repo.path().join("extra.txt"), "untracked-keep\n").unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c2], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("extra.txt")).unwrap(),
        "untracked-keep\n"
    );
}

#[test]
fn rt03_untracked_exit() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], repo.path()),
        "reset c1",
    );
    fs::write(repo.path().join("extra.txt"), "untracked-keep\n").unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", &c2], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "dry-run untracked collision under --reset -u must match Git exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt03_tracked() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "tracked-dirty-keep\n").unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "tracked-dirty-keep\n"
    );
}

#[test]
fn rt03_tracked_exit() {
    let (repo, _c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "tracked-dirty-keep\n").unwrap();
    let out = run_libra_command(&["read-tree", "-n", "--reset", "-u", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "dry-run tracked dirty under --reset -u must exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt03_rejected() {
    let (repo, c1, c2) = rt01_two_commit_repo();
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let wt_before = rt_snapshot_worktree_full(repo.path());

    // 1. Bare `-n -u HEAD` without mode flag exits 128 (Git P5a).
    let no_mode = run_libra_command(&["read-tree", "-n", "-u", "HEAD"], repo.path());
    assert_eq!(no_mode.status.code(), Some(128));
    // 2. Dirty file under `-n -m -u c1` exits 128 without writing.
    fs::write(repo.path().join("a.txt"), "dirty-block\n").unwrap();
    let dirty_merge = run_libra_command(&["read-tree", "-n", "-m", "-u", &c1], repo.path());
    assert_eq!(dirty_merge.status.code(), Some(128));
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "dirty-block\n"
    );
    // 3. Invalid tree-ish under `-n --reset -u` exits 128.
    let bad_tree = run_libra_command(
        &["read-tree", "-n", "--reset", "-u", "no-such-tree-xyz"],
        repo.path(),
    );
    assert_eq!(bad_tree.status.code(), Some(128));
    // Restore a.txt to check index untouched throughout.
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        idx_before
    );
    let _ = (c2, wt_before);
}

#[test]
fn rt03_json() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_tree = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}^{{tree}}")],
        repo.path(),
    ));
    let out = run_libra_command(
        &["--json", "read-tree", "-n", "--reset", "-u", &c1],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = super::parse_json_stdout(&out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "read-tree");
    assert_eq!(json["data"]["tree"], expected_tree);
    assert_eq!(json["data"]["entries"], 2);
    assert_eq!(json["data"]["dry_run"], true);

    // Rejected dry-run emits no success JSON on stdout and writes diagnostics to stderr.
    let rej = run_libra_command(&["--json", "read-tree", "-n", "-u", "HEAD"], repo.path());
    assert_eq!(rej.status.code(), Some(128));
    assert!(rej.stdout.is_empty());
    assert!(!rej.stderr.is_empty());
}

#[test]
fn rt03_machine() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_tree = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}^{{tree}}")],
        repo.path(),
    ));
    let out = run_libra_command(
        &["--machine", "read-tree", "-n", "--reset", "-u", &c1],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine output must be single-line NDJSON"
    );
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid NDJSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "read-tree");
    assert_eq!(json["data"]["tree"], expected_tree);
    assert_eq!(json["data"]["entries"], 2);
    assert_eq!(json["data"]["dry_run"], true);

    // Rejected dry-run in machine mode emits no success envelope on stdout.
    let rej = run_libra_command(&["--machine", "read-tree", "-n", "-u", "HEAD"], repo.path());
    assert_eq!(rej.status.code(), Some(128));
    assert!(rej.stdout.is_empty());
}

#[test]
fn rt03_quiet() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    for args in [
        &["read-tree", "-n", "--reset", "-u", &c1][..],
        &["--quiet", "read-tree", "-n", "--reset", "-u", &c1][..],
    ] {
        let out = run_libra_command(args, repo.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "args={args:?} stdout must be empty");
        assert!(out.stderr.is_empty(), "args={args:?} stderr must be empty");
    }
}

// ---------------------------------------------------------------------------
// Issue #543 RT-04: single-tree `read-tree --prefix=<prefix>`
// ---------------------------------------------------------------------------

#[test]
fn rt04_prefix_slash() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_a = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:a.txt")],
        repo.path(),
    ));
    let out = run_libra_command(&["read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    assert!(
        ls.contains(&format!("100644 {expected_a} 0\tsub/a.txt")),
        "{ls}"
    );
    assert!(ls.contains("\tsub/s.txt"), "{ls}");
}

#[test]
fn rt04_prefix_no_slash() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_a = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:a.txt")],
        repo.path(),
    ));
    let out = run_libra_command(&["read-tree", "--prefix=sub2", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ls = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    assert!(
        ls.contains(&format!("100644 {expected_a} 0\tsub2/a.txt")),
        "{ls}"
    );
    assert!(ls.contains("\tsub2/s.txt"), "{ls}");
}

#[test]
fn rt04_preserve_outside() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let head_a = stdout_trimmed(&run_libra_command(
        &["rev-parse", "HEAD:a.txt"],
        repo.path(),
    ));
    let head_extra = stdout_trimmed(&run_libra_command(
        &["rev-parse", "HEAD:extra.txt"],
        repo.path(),
    ));
    let out = run_libra_command(&["read-tree", "--prefix=vendor/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let ls = stdout_trimmed(&run_libra_command(&["ls-files", "-s"], repo.path()));
    assert!(ls.contains(&format!("100644 {head_a} 0\ta.txt")), "{ls}");
    assert!(
        ls.contains(&format!("100644 {head_extra} 0\textra.txt")),
        "{ls}"
    );
    assert!(ls.contains("\tvendor/a.txt"), "{ls}");
    assert!(ls.contains("\tvendor/s.txt"), "{ls}");
}

#[test]
fn rt04_overlap() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--prefix=sub/", &c1], repo.path()),
        "first prefix insert",
    );
    // Re-reading under the same prefix overlaps -> exit 128 (Git P4b).
    let overlap = run_libra_command(&["read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(
        overlap.status.code(),
        Some(128),
        "overlapping prefix must exit 128: {}",
        String::from_utf8_lossy(&overlap.stderr)
    );
    // Empty prefix overlapping existing root entries -> exit 128 (Git P4i).
    let empty_overlap = run_libra_command(&["read-tree", "--prefix=", &c1], repo.path());
    assert_eq!(empty_overlap.status.code(), Some(128));
}

#[test]
fn rt04_dotdot_rejected() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let out = run_libra_command(&["read-tree", "--prefix=../escape", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "../escape prefix must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt04_absolute_rejected() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let out = run_libra_command(&["read-tree", "--prefix=/absolute", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "/absolute prefix must exit 128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn rt04_no_update() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let wt_before = rt_snapshot_worktree_full(repo.path());
    let out = run_libra_command(&["read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        rt_snapshot_worktree_full(repo.path()),
        wt_before,
        "--prefix without -u must not touch working tree"
    );
    assert!(!repo.path().join("sub").exists());
}

#[test]
fn rt04_scratch_shared_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let shared_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let scratch_dir = tempdir().expect("scratch");
    let scratch = scratch_dir.path().join("prefix.idx");
    fs::copy(repo.path().join(".libra/index"), &scratch).unwrap();
    let out = run_libra_command(
        &[
            "read-tree",
            "--index-file",
            &scratch.to_string_lossy(),
            "--prefix=sub/",
            &c1,
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        shared_before
    );
    let idx = git_internal::internal::index::Index::load(&scratch).unwrap();
    assert!(idx.get("sub/a.txt", 0).is_some());
    assert!(idx.get("a.txt", 0).is_some());
}

#[test]
fn rt04_unmerged() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let oid = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}:a.txt")],
        repo.path(),
    ));
    let unmerged = format!("0 {oid}\ta.txt\n100644 {oid} 1\ta.txt\n100644 {oid} 2\ta.txt\n");
    super::assert_cli_success(
        &super::run_libra_command_with_stdin(
            &["update-index", "--index-info"],
            repo.path(),
            &unmerged,
        ),
        "inject unmerged",
    );
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    let out = run_libra_command(&["read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "--prefix with unmerged index must exit 128 (Git P4j): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        idx_before
    );
}

#[test]
fn rt04_update_exit() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    // Clean `-u --prefix=sub/` exits 0 (Git P4d).
    let ok = run_libra_command(&["read-tree", "-u", "--prefix=sub/", &c1], repo.path());
    assert_eq!(
        ok.status.code(),
        Some(0),
        "-u --prefix clean must exit 0: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    // Untracked collision at `sub2/a.txt` exits 128 (Git P4d2).
    fs::create_dir_all(repo.path().join("sub2")).unwrap();
    fs::write(repo.path().join("sub2/a.txt"), "untracked-block\n").unwrap();
    let rej = run_libra_command(&["read-tree", "-u", "--prefix=sub2/", &c1], repo.path());
    assert_eq!(
        rej.status.code(),
        Some(128),
        "-u --prefix with untracked collision must exit 128: {}",
        String::from_utf8_lossy(&rej.stderr)
    );
}

#[test]
fn rt04_update_index() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let out = run_libra_command(&["read-tree", "-u", "--prefix=sub/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let idx = git_internal::internal::index::Index::load(repo.path().join(".libra/index")).unwrap();
    assert!(idx.get("a.txt", 0).is_some());
    assert!(idx.get("extra.txt", 0).is_some());
    assert!(idx.get("sub/a.txt", 0).is_some());
    assert!(idx.get("sub/s.txt", 0).is_some());
}

#[test]
fn rt04_update_worktree() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    fs::write(repo.path().join("a.txt"), "local-outside-untouched\n").unwrap();
    let out = run_libra_command(&["read-tree", "-u", "--prefix=sub/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        fs::read_to_string(repo.path().join("sub/a.txt")).unwrap(),
        "a1\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("sub/s.txt")).unwrap(),
        "s1\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("a.txt")).unwrap(),
        "local-outside-untouched\n",
        "-u --prefix must not touch outside working-tree files"
    );
}

#[test]
fn rt04_reject_atomic() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let idx_before = fs::read(repo.path().join(".libra/index")).unwrap();
    for bad_args in [
        &["read-tree", "--prefix=../escape", &c1][..],
        &["read-tree", "--prefix=/abs", &c1][..],
        &["read-tree", "--prefix=", &c1][..],
        &["read-tree", "--reset", "--prefix=sub/", &c1][..],
        &["read-tree", "-m", "--prefix=sub/", &c1][..],
    ] {
        let out = run_libra_command(bad_args, repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "rejected prefix invocation {bad_args:?} must exit 128"
        );
        assert_eq!(
            fs::read(repo.path().join(".libra/index")).unwrap(),
            idx_before,
            "rejected {bad_args:?} must leave index unchanged"
        );
    }
}

#[test]
fn rt04_json() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_tree = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}^{{tree}}")],
        repo.path(),
    ));
    let out = run_libra_command(&["--json", "read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let json = super::parse_json_stdout(&out);
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "read-tree");
    assert_eq!(json["data"]["tree"], expected_tree);
    assert_eq!(json["data"]["entries"], 5);
    assert!(json["data"].get("dry_run").is_none());
}

#[test]
fn rt04_machine() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let expected_tree = stdout_trimmed(&run_libra_command(
        &["rev-parse", &format!("{c1}^{{tree}}")],
        repo.path(),
    ));
    let out = run_libra_command(
        &["--machine", "read-tree", "--prefix=sub/", &c1],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1);
    let json: serde_json::Value = serde_json::from_str(stdout.trim()).expect("valid NDJSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["command"], "read-tree");
    assert_eq!(json["data"]["tree"], expected_tree);
    assert_eq!(json["data"]["entries"], 5);
}

#[test]
fn rt04_quiet() {
    let (repo, c1, _c2) = rt01_two_commit_repo();
    let out = run_libra_command(&["--quiet", "read-tree", "--prefix=sub/", &c1], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

// ---------------------------------------------------------------------------
// Wave-Q P1 regression tests: remote dry-run zero-write & streaming/spool rollback
// ---------------------------------------------------------------------------

#[cfg(feature = "storage-sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rt03_remote_s3_dry_run_zero_write() {
    use std::{
        collections::HashMap,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use axum::{
        Router,
        extract::State,
        http::{HeaderValue, Method, StatusCode, Uri, header},
        response::{IntoResponse, Response},
    };
    use sea_orm::{ConnectionTrait, Statement};

    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = tempdir().expect("tempdir remote dry-run");
    let p = repo.path();
    super::assert_cli_success(
        &rt_run_with_env(&["init", "--vault=false"], p, &sqlite_env),
        "init sqlite remote fixture",
    );
    super::assert_cli_success(
        &rt_run_with_env(&["config", "user.name", "RemoteDryRun"], p, &sqlite_env),
        "cfg name",
    );
    super::assert_cli_success(
        &rt_run_with_env(
            &["config", "user.email", "remote@example.test"],
            p,
            &sqlite_env,
        ),
        "cfg email",
    );
    fs::write(p.join("a.txt"), "remote-body\n").unwrap();
    super::assert_cli_success(&rt_run_with_env(&["add", "a.txt"], p, &sqlite_env), "add");
    super::assert_cli_success(
        &rt_run_with_env(&["commit", "-m", "c1", "--no-verify"], p, &sqlite_env),
        "commit",
    );

    // Harvest every loose object from `.libra/objects` into an in-memory mock S3 bucket,
    // then remove `.libra/objects` completely so `read-tree -n` MUST fetch from remote.
    let objects_dir = p.join(".libra/objects");
    let mut remote_objects: HashMap<String, Vec<u8>> = HashMap::new();
    for (rel, bytes) in rt_snapshot_dir_bytes(&objects_dir) {
        remote_objects.insert(rel, bytes);
    }
    assert!(
        !remote_objects.is_empty(),
        "committed repo must contain loose objects"
    );
    fs::remove_dir_all(&objects_dir).expect("remove local objects dir");
    assert!(!objects_dir.exists());

    // Leave SQLite with a pending schema migration AND remove `libra.repoid` so
    // any writable DB/storage path would immediately mutate `libra.db` or create `-wal`.
    let db_path = p.join(".libra/libra.db");
    let conn = libra::internal::db::open_database_without_migrations(&db_path)
        .await
        .expect("open sqlite");
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM schema_versions WHERE version = (SELECT MAX(version) FROM schema_versions)"
            .to_string(),
    ))
    .await
    .expect("delete latest schema_versions row");
    conn.execute_raw(Statement::from_string(
        backend,
        "DELETE FROM config_kv WHERE key = 'libra.repoid'".to_string(),
    ))
    .await
    .expect("delete libra.repoid");
    conn.execute_raw(Statement::from_string(
        backend,
        "PRAGMA wal_checkpoint(TRUNCATE)".to_string(),
    ))
    .await
    .expect("checkpoint");
    conn.close().await.expect("close sqlite");

    let _ = fs::remove_file(p.join(".libra/maintenance.lock"));
    let libra_before = rt_snapshot_dir_bytes(&p.join(".libra"));
    let db_bytes_before = fs::read(&db_path).expect("read db before");

    #[derive(Clone)]
    struct MockS3State {
        bucket: String,
        objects: Arc<HashMap<String, Vec<u8>>>,
        get_hits: Arc<AtomicUsize>,
    }

    async fn handle_s3(method: Method, uri: Uri, State(state): State<MockS3State>) -> Response {
        let trimmed = uri.path().trim_start_matches('/');
        let key = trimmed
            .strip_prefix(&format!("{}/", state.bucket))
            .unwrap_or(trimmed);
        if let Some(bytes) = state.objects.get(key) {
            let mut resp = if method == Method::HEAD {
                StatusCode::OK.into_response()
            } else {
                state.get_hits.fetch_add(1, Ordering::SeqCst);
                (StatusCode::OK, bytes.clone()).into_response()
            };
            if let Ok(len_hdr) = HeaderValue::from_str(&bytes.len().to_string()) {
                resp.headers_mut().insert(header::CONTENT_LENGTH, len_hdr);
            }
            resp.headers_mut()
                .insert(header::ETAG, HeaderValue::from_static("\"mock-etag\""));
            resp
        } else {
            StatusCode::NOT_FOUND.into_response()
        }
    }

    let get_hits = Arc::new(AtomicUsize::new(0));
    let state = MockS3State {
        bucket: "test-dry-run".to_string(),
        objects: Arc::new(remote_objects),
        get_hits: Arc::clone(&get_hits),
    };
    let app = Router::new().fallback(handle_s3).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3");
    let addr = listener.local_addr().expect("mock s3 addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    // Modify working tree file so `--reset -u` plans an actual blob update and
    // exercises blob header preflight against the remote S3 backend.
    fs::write(p.join("a.txt"), "local-dirty-not-overwritten\n").unwrap();

    let endpoint = format!("http://{addr}");
    let repo_path = p.to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        rt_run_with_env(
            &["read-tree", "-n", "--reset", "-u", "HEAD"],
            &repo_path,
            &[
                ("LIBRA_STORAGE_BACKEND", "sqlite"),
                ("LIBRA_STORAGE_TYPE", "s3"),
                ("LIBRA_STORAGE_BUCKET", "test-dry-run"),
                ("LIBRA_STORAGE_ENDPOINT", &endpoint),
                ("LIBRA_STORAGE_REGION", "us-east-1"),
                ("LIBRA_STORAGE_ACCESS_KEY", "test-key"),
                ("LIBRA_STORAGE_SECRET_KEY", "test-secret"),
                ("LIBRA_STORAGE_ALLOW_HTTP", "true"),
            ],
        )
    })
    .await
    .expect("join read-tree dry-run child");
    server.abort();

    assert_eq!(
        out.status.code(),
        Some(0),
        "remote S3 read-tree -n must succeed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        get_hits.load(Ordering::SeqCst) > 0,
        "remote S3 read-tree -n must actually fetch objects from the remote endpoint"
    );
    assert!(
        !objects_dir.exists(),
        "remote read-tree -n must NEVER create or cache objects inside .libra/objects/"
    );
    assert!(
        !p.join(".libra/libra.db-wal").exists(),
        "remote read-tree -n must NEVER create SQLite WAL"
    );
    assert!(
        !p.join(".libra/maintenance.lock").exists(),
        "remote read-tree -n must NEVER create maintenance.lock"
    );
    assert_eq!(
        fs::read(&db_path).expect("read db after"),
        db_bytes_before,
        "remote read-tree -n must NEVER modify libra.db (no migrations, no repoid write)"
    );
    assert_eq!(
        rt_snapshot_dir_bytes(&p.join(".libra")),
        libra_before,
        "remote read-tree -n must leave the entire .libra directory completely untouched"
    );
    assert_eq!(
        fs::read_to_string(p.join("a.txt")).unwrap(),
        "local-dirty-not-overwritten\n",
        "dry-run must not mutate working tree"
    );
}

#[test]
fn rt02_streaming_large_file_and_spool_rollback_cleanup() {
    let repo = tempdir().expect("tempdir streaming spool");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    // Build > 192 KiB payloads (> 3x 64 KiB streaming chunk size) to verify
    // multi-chunk streaming materialization and disk-spooled rollback.
    let v1_bytes: Vec<u8> = (0..(196 * 1024)).map(|i| (i % 251) as u8).collect();
    let v2_bytes: Vec<u8> = (0..(210 * 1024))
        .map(|i| ((i * 7 + 3) % 251) as u8)
        .collect();
    let dirty_bytes: Vec<u8> = (0..(204 * 1024))
        .map(|i| ((i * 13 + 1) % 251) as u8)
        .collect();

    fs::write(p.join("a_large.bin"), &v1_bytes).unwrap();
    fs::create_dir_all(p.join("b_box/sub")).unwrap();
    fs::write(p.join("b_box/sub/inner.txt"), "box-v1\n").unwrap();
    fs::write(p.join("z_trigger.txt"), "z1\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c1");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(
        &run_libra_command(&["rm", "b_box/sub/inner.txt"], p),
        "rm inner",
    );
    let _ = fs::remove_dir_all(p.join("b_box"));
    fs::write(p.join("a_large.bin"), &v2_bytes).unwrap();
    fs::write(p.join("b_box"), "now-file-v2\n").unwrap();
    fs::write(p.join("z_trigger.txt"), "z2\n").unwrap();
    super::assert_cli_success(&run_libra_command(&["add", "."], p), "add c2");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));

    super::assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &c1], p),
        "reset c1",
    );
    // Dirty the large file and plant an extra untracked file inside `b_box`.
    fs::write(p.join("a_large.bin"), &dirty_bytes).unwrap();
    fs::write(p.join("b_box/untracked.bin"), &dirty_bytes).unwrap();
    let wt_before = rt_snapshot_worktree_full(p);
    let idx_before = fs::read(p.join(".libra/index")).unwrap();

    // 1. Mid-write fault rolls back both the large file and replaced directory
    //    subtree from the 0o700 disk spool and cleans up spool dirs afterward.
    let fail_out = rt_run_with_env(
        &["read-tree", "--reset", "-u", &c2],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_READ_TREE_FAIL_WRITE_PATH", "z_trigger.txt"),
        ],
    );
    assert!(!fail_out.status.success());
    assert_eq!(rt_snapshot_worktree_full(p), wt_before);
    assert_eq!(fs::read(p.join(".libra/index")).unwrap(), idx_before);
    let leftover_spools: Vec<_> = fs::read_dir(p.join(".libra"))
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("read-tree-rollback-")
        })
        .collect();
    assert!(
        leftover_spools.is_empty(),
        "rollback spool dir must be cleaned up on failure: {leftover_spools:?}"
    );

    // 2. Clean `read-tree --reset -u c2` streams the large blob cleanly and
    //    drops the spool directory on success.
    let ok_out = run_libra_command(&["read-tree", "--reset", "-u", &c2], p);
    assert_eq!(
        ok_out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ok_out.stderr)
    );
    assert_eq!(fs::read(p.join("a_large.bin")).unwrap(), v2_bytes);
    assert_eq!(
        fs::read_to_string(p.join("b_box")).unwrap(),
        "now-file-v2\n"
    );
    let leftover_spools_after: Vec<_> = fs::read_dir(p.join(".libra"))
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("read-tree-rollback-")
        })
        .collect();
    assert!(
        leftover_spools_after.is_empty(),
        "rollback spool dir must be cleaned up on success: {leftover_spools_after:?}"
    );
}

// ---------------------------------------------------------------------------
// PLM-07 (#543): multi-tree `read-tree -m -u` (2-way / 3-way) and `--empty`
// ---------------------------------------------------------------------------

#[test]
fn plm07_twoway_merge_preserves_local_edits_and_deletions_tc3157() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("a.txt"), "base-a\n").unwrap();
    fs::write(p.join("b.txt"), "same-b\n").unwrap();
    fs::write(p.join("del_keep.txt"), "stay-deleted\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "simple"], p),
        "switch simple",
    );
    fs::write(p.join("a.txt"), "simple-a\n").unwrap();
    fs::write(p.join("c.txt"), "only-simple\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add simple");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "simple", "--no-verify"], p),
        "commit simple",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("a.txt"), "main-a\n").unwrap();
    fs::write(p.join("d.txt"), "only-main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );

    // Carry an unstaged edit on unchanged `b.txt` AND a staged deletion on unchanged `del_keep.txt` (TC-3157).
    fs::write(p.join("b.txt"), "local-unstaged-b\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["rm", "del_keep.txt"], p),
        "stage delete del_keep.txt",
    );
    let rt = run_libra_command(&["read-tree", "--quiet", "-m", "-u", "HEAD", "simple"], p);
    assert_cli_success(&rt, "read-tree --quiet -m -u HEAD simple");
    assert!(rt.stdout.is_empty() && rt.stderr.is_empty());

    assert_eq!(fs::read_to_string(p.join("a.txt")).unwrap(), "simple-a\n");
    assert_eq!(
        fs::read_to_string(p.join("b.txt")).unwrap(),
        "local-unstaged-b\n",
        "local edit on unchanged b.txt must survive 2-way merge"
    );
    assert_eq!(
        fs::read_to_string(p.join("c.txt")).unwrap(),
        "only-simple\n"
    );
    assert!(
        !p.join("d.txt").exists(),
        "d.txt removed in simple must be deleted"
    );
    assert!(
        !p.join("del_keep.txt").exists(),
        "staged deletion of unchanged del_keep.txt must be preserved"
    );
    let ls = run_libra_command(&["ls-files", "-s"], p);
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(
        !ls_out.contains("del_keep.txt"),
        "staged deletion kept in index: {ls_out}"
    );
    assert!(
        !ls_out.lines().any(|line| line.ends_with("\td.txt")),
        "d.txt removed from index: {ls_out}"
    );
    assert!(ls_out.contains("c.txt"), "c.txt added to index: {ls_out}");

    // Dirty target file `a.txt` must fail closed without clobbering.
    assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", "HEAD"], p),
        "reset to HEAD",
    );
    fs::write(p.join("a.txt"), "dirty-local\n").unwrap();
    let dirty = run_libra_command(&["read-tree", "-m", "-u", "HEAD", "simple"], p);
    assert_eq!(dirty.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&dirty.stderr).contains("Entry 'a.txt' not uptodate"),
        "stderr={}",
        String::from_utf8_lossy(&dirty.stderr)
    );
    assert_eq!(
        fs::read_to_string(p.join("a.txt")).unwrap(),
        "dirty-local\n"
    );
}

#[test]
fn plm07_threeway_merge_stages_123_and_clean_fast_forward() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("conflict.txt"), "base\n").unwrap();
    fs::write(p.join("keep.txt"), "keep\n").unwrap();
    fs::write(p.join("del_theirs.txt"), "del-t\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "theirs"], p),
        "switch theirs",
    );
    fs::write(p.join("conflict.txt"), "theirs\n").unwrap();
    fs::write(p.join("only_theirs.txt"), "from-theirs\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["rm", "del_theirs.txt"], p),
        "rm del_theirs",
    );
    assert_cli_success(&run_libra_command(&["add", "."], p), "add theirs");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
        "commit theirs",
    );
    let theirs = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("conflict.txt"), "ours\n").unwrap();
    fs::write(p.join("only_ours.txt"), "from-ours\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add ours");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
        "commit ours",
    );
    let ours = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Dirty conflicting file refuses before writing anything.
    fs::write(p.join("conflict.txt"), "dirty-conflict\n").unwrap();
    let dirty = run_libra_command(&["read-tree", "-m", "-u", &base, &ours, &theirs], p);
    assert_eq!(dirty.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&dirty.stderr).contains("Entry 'conflict.txt' not uptodate"));

    // Clean 3-way merge writes stages 1/2/3 for conflict.txt, stages 1/2 for del_theirs.txt,
    // stage 0 for keep/only_ours/only_theirs, and updates worktree for only_theirs.txt while keeping ours on conflict.txt.
    assert_cli_success(
        &run_libra_command(&["read-tree", "--reset", "-u", &ours], p),
        "reset to ours",
    );
    let m3 = run_libra_command(&["read-tree", "-m", "-u", &base, &ours, &theirs], p);
    assert_cli_success(&m3, "read-tree -m -u base ours theirs");

    let ls = run_libra_command(&["ls-files", "-s"], p);
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(
        ls_out.contains(" 1\tconflict.txt"),
        "missing stage 1: {ls_out}"
    );
    assert!(
        ls_out.contains(" 2\tconflict.txt"),
        "missing stage 2: {ls_out}"
    );
    assert!(
        ls_out.contains(" 3\tconflict.txt"),
        "missing stage 3: {ls_out}"
    );
    assert!(
        ls_out.contains(" 1\tdel_theirs.txt"),
        "missing stage 1 del: {ls_out}"
    );
    assert!(
        ls_out.contains(" 2\tdel_theirs.txt"),
        "missing stage 2 del: {ls_out}"
    );
    assert!(
        ls_out.contains(" 0\tonly_theirs.txt"),
        "missing stage 0 only_theirs: {ls_out}"
    );
    assert!(
        ls_out.contains(" 0\tonly_ours.txt"),
        "missing stage 0 only_ours: {ls_out}"
    );
    assert_eq!(
        fs::read_to_string(p.join("conflict.txt")).unwrap(),
        "ours\n"
    );
    assert_eq!(
        fs::read_to_string(p.join("only_theirs.txt")).unwrap(),
        "from-theirs\n"
    );
    assert!(
        p.join("del_theirs.txt").exists(),
        "non-aggressive 3-way keeps del_theirs in worktree"
    );
}

#[test]
fn plm07_empty_and_arg_count_validation() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Multi-tree without -m fails with exit 128.
    let no_m = run_libra_command(&["read-tree", "HEAD", "HEAD"], p);
    assert_eq!(no_m.status.code(), Some(128));
    // 4 trees fails with exit 128.
    let too_many = run_libra_command(&["read-tree", "-m", "HEAD", "HEAD", "HEAD", "HEAD"], p);
    assert_eq!(too_many.status.code(), Some(128));
    // --prefix with 2 trees fails with exit 128.
    let prefix_two = run_libra_command(&["read-tree", "--prefix=sub/", "HEAD", "HEAD"], p);
    assert_eq!(prefix_two.status.code(), Some(128));

    // --empty clears index cleanly.
    assert_cli_success(
        &run_libra_command(&["read-tree", "--empty"], p),
        "read-tree --empty",
    );
    let ls = run_libra_command(&["ls-files", "-s"], p);
    assert!(
        String::from_utf8_lossy(&ls.stdout).trim().is_empty(),
        "index must be empty after read-tree --empty"
    );
}

#[test]
fn read_tree_dry_run_resolves_numeric_reflog_without_writes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let before = rt_snapshot_dir_bytes(&p.join(".libra"));
    let out = run_libra_command(&["read-tree", "-n", "HEAD@{0}^{tree}"], p);
    assert_cli_success(&out, "read tree at a numeric HEAD selector");
    assert_eq!(rt_snapshot_dir_bytes(&p.join(".libra")), before);
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn read_tree_dry_run_orders_sqlite_reflog_by_timestamp_then_id() {
    use sea_orm::{ConnectionTrait, Statement};
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let base = stdout_trimmed(&run_libra_command(&["rev-parse", "HEAD"], p));
    fs::create_dir(p.join("second")).unwrap();
    fs::write(p.join("second/file"), "second").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "second/file"], p),
        "stage second tree",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second tree",
    );
    let db = libra::internal::db::open_database_without_migrations(&p.join(".libra/libra.db"))
        .await
        .unwrap();
    let changed = db.execute_raw(Statement::from_sql_and_values(
        db.get_database_backend(),
        "UPDATE reflog SET timestamp = CASE WHEN new_oid = ? THEN 200 ELSE 100 END WHERE ref_name = 'HEAD'",
        [base.into()],
    )).await.unwrap();
    assert!(changed.rows_affected() >= 2);
    db.close().await.unwrap();
    let before = rt_snapshot_dir_bytes(&p.join(".libra"));
    let older = run_libra_command(&["read-tree", "-n", "HEAD@{1}:second"], p);
    assert_cli_success(
        &older,
        "lower timestamp sorts after the base despite a higher id",
    );
    let newest = run_libra_command(&["read-tree", "-n", "HEAD@{0}:second"], p);
    assert!(
        !newest.status.success(),
        "base tree has no second directory"
    );
    assert_eq!(rt_snapshot_dir_bytes(&p.join(".libra")), before);
}
