//! Integration tests for `libra write-tree` (and its `read-tree` round-trip).
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::fs;

use tempfile::tempdir;

use super::{
    parse_cli_error_stderr, parse_json_stdout, run_libra_command, run_libra_command_with_stdin,
};

/// The canonical empty tree object id for a SHA-1 repository.
const EMPTY_TREE_SHA1: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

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

#[test]
fn empty_index_writes_the_empty_tree() {
    let repo = init_repo();
    let out = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "write-tree on an empty index: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout_trimmed(&out), EMPTY_TREE_SHA1);
}

#[test]
fn write_tree_builds_nested_directories() {
    let repo = init_repo();
    // `a/b/c.txt` has no sibling file directly in `a` or `a/b` — the case the
    // old per-command tree builders dropped. The shared builder must keep it.
    fs::create_dir_all(repo.path().join("a/b")).unwrap();
    fs::write(repo.path().join("top.txt"), "top").unwrap();
    fs::write(repo.path().join("a/b/c.txt"), "deep").unwrap();
    let add = run_libra_command(&["add", "."], repo.path());
    assert!(
        add.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let tree = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(tree.status.code(), Some(0));
    let root = stdout_trimmed(&tree);
    assert_eq!(root.len(), 40, "SHA-1 tree id: {root}");
    assert_ne!(
        root, EMPTY_TREE_SHA1,
        "a populated index is not the empty tree"
    );

    // Round-trip: read the tree back into a fresh index and re-write it — a
    // correct nested build is stable, and the deep file must survive.
    fs::write(repo.path().join("scratch.txt"), "dirty the index").unwrap();
    run_libra_command(&["add", "scratch.txt"], repo.path());
    let read = run_libra_command(&["read-tree", &root], repo.path());
    assert_eq!(
        read.status.code(),
        Some(0),
        "read-tree failed: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    let rewritten = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(
        stdout_trimmed(&rewritten),
        root,
        "read-tree then write-tree must reproduce the original tree id"
    );
}

#[test]
fn write_tree_json_reports_the_tree_id() {
    let repo = init_repo();
    fs::write(repo.path().join("f.txt"), "x").unwrap();
    run_libra_command(&["add", "f.txt"], repo.path());
    let out = run_libra_command(&["--json", "write-tree"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json_stdout(&out);
    let tree = json["data"]["tree"].as_str().expect("tree field");
    assert_eq!(tree.len(), 40, "SHA-1 tree id in JSON: {tree}");
}

#[test]
fn write_tree_outside_repository_is_an_error() {
    let dir = tempdir().expect("tempdir");
    let out = run_libra_command(&["write-tree"], dir.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "write-tree outside a repository is fatal: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// WT-07 / issue #476 M-ITA-WRITE W1: an intent-to-add entry is a placeholder
/// and must never enter a tree (`t2203:94`, `:114`).
#[test]
fn test_write_tree_skips_intent_to_add() {
    let repo = init_repo();
    let root = repo.path();
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    let add = run_libra_command(&["add", "tracked.txt"], root);
    assert!(
        add.status.success(),
        "add: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    let add_n = run_libra_command(&["add", "-N", "new.txt"], root);
    assert!(
        add_n.status.success(),
        "add -N: {}",
        String::from_utf8_lossy(&add_n.stderr)
    );

    let tree = stdout_trimmed(&run_libra_command(&["write-tree"], root));
    let listing = run_libra_command(&["ls-tree", "-r", "--name-only", &tree], root);
    assert!(
        listing.status.success(),
        "ls-tree: {}",
        String::from_utf8_lossy(&listing.stderr)
    );
    assert_eq!(
        stdout_trimmed(&listing),
        "tracked.txt",
        "write-tree must omit the intent-to-add entry"
    );
}

// ---------------------------------------------------------------------------
// Issue #1056: write-tree --prefix golden fixtures and regression gates
// ---------------------------------------------------------------------------

const F1_ROOT_OID: &str = "9d531ae8a171150e1fb674f4cb3cd2bfb2b991ae";
const F1_00_OID: &str = "e9daf4a92d968b17e551c6681c76c2864fa80e00";
const F1_AB_OID: &str = "f8afc4798ba81c152ca313148c665fd76d52ff1e";
const F1_SUB_OID: &str = "a8c7aeeba3eb6cb0bf20417a4debd717701ba142";
const F1B_ROOT_OID: &str = "f77ac8dd8b029c38b0575714b43d671c84b559a9";
const F3B_00_OID: &str = "99b60eafbf00400e826f7684cafb1ab1fbe2b9bb";

fn hash_blob_write(repo: &std::path::Path, content: &str) -> String {
    let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], repo, content);
    assert_eq!(
        out.status.code(),
        Some(0),
        "hash-object -w failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    stdout_trimmed(&out)
}

fn fixture_f1() -> tempfile::TempDir {
    let repo = init_repo();
    let root = repo.path();
    fs::create_dir_all(root.join("00")).unwrap();
    fs::create_dir_all(root.join("a/b")).unwrap();
    fs::create_dir_all(root.join("ita")).unwrap();
    fs::write(root.join("00/file"), "zero\n").unwrap();
    fs::write(root.join("a/b/file"), "nested\n").unwrap();
    fs::write(root.join("top"), "top\n").unwrap();
    fs::write(root.join("ita/new"), "new\n").unwrap();

    let add = run_libra_command(&["add", "00/file", "a/b/file", "top"], root);
    assert!(
        add.status.success(),
        "add F1 files: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let gitlink = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,1111111111111111111111111111111111111111,sub/link",
        ],
        root,
    );
    assert!(
        gitlink.status.success(),
        "add F1 gitlink: {}",
        String::from_utf8_lossy(&gitlink.stderr)
    );
    let ita = run_libra_command(&["add", "-N", "ita/new"], root);
    assert!(
        ita.status.success(),
        "add -N F1 ita: {}",
        String::from_utf8_lossy(&ita.stderr)
    );
    repo
}

/// F1B uses a scratch index outside the repository so Operation Log snapshots
/// never materialize the golden trees before `write-tree --index-file` runs.
fn fixture_f1b() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let repo = init_repo();
    let scratch = tempdir().expect("scratch index dir");
    let idx_path = scratch.path().join("f1b.index");
    let idx_str = idx_path.to_str().expect("utf8 index path").to_string();

    let oid_zero = hash_blob_write(repo.path(), "zero\n");
    let oid_nested = hash_blob_write(repo.path(), "nested\n");
    let oid_top = hash_blob_write(repo.path(), "top\n");

    for (oid, path) in [
        (&oid_zero, "00/file"),
        (&oid_nested, "a/b/file"),
        (&oid_top, "top"),
    ] {
        let out = run_libra_command(
            &[
                "update-index",
                "--index-file",
                &idx_str,
                "--add",
                "--cacheinfo",
                &format!("100644,{oid},{path}"),
            ],
            repo.path(),
        );
        assert!(
            out.status.success(),
            "populate F1B index {path}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    (repo, scratch, idx_str)
}

fn fixture_f2() -> tempfile::TempDir {
    let repo = init_repo();
    fs::create_dir_all(repo.path().join("001")).unwrap();
    fs::write(repo.path().join("001/file"), "one\n").unwrap();
    let add = run_libra_command(&["add", "001/file"], repo.path());
    assert!(add.status.success());
    repo
}

fn fixture_f3() -> tempfile::TempDir {
    let repo = init_repo();
    fs::create_dir_all(repo.path().join("00")).unwrap();
    fs::write(repo.path().join("00/file"), "zero\n").unwrap();
    assert!(
        run_libra_command(&["add", "00/file"], repo.path())
            .status
            .success()
    );
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644,2222222222222222222222222222222222222222,other/missing",
        ],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "add F3 missing blob: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    repo
}

fn fixture_f3b() -> tempfile::TempDir {
    let repo = init_repo();
    fs::create_dir_all(repo.path().join("00")).unwrap();
    fs::write(repo.path().join("00/file"), "zero\n").unwrap();
    assert!(
        run_libra_command(&["add", "00/file"], repo.path())
            .status
            .success()
    );
    let out = run_libra_command(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644,2222222222222222222222222222222222222222,00/missing",
        ],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "add F3B missing blob: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    repo
}

/// F4 uses a scratch index so no tree exists before `write-tree --index-file` runs.
fn fixture_f4() -> (tempfile::TempDir, tempfile::TempDir, String) {
    let repo = init_repo();
    let scratch = tempdir().expect("scratch index dir");
    let idx_path = scratch.path().join("f4.index");
    let idx_str = idx_path.to_str().expect("utf8 index path").to_string();

    let oid_zero = hash_blob_write(repo.path(), "zero\n");
    let oid_base = hash_blob_write(repo.path(), "base\n");
    let oid_ours = hash_blob_write(repo.path(), "ours\n");
    let oid_theirs = hash_blob_write(repo.path(), "theirs\n");

    let index_info = format!(
        "100644 {oid_zero} 0\t00/file\n\
         100644 {oid_base} 1\tconflict/file\n\
         100644 {oid_ours} 2\tconflict/file\n\
         100644 {oid_theirs} 3\tconflict/file\n"
    );
    let out = run_libra_command_with_stdin(
        &["update-index", "--index-file", &idx_str, "--index-info"],
        repo.path(),
        &index_info,
    );
    assert!(
        out.status.success(),
        "populate F4 unmerged index: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    (repo, scratch, idx_str)
}

#[test]
fn issue1056_prefix_oid() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=00/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_00_OID);
}

#[test]
fn issue1056_tree_object() {
    let (repo, _scratch, idx_str) = fixture_f1b();
    let before = run_libra_command(&["cat-file", "-e", F1_00_OID], repo.path());
    assert!(
        !before.status.success(),
        "golden subtree must not exist before write-tree runs"
    );

    let out = run_libra_command(
        &["write-tree", "--index-file", &idx_str, "--prefix=00/"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    let oid = stdout_trimmed(&out);
    assert_eq!(oid, F1_00_OID);

    let exists = run_libra_command(&["cat-file", "-e", &oid], repo.path());
    assert_eq!(exists.status.code(), Some(0));
    let kind = run_libra_command(&["cat-file", "-t", &oid], repo.path());
    assert_eq!(kind.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&kind), "tree");
}

#[test]
fn issue1056_trailing_slash() {
    let repo = fixture_f1();
    let with_slash = run_libra_command(&["write-tree", "--prefix=00/"], repo.path());
    let without_slash = run_libra_command(&["write-tree", "--prefix=00"], repo.path());
    assert_eq!(with_slash.status.code(), Some(0));
    assert_eq!(without_slash.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&without_slash), stdout_trimmed(&with_slash));
}

#[test]
fn issue1056_nested() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=a/b"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_AB_OID);
}

#[test]
fn issue1056_component_boundary() {
    let repo = fixture_f2();
    let out = run_libra_command(&["write-tree", "--prefix=00"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn issue1056_missing_exit() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=missing/"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn issue1056_missing_prefix_text() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=missing/"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("missing/"),
        "stderr must contain raw prefix 'missing/':\n{stderr}"
    );
}

#[test]
fn issue1056_missing_not_found() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=missing/"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        human.contains("not found"),
        "stderr must contain 'not found':\n{human}"
    );
    assert_eq!(report.error_code, "LBR-REPO-003");
}

#[test]
fn issue1056_empty_prefix() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix="], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_ROOT_OID);
}

#[test]
fn issue1056_duplicate_slash() {
    let repo = fixture_f1();
    let single = run_libra_command(&["write-tree", "--prefix=a/b"], repo.path());
    let double = run_libra_command(&["write-tree", "--prefix=a//b"], repo.path());
    assert_eq!(single.status.code(), Some(0));
    assert_eq!(double.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&double), stdout_trimmed(&single));
}

#[test]
fn issue1056_leading_slash() {
    let repo = fixture_f1();
    let single = run_libra_command(&["write-tree", "--prefix=/a"], repo.path());
    assert_eq!(single.status.code(), Some(128));
    let double = run_libra_command(&["write-tree", "--prefix=//a"], repo.path());
    assert_eq!(double.status.code(), Some(128));
}

#[test]
fn issue1056_slash_only() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=/"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn issue1056_dot_prefix() {
    let repo = fixture_f1();
    for bad in [".", "..", "./a", "a/./b"] {
        let out = run_libra_command(&["write-tree", &format!("--prefix={bad}")], repo.path());
        assert_eq!(out.status.code(), Some(128), "--prefix={bad} must exit 128");
    }
}

#[test]
fn issue1056_intent_to_add() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=ita/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), EMPTY_TREE_SHA1);
}

#[test]
fn issue1056_gitlink_prefix() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=sub/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_SUB_OID);
}

#[test]
fn issue1056_missing_root_side_effect() {
    let (repo, _scratch, idx_str) = fixture_f1b();
    // AC42: golden root tree must not exist before write-tree runs.
    let before = run_libra_command(&["cat-file", "-e", F1B_ROOT_OID], repo.path());
    assert!(
        !before.status.success(),
        "AC42: F1B root tree must not exist before write-tree --prefix=missing/"
    );

    let failed = run_libra_command(
        &["write-tree", "--index-file", &idx_str, "--prefix=missing/"],
        repo.path(),
    );
    assert_eq!(failed.status.code(), Some(128));

    // AC26: golden root tree must exist in object store after missing-prefix failure.
    let after = run_libra_command(&["cat-file", "-e", F1B_ROOT_OID], repo.path());
    assert_eq!(
        after.status.code(),
        Some(0),
        "AC26: F1B root tree must be written even when --prefix fails"
    );
}

#[test]
fn issue1056_missing_subtree_side_effect() {
    let (repo, _scratch, idx_str) = fixture_f1b();
    let before = run_libra_command(&["cat-file", "-e", F1_00_OID], repo.path());
    assert!(
        !before.status.success(),
        "F1B subtree must not exist before write-tree --prefix=missing/"
    );

    let failed = run_libra_command(
        &["write-tree", "--index-file", &idx_str, "--prefix=missing/"],
        repo.path(),
    );
    assert_eq!(failed.status.code(), Some(128));

    // AC27: golden 00/ subtree must exist in object store after missing-prefix failure.
    let after = run_libra_command(&["cat-file", "-e", F1_00_OID], repo.path());
    assert_eq!(
        after.status.code(),
        Some(0),
        "AC27: F1B subtree 00/ must be written even when --prefix fails"
    );
}

#[test]
fn issue1056_blob_prefix() {
    let repo = fixture_f1();
    let out = run_libra_command(&["write-tree", "--prefix=top"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("prefix top not found"),
        "stderr must contain 'prefix top not found':\n{stderr}"
    );
}

#[test]
fn issue1056_external_missing() {
    let repo = fixture_f3();
    let out = run_libra_command(&["write-tree", "--prefix=00/"], repo.path());
    assert!(!out.status.success());
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

#[test]
fn issue1056_external_missing_ok() {
    let repo = fixture_f3();
    let out = run_libra_command(&["write-tree", "--missing-ok", "--prefix=00/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_00_OID);
}

#[test]
fn issue1056_internal_missing_ok() {
    let repo = fixture_f3b();
    let out = run_libra_command(&["write-tree", "--missing-ok", "--prefix=00/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F3B_00_OID);
}

#[test]
fn issue1056_unmerged_prefixed() {
    let (repo, _scratch, idx_str) = fixture_f4();
    let before = run_libra_command(&["cat-file", "-e", F1_00_OID], repo.path());
    assert!(
        !before.status.success(),
        "F4 subtree must not exist before write-tree"
    );

    let out = run_libra_command(
        &["write-tree", "--index-file", &idx_str, "--prefix=00/"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(out.stdout.is_empty(), "AC36: stdout must be empty");
    let (human, report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        human.contains("unmerged"),
        "AC34: stderr must contain 'unmerged':\n{human}"
    );
    assert_eq!(report.error_code, "LBR-CONFLICT-001");

    // AC38: rejecting unmerged index must not write any tree objects.
    let after = run_libra_command(&["cat-file", "-e", F1_00_OID], repo.path());
    assert!(
        !after.status.success(),
        "AC38: unmerged refusal must not write subtree to object store"
    );
}

#[test]
fn issue1056_json() {
    let repo = fixture_f1();
    let text = run_libra_command(&["write-tree", "--prefix=00/"], repo.path());
    assert_eq!(text.status.code(), Some(0));
    let expected = stdout_trimmed(&text);

    let out = run_libra_command(&["--json", "write-tree", "--prefix=00/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["tree"].as_str(), Some(expected.as_str()));
}

#[test]
fn issue1056_replace_root() {
    let repo = fixture_f1();
    // Materialize root and subtree objects so `libra replace` can validate them.
    let root_out = run_libra_command(&["write-tree"], repo.path());
    assert_eq!(root_out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&root_out), F1_ROOT_OID);

    let rep = run_libra_command(&["replace", F1_ROOT_OID, F1_00_OID], repo.path());
    assert_eq!(
        rep.status.code(),
        Some(0),
        "libra replace failed: {}",
        String::from_utf8_lossy(&rep.stderr)
    );

    let out = run_libra_command(&["write-tree", "--prefix=00/"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout_trimmed(&out), F1_00_OID);
}
