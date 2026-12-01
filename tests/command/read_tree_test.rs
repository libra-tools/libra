//! Integration tests for `libra read-tree`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{create_committed_repo_via_cli, run_libra_command};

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
