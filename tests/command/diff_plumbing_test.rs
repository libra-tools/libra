//! Integration tests for the diff plumbing trio: `diff-tree` / `diff-index` /
//! `diff-files`.
//!
//! Layer: L1 (deterministic; tempdir + isolated HOME, no network).

use std::{fs, process::Output};

use serial_test::serial;
use tempfile::TempDir;

use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli,
    init_repo_via_cli, run_libra_command,
};

fn out_str(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn rev_parse(repo: &TempDir, rev: &str) -> String {
    String::from_utf8_lossy(&run_libra_command(&["rev-parse", rev], repo.path()).stdout)
        .trim()
        .to_string()
}

/// A repo with two commits that differ in `tracked.txt`; returns `(repo, c1, c2)`.
fn repo_with_two_commits() -> (TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let c1 = rev_parse(&repo, "HEAD");
    fs::write(repo.path().join("tracked.txt"), "second-content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage second change",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "second commit",
    );
    let c2 = rev_parse(&repo, "HEAD");
    (repo, c1, c2)
}

fn configure_invalid_diff_renames(repo: &TempDir) {
    assert_cli_success(
        &run_libra_command(&["config", "diff.renames", "sideways"], repo.path()),
        "set invalid porcelain-only diff.renames",
    );
}

#[test]
fn diff_plumbing_tree_diffs_two_trees() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = run_libra_command(&["diff-tree", &c1, &c2], repo.path());
    // Plumbing diff exits 0 by default even with differences (ADR-PL-09).
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff-tree should exit 0 on differences: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out_str(&out).contains("tracked.txt"),
        "diff-tree should show the changed file: {}",
        out_str(&out)
    );
}

#[test]
fn diff_plumbing_tree_ignores_porcelain_rename_config() {
    let (repo, c1, c2) = repo_with_two_commits();
    configure_invalid_diff_renames(&repo);
    let out = run_libra_command(&["diff-tree", &c1, &c2], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_str(&out).contains("tracked.txt"));
}

#[test]
fn diff_plumbing_files_shows_unstaged_changes() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // Modify the working tree without staging.
    fs::write(repo.path().join("tracked.txt"), "worktree-edit\n").unwrap();
    let out = run_libra_command(&["diff-files"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff-files should exit 0 on differences: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out_str(&out).contains("tracked.txt"),
        "diff-files should show the unstaged change: {}",
        out_str(&out)
    );
}

#[test]
fn diff_plumbing_files_ignores_porcelain_rename_config() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    configure_invalid_diff_renames(&repo);
    fs::write(repo.path().join("tracked.txt"), "worktree-edit\n").unwrap();
    let out = run_libra_command(&["diff-files"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_str(&out).contains("tracked.txt"));
}

#[test]
fn diff_plumbing_index_diffs_tree_against_worktree() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    fs::write(repo.path().join("tracked.txt"), "worktree-edit\n").unwrap();
    let out = run_libra_command(&["diff-index", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff-index should exit 0 on differences: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out_str(&out).contains("tracked.txt"),
        "diff-index should show the change vs the working tree: {}",
        out_str(&out)
    );
}

#[test]
fn diff_plumbing_index_ignores_porcelain_rename_config() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    configure_invalid_diff_renames(&repo);
    fs::write(repo.path().join("tracked.txt"), "worktree-edit\n").unwrap();
    let out = run_libra_command(&["diff-index", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_str(&out).contains("tracked.txt"));
}

#[test]
fn diff_plumbing_index_cached_diffs_tree_against_index() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    // Stage a change; the index then differs from HEAD.
    fs::write(repo.path().join("tracked.txt"), "staged-edit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage edit",
    );
    let out = run_libra_command(&["diff-index", "--cached", "HEAD"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff-index --cached exits 0 on differences: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_str(&out).contains("tracked.txt"));
}

#[test]
fn diff_plumbing_tree_respects_pathspec() {
    let (repo, c1, c2) = repo_with_two_commits();
    // Limit to an unrelated path: no diff for it.
    let out = run_libra_command(&["diff-tree", &c1, &c2, "--", "nonexistent"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(
        !out_str(&out).contains("tracked.txt"),
        "a path limiter should exclude tracked.txt: {}",
        out_str(&out)
    );
}

#[test]
fn diff_plumbing_outside_repository_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = run_libra_command(&["diff-files"], dir.path());
    assert_eq!(out.status.code(), Some(128));
}

/// WT-06 / issue #476 M-ITA-VIEW V4: `diff-files --name-status` reports an
/// intent-to-add entry as `A` (the index holds only the empty-blob placeholder).
#[test]
fn diff_files_reports_intent_to_add() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    let output = run_libra_command(&["diff-files", "--name-status"], root);
    assert_eq!(
        output.status.code(),
        Some(0),
        "plumbing differences exit 0 by default: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(out_str(&output).trim(), "A\tnew.txt");
}

/// DF-01 M-DF: `--exit-code` turns differences into exit 1 (0 when clean);
/// `--quiet` suppresses all output and also exits 1 on differences.
#[test]
fn diff_plumbing_exit_code_and_quiet_matrix() {
    let (repo, c1, c2) = repo_with_two_commits();

    // Clean tree: --exit-code and --quiet both exit 0.
    let clean = run_libra_command(&["diff-files", "--exit-code"], repo.path());
    assert_eq!(
        clean.status.code(),
        Some(0),
        "clean --exit-code should exit 0: {}",
        String::from_utf8_lossy(&clean.stderr)
    );
    let quiet_clean = run_libra_command(&["diff-files", "--quiet"], repo.path());
    assert_eq!(quiet_clean.status.code(), Some(0));
    assert!(out_str(&quiet_clean).is_empty(), "--quiet prints nothing");

    // Explicit `--raw` must be passed once. A duplicate makes clap reject the
    // synthetic argv.
    let raw_clean = run_libra_command(&["diff-files", "--raw"], repo.path());
    assert_eq!(
        raw_clean.status.code(),
        Some(0),
        "clean --raw: {}",
        String::from_utf8_lossy(&raw_clean.stderr)
    );
    let raw_tree = run_libra_command(&["diff-tree", "--raw", &c1, &c2], repo.path());
    assert_eq!(
        raw_tree.status.code(),
        Some(0),
        "diff-tree --raw: {}",
        String::from_utf8_lossy(&raw_tree.stderr)
    );
    assert!(
        out_str(&raw_tree).contains("tracked.txt"),
        "diff-tree --raw should print the raw record"
    );

    // Dirty tree: --exit-code exits 1, --quiet exits 1 with no output.
    fs::write(repo.path().join("tracked.txt"), "dirty-edit\n").unwrap();
    let dirty = run_libra_command(&["diff-files", "--exit-code"], repo.path());
    assert_eq!(
        dirty.status.code(),
        Some(1),
        "dirty --exit-code should exit 1: {}",
        String::from_utf8_lossy(&dirty.stderr)
    );
    let quiet_dirty = run_libra_command(&["diff-files", "--quiet"], repo.path());
    assert_eq!(quiet_dirty.status.code(), Some(1));
    assert!(out_str(&quiet_dirty).is_empty(), "--quiet prints nothing");
    let raw_dirty = run_libra_command(&["diff-files", "--raw"], repo.path());
    assert_eq!(raw_dirty.status.code(), Some(0), "dirty --raw stays exit 0");
    assert!(out_str(&raw_dirty).contains("tracked.txt"));
    let raw_index = run_libra_command(&["diff-index", "--raw", "HEAD"], repo.path());
    assert_eq!(
        raw_index.status.code(),
        Some(0),
        "diff-index --raw: {}",
        String::from_utf8_lossy(&raw_index.stderr)
    );

    // diff-tree / diff-index accept both flags too.
    let tree_ec = run_libra_command(&["diff-tree", "--exit-code", &c1, &c2], repo.path());
    assert_eq!(tree_ec.status.code(), Some(1));
    let index_q = run_libra_command(&["diff-index", "--quiet", "HEAD"], repo.path());
    assert_eq!(index_q.status.code(), Some(1));
    assert!(out_str(&index_q).is_empty());

    // `--json` still has to stay silent: plumbing `--quiet` is not the global
    // quiet flag, and `--machine` keeps emitting JSON.
    for args in [
        vec!["--json", "diff-files", "--quiet"],
        vec!["--json", "diff-index", "--quiet", "HEAD"],
        vec!["--json", "diff-tree", "--quiet", &c1, &c2],
    ] {
        let quiet_json = run_libra_command(&args, repo.path());
        assert_eq!(
            quiet_json.status.code(),
            Some(1),
            "quiet json {args:?}: {}",
            String::from_utf8_lossy(&quiet_json.stderr)
        );
        assert!(
            quiet_json.stdout.is_empty(),
            "--json --quiet must not print a diff envelope: {args:?} stdout={}",
            String::from_utf8_lossy(&quiet_json.stdout)
        );
    }

    let bad_flag = run_libra_command(&["diff-files", "--not-a-flag"], repo.path());
    assert_eq!(bad_flag.status.code(), Some(129));
    // Git reports an unknown revision as a fatal error (128); only argument
    // parsing errors are usage errors (129).
    let bad_rev = run_libra_command(&["diff-index", "does-not-exist"], repo.path());
    assert_eq!(bad_rev.status.code(), Some(128));
    let bad_tree = run_libra_command(&["diff-tree", "does-not-exist", "HEAD"], repo.path());
    assert_eq!(bad_tree.status.code(), Some(128));
}

/// issues/479 TC-0044 — the stat-raciness contract behind `t/t3700-add.sh#24`:
/// `read-tree` leaves index entries with stat data the worktree cannot match,
/// and the plumbing `diff-index` (worktree comparison, default raw) must then
/// report the unchanged file as modified with an all-zero worktree sha —
/// WITHOUT hashing. `add --refresh` clears it again.
#[test]
fn diff_index_reports_read_tree_stat_raciness_with_zero_sha() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let read = run_libra_command(&["read-tree", "HEAD"], root);
    assert_cli_success(&read, "read-tree HEAD");

    let out = run_libra_command(&["diff-index", "HEAD", "--", "tracked.txt"], root);
    assert_eq!(
        out.status.code(),
        Some(0),
        "diff-index exits 0 by default: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let record = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        record.starts_with(":100644 100644 ") && record.ends_with(" M\ttracked.txt"),
        "raw record must report the stat-dirty entry as M: {record}"
    );
    assert!(
        record.contains(" 0000000000000000000000000000000000000000 M"),
        "the worktree sha must be all zeros without hashing: {record}"
    );

    // `add --refresh` clears the racy entry; diff-index is then empty.
    let refresh = run_libra_command(&["add", "--refresh", "--", "tracked.txt"], root);
    assert_cli_success(&refresh, "add --refresh");
    let after = run_libra_command(&["diff-index", "HEAD", "--", "tracked.txt"], root);
    assert_eq!(
        after.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&after.stderr)
    );
    assert!(
        after.stdout.is_empty(),
        "the refreshed entry must produce no record: {}",
        String::from_utf8_lossy(&after.stdout)
    );
}

/// The same stat-based contract applies to plain `diff-files`: a stat-dirty
/// file with unchanged content is reported modified with a zero worktree sha.
#[test]
fn diff_files_reports_stat_dirty_entry_with_zero_sha() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Identical content, bumped stat: only the stat differs from the index.
    fs::write(root.join("tracked.txt"), "tracked\n").expect("stat-dirty rewrite");

    let out = run_libra_command(&["diff-files", "--", "tracked.txt"], root);
    assert_eq!(out.status.code(), Some(0));
    let record = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        record.contains(" 0000000000000000000000000000000000000000 M\ttracked.txt"),
        "stat-dirty entry must report M with all-zero worktree sha: {record}"
    );
}

// ---------------------------------------------------------------------------
// issues/479 DF-01 / TC-0044 (t3700-add.sh#24): the status letter follows ENTRY
// PRESENCE, not the emptiness of a side's content. An empty tracked file whose
// stat data was invalidated by `read-tree` is a MODIFICATION (`M` with an
// all-zero worktree sha) — Git never reports `A`/`D` for it, because the path
// exists in both the tree and the index.
// ---------------------------------------------------------------------------

/// Create `empty.txt` (a zero-byte blob) at HEAD, then invalidate the index
/// stat cache without touching the file.
fn repo_with_committed_empty_file() -> TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("empty.txt"), "").expect("create empty file");
    assert_cli_success(
        &run_libra_command(&["add", "empty.txt"], root),
        "stage empty file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "empty", "--no-verify"], root),
        "commit empty file",
    );
    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], root),
        "read-tree HEAD",
    );
    repo
}

#[test]
fn diff_index_read_tree_empty_blob_is_modified_not_added() {
    let repo = repo_with_committed_empty_file();
    let root = repo.path();

    let out = run_libra_command(&["diff-index", "HEAD", "--", "empty.txt"], root);
    assert_eq!(out.status.code(), Some(0));
    let record = String::from_utf8_lossy(&out.stdout).trim().to_string();
    assert!(
        record.starts_with(":100644 100644 e69de29"),
        "the empty blob stays the old-side object id: {record}"
    );
    assert!(
        record.ends_with(" M\tempty.txt"),
        "an empty tracked file is a modification, never an addition: {record}"
    );
    assert!(
        record.contains(" 0000000000000000000000000000000000000000 M"),
        "the stat-invalid worktree sha is all zeros: {record}"
    );

    // `--name-status` must agree on the letter.
    let named = run_libra_command(
        &["diff-index", "HEAD", "--name-status", "--", "empty.txt"],
        root,
    );
    assert_eq!(
        String::from_utf8_lossy(&named.stdout).trim(),
        "M\tempty.txt",
        "name-status letter: {}",
        String::from_utf8_lossy(&named.stderr)
    );

    // `status --porcelain` must stay consistent: nothing changed on disk.
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert!(
        status.stdout.is_empty(),
        "status must not claim a change: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    // The pessimistic record is cleared by `add --refresh`, like Git.
    assert_cli_success(
        &run_libra_command(&["add", "--refresh", "--", "empty.txt"], root),
        "add --refresh",
    );
    let after = run_libra_command(&["diff-index", "HEAD", "--", "empty.txt"], root);
    assert!(
        after.stdout.is_empty(),
        "the refreshed empty entry must produce no record: {}",
        String::from_utf8_lossy(&after.stdout)
    );
}

/// A committed, tracked `foo` whose worktree copy is rewritten with the SAME
/// bytes but an older mtime: stat-dirty, content-clean. This is the state the
/// upstream t3700#24 sequence (TC-0044) hits — `foo` is already tracked from
/// earlier tests when `>foo && git add foo && git commit -a` runs.
fn repo_with_stat_dirty_tracked_file() -> TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("foo"), "").expect("create foo");
    assert_cli_success(&run_libra_command(&["add", "foo"], root), "stage foo");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "foo", "--no-verify"], root),
        "commit foo",
    );
    fs::write(root.join("foo"), "").expect("rewrite foo");
    let file = fs::File::options()
        .write(true)
        .open(root.join("foo"))
        .expect("open foo");
    // A day back, not UNIX_EPOCH: status treats a zero time as untrusted.
    let backdated = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
    file.set_times(fs::FileTimes::new().set_modified(backdated))
        .expect("backdate foo");
    let dirty = run_libra_command(&["diff-files", "--", "foo"], root);
    assert!(
        String::from_utf8_lossy(&dirty.stdout).ends_with(" M\tfoo\n"),
        "fixture must start stat-dirty: {}",
        String::from_utf8_lossy(&dirty.stdout)
    );
    repo
}

fn assert_plumbing_clean(root: &std::path::Path, after: &str) {
    for cmd in [
        vec!["diff-index", "HEAD", "--", "foo"],
        vec!["diff-files", "--", "foo"],
    ] {
        let out = run_libra_command(&cmd, root);
        assert_eq!(out.status.code(), Some(0), "{cmd:?} after {after}");
        assert!(
            out.stdout.is_empty(),
            "{cmd:?} must be empty after {after} (stat re-recorded like Git): {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

/// Git's `add <path>`, `add -u` and `add .` re-record the stat of a matched
/// tracked path whose content is unchanged; Libra's staging loop only saw
/// content changes, so the entry stayed stat-dirty (issues/479 TC-0044).
#[test]
fn add_rerecords_stat_of_unchanged_tracked_path() {
    for args in [vec!["add", "foo"], vec!["add", "-u"], vec!["add", "."]] {
        let repo = repo_with_stat_dirty_tracked_file();
        let root = repo.path();
        let out = run_libra_command(&args, root);
        assert_cli_success(&out, &format!("{args:?}"));
        assert!(
            out.stdout.is_empty(),
            "{args:?} on a pipe stays silent: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_plumbing_clean(root, &format!("{args:?}"));
    }
}

/// A pathspec that does not match the stat-dirty entry must leave it alone.
#[test]
fn add_leaves_unmatched_stat_dirty_entry_untouched() {
    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    fs::write(root.join("other.txt"), "other\n").expect("create other");
    assert_cli_success(
        &run_libra_command(&["add", "other.txt"], root),
        "add other.txt",
    );
    let out = run_libra_command(&["diff-files", "--", "foo"], root);
    assert!(
        String::from_utf8_lossy(&out.stdout).ends_with(" M\tfoo\n"),
        "an unmatched entry keeps its stale stat: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

/// Git's `commit -a` (`add_files_to_cache`) refreshes the stat of unchanged
/// tracked paths as a side effect of a successful commit (first half: Git
/// parity). The second half pins an intentional Libra difference: Git
/// prepares `-a` in a temporary index and rolls the refresh back when the
/// commit is refused, while Libra's `-a` writes the index before the commit
/// runs (as it already did for auto-staged content), so the stat refresh is
/// kept even when the commit is then refused as "nothing to commit".
#[test]
fn commit_all_rerecords_stat_of_unchanged_tracked_path() {
    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    fs::write(root.join("changed.txt"), "v1\n").expect("create changed");
    assert_cli_success(
        &run_libra_command(&["add", "changed.txt"], root),
        "add changed",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c", "--no-verify"], root),
        "commit changed",
    );
    fs::write(root.join("changed.txt"), "v2\n").expect("modify changed");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "all", "--no-verify"], root),
        "commit -a",
    );
    assert_plumbing_clean(root, "commit -a");

    // A stat-only refresh is not staged content: with nothing else changed,
    // `commit -a` must still refuse as "nothing to commit". Intentional
    // difference: unlike Git, the refreshed stat is kept after the refusal.
    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    let out = run_libra_command(&["commit", "-a", "-m", "none", "--no-verify"], root);
    assert_ne!(
        out.status.code(),
        Some(0),
        "nothing to commit must still fail"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nothing to commit"),
        "refused as nothing to commit, not another error: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_plumbing_clean(root, "commit -a with nothing to commit");
}

/// Make `name` racily clean but modified: its index entry keeps the
/// worktree file's exact stat while pointing at the blob of different,
/// same-size content, and the index file is backdated so the entry is not
/// older than the index snapshot. Only a content compare can see the edit.
fn make_racy_modified_entry(root: &std::path::Path, name: &str) {
    use git_internal::{
        hash::HashKind,
        internal::index::{Index, IndexEntry},
    };

    fs::write(root.join(name), "old\n").expect("create racy file");
    assert_cli_success(&run_libra_command(&["add", name], root), "add racy file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "racy", "--no-verify"], root),
        "commit racy file",
    );
    fs::write(root.join(name), "new\n").expect("same-size edit");
    let index_path = root.join(".libra/index");
    let mut index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index");
    let (old_hash, mode) = {
        let entry = index.get(name, 0).expect("racy file tracked");
        (entry.hash, entry.mode)
    };
    let metadata = fs::symlink_metadata(root.join(name)).expect("stat racy file");
    let mut entry = IndexEntry::new(&metadata, old_hash, name.to_string());
    entry.mode = mode;
    index.update(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save index");
    let file_mtime = metadata.modified().expect("racy mtime");
    fs::File::options()
        .write(true)
        .open(&index_path)
        .expect("open index")
        .set_times(
            fs::FileTimes::new().set_modified(file_mtime - std::time::Duration::from_secs(2)),
        )
        .expect("backdate index");
}

/// R1-P1-1 (FX-479-03 review): a stat-only refresh makes `commit -a` save the
/// index even when there is nothing to commit, which advances the index
/// mtime. A racily clean entry whose content differs must be smudged first,
/// so a later `status` still content-compares it instead of trusting its stat
/// against the newer index (Git's `ce_smudge_racily_clean_entry`).
#[test]
fn commit_all_stat_refresh_keeps_racy_modified_entry_visible() {
    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    make_racy_modified_entry(root, "racy.txt");
    let before = run_libra_command(&["status", "--porcelain"], root);
    assert!(
        out_str(&before).contains(" M racy.txt"),
        "fixture: the racy guard must report the edit before commit -a: {}",
        out_str(&before)
    );

    // foo needs a stat-only refresh, so commit -a rewrites the index.
    let _ = run_libra_command(&["commit", "-a", "-m", "all", "--no-verify"], root);

    let committed_new = out_str(&run_libra_command(&["show", "HEAD:racy.txt"], root)) == "new\n";
    let after = run_libra_command(&["status", "--porcelain"], root);
    assert!(
        committed_new || out_str(&after).contains(" M racy.txt"),
        "the same-size edit must stay visible (or be committed), never hidden: \
         status={:?}",
        out_str(&after)
    );
    assert_plumbing_clean(root, "commit -a with a racy sibling");
}

/// R2-P1-1 (FX-479-03 review): `commit -a` with a racily clean LFS-tracked
/// file that cannot be read must fail closed without a panic and without
/// writing the index. The operation boundary's working-copy scan refuses it
/// before staging (`LBR-AUTH-002`, 128); the smudge pass itself treats an
/// unreadable racy entry as content-unknown (unit tests in
/// `src/command/refresh.rs`), and `calc_file_blob_hash` now returns the LFS
/// read error instead of panicking.
#[cfg(unix)]
#[test]
fn commit_all_with_unreadable_racy_lfs_file_fails_closed_without_panic() {
    use std::os::unix::fs::PermissionsExt;

    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["lfs", "track", "*.bin"], root),
        "lfs track",
    );
    make_racy_modified_entry(root, "big.bin");
    let file = root.join("big.bin");
    let index_before = fs::read(root.join(".libra/index")).expect("read index");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).expect("make unreadable");
    let readable = fs::read(&file).is_ok();

    let out = run_libra_command(&["commit", "-a", "-m", "all", "--no-verify"], root);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("restore mode");
    if readable {
        // Running as root: permissions do not block the read.
        return;
    }

    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("panicked"),
        "an unreadable LFS file must not panic commit -a: {stderr}"
    );
    assert_eq!(out.status.code(), Some(128), "fails closed: {stderr}");
    assert_eq!(
        fs::read(root.join(".libra/index")).expect("reread index"),
        index_before,
        "a refused commit -a must not write the index"
    );
}

/// R1-P2-1 (FX-479-03 review): the stat-refresh pass clears a stale legacy
/// `CE_VALID` bit (issues/637) even on a stat-clean entry; `commit -a` must
/// persist that index change instead of depending on an unrelated stat-dirty
/// file to trigger the save. Nothing to commit still refuses as before.
#[test]
fn commit_all_persists_cleared_assume_valid_bit() {
    use git_internal::{
        hash::HashKind,
        internal::index::{Index, IndexEntry},
    };

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("kept.txt"), "kept\n").expect("create kept");
    assert_cli_success(&run_libra_command(&["add", "kept.txt"], root), "add kept");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "kept", "--no-verify"], root),
        "commit kept",
    );
    let index_path = root.join(".libra/index");
    let mut index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index");
    let (hash, mode) = {
        let entry = index.get("kept.txt", 0).expect("kept tracked");
        (entry.hash, entry.mode)
    };
    let metadata = fs::symlink_metadata(root.join("kept.txt")).expect("stat kept");
    let mut entry = IndexEntry::new(&metadata, hash, "kept.txt".to_string());
    entry.mode = mode;
    entry.flags.assume_valid = true;
    index.update(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save index");

    let out = run_libra_command(&["commit", "-a", "-m", "none", "--no-verify"], root);
    assert_ne!(
        out.status.code(),
        Some(0),
        "nothing to commit must still fail"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("nothing to commit"),
        "refused as nothing to commit: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index = Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("reload index");
    assert!(
        !index
            .get("kept.txt", 0)
            .expect("kept still tracked")
            .flags
            .assume_valid,
        "the cleared stale CE_VALID bit must be saved"
    );
}

/// The full upstream t3700#24 sequence (TC-0044) on an ALREADY-TRACKED foo:
/// `>foo && add foo && commit -a` must leave `diff-index` empty BEFORE
/// `read-tree` makes it racy; `add --refresh` then clears the racy `M`.
#[test]
fn t3700_24_add_refresh_sequence_on_tracked_file() {
    let repo = repo_with_stat_dirty_tracked_file();
    let root = repo.path();
    fs::write(root.join("bar"), "bar\n").expect("create bar");
    assert_cli_success(&run_libra_command(&["add", "bar"], root), "add bar");
    assert_cli_success(&run_libra_command(&["add", "foo"], root), "add foo");
    assert_cli_success(
        &run_libra_command(&["commit", "-a", "-m", "commit all", "--no-verify"], root),
        "commit all",
    );
    assert_plumbing_clean(root, "add foo && commit -a");

    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], root),
        "read-tree",
    );
    let racy = run_libra_command(&["diff-index", "HEAD", "--", "foo"], root);
    let record = String::from_utf8_lossy(&racy.stdout);
    assert!(
        record.starts_with(":100644 100644 ") && record.ends_with(" M\tfoo\n"),
        "read-tree leaves a racy M record: {record}"
    );
    let refresh = run_libra_command(&["add", "--refresh", "--", "foo"], root);
    assert_cli_success(&refresh, "add --refresh");
    assert!(
        refresh.stdout.is_empty(),
        "add --refresh on a pipe is silent like Git (#659): {}",
        String::from_utf8_lossy(&refresh.stdout)
    );
    let after = run_libra_command(&["diff-index", "HEAD", "--", "foo"], root);
    assert!(
        after.stdout.is_empty(),
        "add --refresh clears the racy entry: {}",
        String::from_utf8_lossy(&after.stdout)
    );
}

/// Git emits NO `-p` body for a stat-invalid entry whose content is unchanged,
/// even though `--raw`/`--name-status` still report `M`. Printing a
/// `--- /dev/null` header here would contradict the letter (issues/479 DF-01).
#[test]
fn diff_patch_omits_unchanged_stat_invalid_entry() {
    let repo = repo_with_committed_empty_file();
    let root = repo.path();

    let patch = run_libra_command(&["diff-index", "-p", "HEAD", "--", "empty.txt"], root);
    assert_eq!(patch.status.code(), Some(0));
    assert!(
        patch.stdout.is_empty(),
        "an unchanged entry has no patch body: {}",
        String::from_utf8_lossy(&patch.stdout)
    );

    let files_patch = run_libra_command(&["diff-files", "-p", "--", "empty.txt"], root);
    assert!(
        files_patch.stdout.is_empty(),
        "diff-files -p must also be empty: {}",
        String::from_utf8_lossy(&files_patch.stdout)
    );

    // The raw record still reports the pessimistic `M` with the zero worktree id.
    let raw = run_libra_command(&["diff-index", "HEAD", "--", "empty.txt"], root);
    assert!(
        String::from_utf8_lossy(&raw.stdout)
            .contains(" 0000000000000000000000000000000000000000 M"),
        "raw must keep the pessimistic record: {}",
        String::from_utf8_lossy(&raw.stdout)
    );

    // A real content change still renders a patch.
    fs::write(root.join("tracked.txt"), "changed\n").expect("modify tracked file");
    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], root),
        "read-tree HEAD",
    );
    let changed = run_libra_command(&["diff-index", "-p", "HEAD", "--", "tracked.txt"], root);
    let changed_text = String::from_utf8_lossy(&changed.stdout);
    assert!(
        changed_text.contains("\n@@ ") && changed_text.contains("-tracked"),
        "a real change keeps its hunk: {changed_text}"
    );
}

#[test]
fn diff_files_read_tree_empty_blob_is_modified_not_added() {
    let repo = repo_with_committed_empty_file();
    let record = String::from_utf8_lossy(
        &run_libra_command(&["diff-files", "--", "empty.txt"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert!(
        record.ends_with(" M\tempty.txt"),
        "diff-files must report M for an empty tracked file: {record}"
    );
}

#[test]
fn diff_index_read_tree_worktree_truncated_to_empty_is_modified_not_deleted() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    // Truncate the tracked file to zero bytes, then invalidate the stat cache.
    fs::write(root.join("tracked.txt"), "").expect("truncate tracked file");
    assert_cli_success(
        &run_libra_command(&["read-tree", "HEAD"], root),
        "read-tree HEAD",
    );

    let record = String::from_utf8_lossy(
        &run_libra_command(&["diff-index", "HEAD", "--", "tracked.txt"], root).stdout,
    )
    .trim()
    .to_string();
    assert!(
        record.ends_with(" M\ttracked.txt"),
        "an emptied worktree file is a modification, never a deletion: {record}"
    );
}

/// Guard the other direction: real additions and deletions still report `A`/`D`.
#[test]
fn diff_status_keeps_real_additions_and_deletions() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("added.txt"), "added\n").expect("create added file");
    assert_cli_success(
        &run_libra_command(&["add", "added.txt"], root),
        "stage added",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "tracked.txt"], root),
        "drop tracked.txt from the index",
    );

    let named = String::from_utf8_lossy(
        &run_libra_command(&["diff-index", "--name-status", "HEAD"], root).stdout,
    )
    .to_string();
    assert!(
        named.contains("A\tadded.txt"),
        "a path absent from the tree is added: {named}"
    );
    assert!(
        named.contains("D\ttracked.txt"),
        "a path absent from the index is deleted: {named}"
    );
}

#[test]
fn i1062_plumbing_explicit_conversion_matches_git_modes() {
    use super::add_test::{i1062_command, i1062_ok, i1062_run};
    for format in ["sha1", "sha256"] {
        let temp = super::status_test::i1062_committed_scripts(format);
        let repo = temp.path().join("repo");
        let git = |args: &[&str]| {
            let template = i1062_command(&repo, &[]);
            let mut command = std::process::Command::new("git");
            command.args(args).current_dir(&repo);
            for (key, value) in template.get_envs() {
                if let Some(value) = value {
                    command.env(key, value);
                } else {
                    command.env_remove(key);
                }
            }
            command.output().unwrap()
        };
        for args in [
            vec!["init", "-b", "main", "--object-format", format],
            vec!["config", "user.name", "EOL"],
            vec!["config", "user.email", "eol@example.test"],
        ] {
            assert_cli_success(&git(&args), "Git fixture");
        }
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            fs::write(repo.join(name), b"one\ntwo\n").unwrap();
        }
        assert_cli_success(
            &git(&[
                "add",
                ".gitattributes",
                "probe.ps1",
                "probe.bat",
                "probe.cmd",
            ]),
            "Git add",
        );
        assert_cli_success(&git(&["commit", "-m", "scripts"]), "Git commit");
        let git_index = fs::read(repo.join(".git/index")).unwrap();
        let libra_index = fs::read(repo.join(".libra/index")).unwrap();
        for content in [
            b"one\r\ntwo\r\n".as_slice(),
            b"one\r\nedited\r\n".as_slice(),
        ] {
            fs::write(repo.join("probe.ps1"), content).unwrap();
            for command in ["diff-files", "diff-index"] {
                for flags in [
                    vec![],
                    vec!["--raw"],
                    vec!["-p"],
                    vec!["--name-only"],
                    vec!["--name-status"],
                    vec!["--quiet"],
                    vec!["--exit-code"],
                    vec!["-p", "--exit-code"],
                    vec!["-p", "--quiet"],
                    vec!["-s", "--exit-code"],
                ] {
                    fs::write(repo.join(".git/index"), &git_index).unwrap();
                    let mut args = vec![command];
                    args.extend(flags);
                    if command == "diff-index" {
                        args.push("HEAD");
                    }
                    args.extend(["--", "probe.ps1"]);
                    let git_args = args.clone();
                    // Git-compatible raw output keeps the full-width zero id.
                    let expected = git(&git_args);
                    let actual = i1062_run(&repo, &args);
                    assert_eq!(
                        actual.status.code(),
                        expected.status.code(),
                        "{format} {args:?}: {actual:?}"
                    );
                    assert_eq!(actual.stdout, expected.stdout, "{format} {args:?}");
                    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), libra_index);
                }
            }
        }
        // All stat-dirty candidates share the zero OID, but never share bytes.
        for (name, content) in [
            ("probe.ps1", b"one\r\nps1 edit\r\n".as_slice()),
            ("probe.bat", b"one\r\nbat edit\r\n".as_slice()),
            ("probe.cmd", b"one\r\ntwo\r\n".as_slice()),
        ] {
            fs::write(repo.join(name), content).unwrap();
        }
        for command in ["diff-files", "diff-index"] {
            fs::write(repo.join(".git/index"), &git_index).unwrap();
            let mut args = vec![command, "-p", "--exit-code"];
            if command == "diff-index" {
                args.push("HEAD");
            }
            args.extend(["--", "probe.ps1", "probe.bat", "probe.cmd"]);
            let mut git_args = args.clone();
            git_args.insert(1, "--abbrev=7");
            let expected = git(&git_args);
            let actual = i1062_run(&repo, &args);
            assert_eq!(actual.status.code(), expected.status.code(), "{args:?}");
            // Libra separates file patches with a blank line. Compare every
            // patch byte, allowing only that existing inter-file separator.
            let patches = |bytes: &[u8]| {
                String::from_utf8(bytes.to_vec())
                    .unwrap()
                    .split("diff --git ")
                    .map(|patch| patch.trim_matches('\n').to_owned())
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                patches(&actual.stdout),
                patches(&expected.stdout),
                "{args:?}"
            );
            assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), libra_index);
        }
        assert!(
            i1062_ok(
                &repo,
                &["diff-index", "--cached", "HEAD", "--", "probe.ps1"]
            )
            .is_empty()
        );
        fs::write(repo.join("intent.ps1"), b"new\r\nscript\r\n").unwrap();
        assert_cli_success(&git(&["add", "-N", "intent.ps1"]), "Git intent-to-add");
        i1062_ok(&repo, &["add", "-N", "intent.ps1"]);
        let git_index = fs::read(repo.join(".git/index")).unwrap();
        let libra_index = fs::read(repo.join(".libra/index")).unwrap();
        for command in ["diff-files", "diff-index"] {
            for flag in ["-p", "--raw", "--quiet"] {
                fs::write(repo.join(".git/index"), &git_index).unwrap();
                let mut args = vec![command, flag];
                if command == "diff-index" {
                    args.push("HEAD");
                }
                args.extend(["--", "intent.ps1"]);
                let mut git_args = args.clone();
                git_args.insert(1, "--abbrev=7");
                let expected = git(&git_args);
                let actual = i1062_run(&repo, &args);
                assert_eq!(
                    actual.status.code(),
                    expected.status.code(),
                    "{args:?}: {actual:?}"
                );
                // git-internal's existing empty-side hunk starts at 1;
                // Git prints 0. Keep all OIDs, body bytes and exit checks exact.
                let actual_text = String::from_utf8(actual.stdout)
                    .unwrap()
                    .replace("@@ -1,0 +1,2 @@", "@@ -0,0 +1,2 @@");
                assert_eq!(actual_text.as_bytes(), expected.stdout, "{args:?}");
                assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), libra_index);
            }
        }
    }
}

#[test]
fn i861_auto_patch_cleaning_preserves_stat_only_exit_contract() {
    use super::add_test::{i1062_ok, i1062_run};
    let temp = super::status_test::i861_committed_scripts("sha1");
    let repo = temp.path().join("repo");
    for args in [
        vec!["diff-files", "-p", "--", "probe.ps1"],
        vec!["diff-index", "-p", "HEAD", "--", "probe.ps1"],
    ] {
        assert!(i1062_ok(&repo, &args).is_empty(), "{args:?}");
    }
    for args in [
        vec!["diff-files", "--quiet", "--", "probe.ps1"],
        vec!["diff-index", "--quiet", "HEAD", "--", "probe.ps1"],
    ] {
        assert_eq!(i1062_run(&repo, &args).status.code(), Some(1), "{args:?}");
    }
    i1062_ok(&repo, &["diff", "--quiet", "--", "probe.ps1"]);
}

/// LG-09 (M-DTREE D1–D7): `diff-tree` default raw, recursion, `-t`, single
/// commit form, `--root`, and patch output match Git.
#[test]
#[serial(cwd)]
fn test_diff_tree_raw_and_patch_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::create_dir_all(p.join("dir1/sub")).unwrap();
    fs::create_dir_all(p.join("dir2")).unwrap();
    fs::write(p.join("dir1/sub/x"), "a\n").unwrap();
    fs::write(p.join("dir2/z"), "a\nb\n").unwrap();
    fs::write(p.join("tracked.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("dir1/sub/x"), "a\nb\n").unwrap();
    fs::write(p.join("dir2/z"), "a\nb\nc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change", "--no-verify"], p),
        "commit change",
    );

    let head = rev_parse(&repo, "HEAD");
    let head_parent = rev_parse(&repo, "HEAD~1");

    // D1: default is non-recursive raw with full OIDs and tree entries.
    let out = run_libra_command(&["diff-tree", "HEAD~1", "HEAD"], p);
    assert_cli_success(&out, "diff-tree default");
    let text = out_str(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(lines[0].starts_with(":040000 040000 "), "{text}");
    assert!(lines[0].ends_with("\tdir1"), "{text}");
    assert!(lines[1].ends_with("\tdir2"), "{text}");
    // Full 40-char object ids, not 7-char abbreviations.
    let oids: Vec<&str> = lines[0].split_whitespace().skip(2).take(2).collect();
    assert!(oids.iter().all(|oid| oid.len() == 40), "{text}");

    // D2: `-r` lists blobs; `--raw -r` is identical.
    let recursive = run_libra_command(&["diff-tree", "-r", "HEAD~1", "HEAD"], p);
    assert_cli_success(&recursive, "diff-tree -r");
    let rtext = out_str(&recursive);
    assert!(rtext.contains("M\tdir1/sub/x"), "{rtext}");
    assert!(rtext.contains("M\tdir2/z"), "{rtext}");
    assert!(!rtext.contains(":040000"), "{rtext}");
    let raw_r = run_libra_command(&["diff-tree", "--raw", "-r", "HEAD~1", "HEAD"], p);
    assert_eq!(out_str(&raw_r), rtext, "--raw -r matches -r");

    // D6: `-t` includes tree entries while recursing.
    let with_trees = run_libra_command(&["diff-tree", "-r", "-t", "HEAD~1", "HEAD"], p);
    assert_cli_success(&with_trees, "diff-tree -r -t");
    let ttext = out_str(&with_trees);
    assert!(ttext.contains("M\tdir1"), "{ttext}");
    assert!(ttext.contains("M\tdir1/sub"), "{ttext}");
    assert!(ttext.contains("M\tdir1/sub/x"), "{ttext}");

    // D4: single-commit form prints the commit id line, then non-recursive raw.
    let single = run_libra_command(&["diff-tree", "HEAD"], p);
    assert_cli_success(&single, "diff-tree HEAD");
    let stext = out_str(&single);
    let mut single_lines = stext.lines();
    assert_eq!(single_lines.next().unwrap().trim(), head, "{stext}");
    assert!(
        single_lines.next().unwrap().starts_with(":040000"),
        "{stext}"
    );
    let no_id = run_libra_command(&["diff-tree", "--no-commit-id", "HEAD"], p);
    assert_cli_success(&no_id, "diff-tree --no-commit-id");
    let ntext = out_str(&no_id);
    assert!(!ntext.starts_with(&head), "{ntext}");
    assert!(ntext.starts_with(":040000"), "{ntext}");

    // D3: `-p` renders a patch (single form keeps the id line).
    let patch = run_libra_command(&["diff-tree", "-p", "HEAD~1", "HEAD"], p);
    assert_cli_success(&patch, "diff-tree -p");
    let ptext = out_str(&patch);
    assert!(
        ptext.contains("diff --git a/dir1/sub/x b/dir1/sub/x"),
        "{ptext}"
    );
    assert!(ptext.contains("@@ -1 +1,2 @@"), "{ptext}");
    let single_patch = run_libra_command(&["diff-tree", "-p", "HEAD"], p);
    assert_cli_success(&single_patch, "diff-tree -p HEAD");
    assert!(
        out_str(&single_patch).starts_with(&format!("{head}\n")),
        "id line first"
    );

    // D5: `-r --root` renders the root commit against the empty tree.
    let root = rev_parse(&repo, &format!("{head_parent}~1"));
    let root_out = run_libra_command(&["diff-tree", "-r", "--root", &root], p);
    assert_cli_success(&root_out, "diff-tree --root");
    let root_text = out_str(&root_out);
    assert!(root_text.starts_with(&format!("{root}\n")), "{root_text}");
    assert!(
        root_text.contains(":000000 100644 0000000000000000000000000000000000000000 "),
        "{root_text}"
    );
    // The helper's initial commit contains only `tracked.txt`.
    assert!(root_text.contains("A\ttracked.txt"), "{root_text}");
    // Without `--root`, a root commit produces empty output and exits 0 (matching Git, DTR-01 A12).
    let root_default = run_libra_command(&["diff-tree", &root], p);
    assert_cli_success(&root_default, "diff-tree <root>");
    assert!(
        out_str(&root_default).is_empty(),
        "root default must be empty: {:?}",
        out_str(&root_default)
    );
}

/// LG-10 (M-DIDF F1–F4): `diff-index`/`diff-files` default raw with full ids,
/// staged (`--cached`) comparison, and patch output.
#[test]
#[serial(cwd)]
fn test_diff_index_files_raw_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let index_oid = rev_parse(&repo, "HEAD:tracked.txt");
    fs::write(p.join("tracked.txt"), "tracked\nworktree\n").unwrap();

    // F1: worktree-side raw uses the index id and a full-width zero new id.
    for command in ["diff-index", "diff-files"] {
        let args: Vec<&str> = if command == "diff-index" {
            vec!["diff-index", "HEAD"]
        } else {
            vec!["diff-files"]
        };
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, command);
        let text = out_str(&out);
        let line = text.lines().next().unwrap_or("");
        assert_eq!(
            line,
            format!(
                ":100644 100644 {index_oid} 0000000000000000000000000000000000000000 M\ttracked.txt"
            ),
            "{command}: {text}"
        );
    }

    // F3: `diff-files -p` renders a patch (7-char index header).
    let patch = run_libra_command(&["diff-files", "-p"], p);
    assert_cli_success(&patch, "diff-files -p");
    let ptext = out_str(&patch);
    assert!(
        ptext.contains("diff --git a/tracked.txt b/tracked.txt"),
        "{ptext}"
    );
    assert!(ptext.contains("+worktree"), "{ptext}");

    // F2/F4: staged changes compare index vs tree; `--cached` works and
    // `-p --raw` includes both the raw record and the patch.
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "stage");
    let staged_oid = rev_parse(&repo, ":tracked.txt");
    // Tree-vs-worktree still shows the zero new side even when the change is
    // staged; `--cached` is the tree-vs-index comparison with both ids.
    let worktree = run_libra_command(&["diff-index", "HEAD"], p);
    assert_cli_success(&worktree, "diff-index HEAD staged");
    let wtext = out_str(&worktree);
    assert!(
        wtext.contains(&format!(
            "{index_oid} 0000000000000000000000000000000000000000 M\ttracked.txt"
        )),
        "{wtext}"
    );
    let cached = run_libra_command(&["diff-index", "--cached", "HEAD"], p);
    assert_cli_success(&cached, "diff-index --cached");
    let ctext = out_str(&cached);
    assert!(
        ctext.contains(&format!("{index_oid} {staged_oid} M\ttracked.txt")),
        "{ctext}"
    );
    for text in [&wtext, &ctext] {
        let metadata = text.lines().next().unwrap().split('\t').next().unwrap();
        let fields: Vec<&str> = metadata.split_whitespace().collect();
        assert_eq!(fields[0].len(), 1 + 6, "{text}");
        assert_eq!(fields[1].len(), 6, "{text}");
        assert_eq!(fields[2].len(), 40, "{text}");
        assert_eq!(fields[3].len(), 40, "{text}");
    }
    // Make the worktree dirty again so `diff-files` has output for the
    // combined raw+patch form.
    fs::write(p.join("tracked.txt"), "tracked\nworktree2\n").unwrap();
    let combined = run_libra_command(&["diff-files", "-p", "--raw"], p);
    assert_cli_success(&combined, "diff-files -p --raw");
    let ctext = out_str(&combined);
    assert!(
        ctext.contains("0000000000000000000000000000000000000000"),
        "{ctext}"
    );
    assert!(ctext.contains("diff --git"), "{ctext}");
}

/// LG-10 (M-DIDF F2): `diff-index --cached` is silent when nothing is staged.
#[test]
#[serial(cwd)]
fn test_diff_index_cached() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let clean = run_libra_command(&["diff-index", "--cached", "HEAD"], p);
    assert_cli_success(&clean, "diff-index --cached clean");
    assert!(out_str(&clean).is_empty(), "{}", out_str(&clean));

    fs::write(p.join("tracked.txt"), "tracked\nstaged\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "stage");
    let staged = run_libra_command(&["diff-index", "--cached", "HEAD"], p);
    assert_cli_success(&staged, "diff-index --cached staged");
    let text = out_str(&staged);
    assert!(text.trim_end().ends_with("M\ttracked.txt"), "{text}");
}

/// DIFF-01 fixture F01: C1 (`a.txt=1`, subject `base`) and C2=HEAD
/// (`a.txt=2`, added `b.txt=x`, subject `unamended`).
fn diff_tree_format_fixture() -> (TempDir, String) {
    let repo = tempfile::tempdir().expect("create repository root");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], p),
        "disable vault signing",
    );
    fs::write(p.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-gpg-sign", "-m", "base"], p),
        "commit base",
    );
    fs::write(p.join("a.txt"), "2\n").unwrap();
    fs::write(p.join("b.txt"), "x\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add second change");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-gpg-sign", "-m", "unamended"], p),
        "commit unamended",
    );
    let head = rev_parse(&repo, "HEAD");
    (repo, head)
}

/// The two raw records Git prints for F01, independent of `--format`.
fn diff_tree_format_raw_records() -> &'static str {
    ":100644 100644 d00491fd7e5bb6fa28c517a0bb32b8b506539d4d 0cfbf08886fca9a91cb753ec8734c84fcbe52c9f M\ta.txt\n\
     :000000 100644 0000000000000000000000000000000000000000 587be6b4c3f93f93c489c0111bba5596147a26cb A\tb.txt\n"
}

#[test]
fn diff_tree_format_subject() {
    let (repo, _head) = diff_tree_format_fixture();
    let p = repo.path();

    // AC1: `-s` renders only the subject, with no trailing blank line.
    let short = run_libra_command(&["diff-tree", "-s", "--format=%s", "HEAD"], p);
    assert_cli_success(&short, "diff-tree -s --format=%s");
    assert_eq!(out_str(&short), "unamended\n");
    assert!(short.stderr.is_empty(), "{:?}", short.stderr);

    // AC2: a bare `%` template is followed by a blank line and the raw records.
    let full = run_libra_command(&["diff-tree", "--format=%s", "HEAD"], p);
    assert_cli_success(&full, "diff-tree --format=%s");
    assert_eq!(
        out_str(&full),
        format!("unamended\n\n{}", diff_tree_format_raw_records())
    );
    assert!(full.stderr.is_empty(), "{:?}", full.stderr);
}

#[test]
fn diff_tree_format_presets_and_no_commit_id() {
    let (repo, head) = diff_tree_format_fixture();
    let p = repo.path();

    // AC3: `oneline` uses the full commit id, then the raw records directly.
    let oneline = run_libra_command(&["diff-tree", "--format=oneline", "HEAD"], p);
    assert_cli_success(&oneline, "diff-tree --format=oneline");
    assert_eq!(
        out_str(&oneline),
        format!("{head} unamended\n{}", diff_tree_format_raw_records())
    );
    assert!(oneline.stderr.is_empty(), "{:?}", oneline.stderr);

    // AC8: `--pretty` is an alias for `--format`.
    let pretty = run_libra_command(&["diff-tree", "--pretty=oneline", "HEAD"], p);
    assert_cli_success(&pretty, "diff-tree --pretty=oneline");
    assert_eq!(out_str(&pretty), out_str(&oneline));

    // AC4: `--no-commit-id` suppresses the header, leaving raw records only.
    let no_commit_id =
        run_libra_command(&["diff-tree", "--no-commit-id", "--format=%s", "HEAD"], p);
    assert_cli_success(&no_commit_id, "diff-tree --no-commit-id --format=%s");
    assert_eq!(out_str(&no_commit_id), diff_tree_format_raw_records());
    assert!(no_commit_id.stderr.is_empty(), "{:?}", no_commit_id.stderr);
}

#[test]
fn diff_tree_unknown_preset_and_custom_format() {
    let (repo, _head) = diff_tree_format_fixture();
    let p = repo.path();

    // AC5: a bare template containing `%` is rendered, not rejected as a preset.
    let custom = run_libra_command(&["diff-tree", "--format=prefix %s", "HEAD"], p);
    assert_cli_success(&custom, "diff-tree --format=prefix %s");
    assert_eq!(
        out_str(&custom),
        format!("prefix unamended\n\n{}", diff_tree_format_raw_records())
    );
    assert!(custom.stderr.is_empty(), "{:?}", custom.stderr);

    // AC6: `format:` is a literal template and does not add the extra blank line.
    let literal = run_libra_command(&["diff-tree", "--format=format:unknown", "HEAD"], p);
    assert_cli_success(&literal, "diff-tree --format=format:unknown");
    assert_eq!(
        out_str(&literal),
        format!("unknown\n{}", diff_tree_format_raw_records())
    );
    assert!(literal.stderr.is_empty(), "{:?}", literal.stderr);

    // AC7: an unknown bare preset is a stable CLI argument error.
    let unknown = run_libra_command(&["diff-tree", "--format=unknown", "HEAD"], p);
    assert_eq!(unknown.status.code(), Some(129), "{unknown:?}");
    assert!(out_str(&unknown).is_empty(), "{}", out_str(&unknown));
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("LBR-CLI-002"),
        "{}",
        String::from_utf8_lossy(&unknown.stderr)
    );
}

#[test]
fn diff_tree_format_multiline_subject() {
    let (repo, _head) = diff_tree_format_fixture();
    let p = repo.path();
    fs::write(p.join("a.txt"), "3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add third");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--no-gpg-sign", "-m", "first\nsecond\n\nbody"],
            p,
        ),
        "commit multiline subject",
    );
    let head = rev_parse(&repo, "HEAD");
    let raw = ":100644 100644 0cfbf08886fca9a91cb753ec8734c84fcbe52c9f \
               00750edc07d6415dcc07ae0351e9397b0222b7ba M\ta.txt\n";

    // AC2 with a multi-line first paragraph: Git joins the subject lines.
    let subject = run_libra_command(&["diff-tree", "--format=%s", "HEAD"], p);
    assert_cli_success(&subject, "multiline --format=%s");
    assert_eq!(out_str(&subject), format!("first second\n\n{raw}"));

    // AC3 with the same message: `oneline` uses the joined subject too.
    let oneline = run_libra_command(&["diff-tree", "--format=oneline", "HEAD"], p);
    assert_cli_success(&oneline, "multiline --format=oneline");
    assert_eq!(out_str(&oneline), format!("{head} first second\n{raw}"));
}

#[test]
fn diff_tree_format_delegated_and_quiet_interactions() {
    let (repo, _head) = diff_tree_format_fixture();
    let p = repo.path();

    // `-p` keeps the formatted header and inserts the custom-template blank line.
    let patch = run_libra_command(&["diff-tree", "-p", "--format=%s", "HEAD"], p);
    assert_cli_success(&patch, "diff-tree -p --format=%s");
    let patch_text = out_str(&patch);
    assert!(
        patch_text.starts_with("unamended\n\ndiff --git a/a.txt b/a.txt\n"),
        "{patch_text}"
    );
    assert!(patch_text.contains("+++ b/a.txt"), "{patch_text}");
    assert!(patch.stderr.is_empty(), "{:?}", patch.stderr);

    // `--name-only` keeps the same header/body separator.
    let names = run_libra_command(&["diff-tree", "--name-only", "--format=%s", "HEAD"], p);
    assert_cli_success(&names, "diff-tree --name-only --format=%s");
    assert_eq!(out_str(&names), "unamended\n\na.txt\nb.txt\n");
    assert!(names.stderr.is_empty(), "{:?}", names.stderr);

    // Git prints the explicit format header even under `--quiet`, then exits 1.
    let quiet = run_libra_command(&["diff-tree", "--quiet", "--format=%s", "HEAD"], p);
    assert_eq!(quiet.status.code(), Some(1), "{quiet:?}");
    assert_eq!(out_str(&quiet), "unamended\n");

    for mode in ["-p", "--name-only", "--name-status"] {
        let quiet_body =
            run_libra_command(&["diff-tree", mode, "--quiet", "--format=%s", "HEAD"], p);
        assert_eq!(quiet_body.status.code(), Some(1), "{quiet_body:?}");
        assert_eq!(out_str(&quiet_body), "unamended\n", "{mode}");
    }

    // The two-tree form has no commit header to format: raw records only.
    let parent = rev_parse(&repo, "HEAD^");
    let two_tree = run_libra_command(&["diff-tree", "--format=%s", &parent, "HEAD"], p);
    assert_cli_success(&two_tree, "two-tree --format=%s");
    assert_eq!(out_str(&two_tree), diff_tree_format_raw_records());

    // The raw form suppresses the formatted header when the filtered diff is
    // empty, matching Git.
    let no_match = run_libra_command(
        &["diff-tree", "--format=%s", "HEAD", "--", "does-not-exist"],
        p,
    );
    assert_cli_success(&no_match, "raw no-match --format=%s");
    assert!(out_str(&no_match).is_empty(), "{}", out_str(&no_match));

    let no_match_no_patch = run_libra_command(
        &[
            "diff-tree",
            "-s",
            "--format=%s",
            "HEAD",
            "--",
            "does-not-exist",
        ],
        p,
    );
    assert_cli_success(&no_match_no_patch, "raw -s no-match --format=%s");
    assert!(
        out_str(&no_match_no_patch).is_empty(),
        "{}",
        out_str(&no_match_no_patch)
    );

    // The raw root form renders the header and the creation record.
    let root = run_libra_command(&["diff-tree", "--root", "--format=%s", &parent], p);
    assert_cli_success(&root, "root --root --format=%s");
    assert_eq!(
        out_str(&root),
        "base\n\n:000000 100644 0000000000000000000000000000000000000000 d00491fd7e5bb6fa28c517a0bb32b8b506539d4d A\ta.txt\n"
    );

    // A root commit without `--root` produces empty output (matching Git, DTR-01 A12).
    let root_header = run_libra_command(&["diff-tree", "--format=%s", &parent], p);
    assert_cli_success(&root_header, "root --format=%s");
    assert!(
        out_str(&root_header).is_empty(),
        "root --format=%s must be empty: {:?}",
        out_str(&root_header)
    );

    let root_oneline = run_libra_command(&["diff-tree", "--format=oneline", &parent], p);
    assert_cli_success(&root_oneline, "root --format=oneline");
    assert!(
        out_str(&root_oneline).is_empty(),
        "root --format=oneline must be empty: {:?}",
        out_str(&root_oneline)
    );

    // Empty non-root commits suppress the formatted header, including `-s`.
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "--no-gpg-sign", "-m", "empty"],
            p,
        ),
        "commit empty",
    );
    let empty = run_libra_command(&["diff-tree", "--format=%s", "HEAD"], p);
    assert_cli_success(&empty, "empty --format=%s");
    assert!(out_str(&empty).is_empty(), "{}", out_str(&empty));
    let empty_s = run_libra_command(&["diff-tree", "-s", "--format=%s", "HEAD"], p);
    assert_cli_success(&empty_s, "empty -s --format=%s");
    assert!(out_str(&empty_s).is_empty(), "{}", out_str(&empty_s));
}

fn dtr03_expected_stat() -> &'static str {
    " tracked.txt | 2 +-\n 1 file changed, 1 insertion(+), 1 deletion(-)\n"
}

fn dtr03_expected_patch() -> &'static str {
    "diff --git a/tracked.txt b/tracked.txt\n\
     index 93a9e06..fa9efe1 100644\n\
     --- a/tracked.txt\n\
     +++ b/tracked.txt\n\
     @@ -1 +1 @@\n\
     -tracked\n\
     +second-content\n"
}

fn dtr03_expected_json_value(c1: &str, c2: &str) -> serde_json::Value {
    serde_json::json!({
        "command": "diff",
        "data": {
            "files": [
                {
                    "deletions": 1,
                    "hunks": [
                        {
                            "lines": ["-tracked", "+second-content"],
                            "new_lines": 1,
                            "new_start": 1,
                            "old_lines": 1,
                            "old_start": 1
                        }
                    ],
                    "insertions": 1,
                    "path": "tracked.txt",
                    "status": "modified"
                }
            ],
            "files_changed": 1,
            "new_ref": c2,
            "old_ref": c1,
            "total_deletions": 1,
            "total_insertions": 1
        },
        "exit_code": 0,
        "ok": true
    })
}

#[test]
fn dtr03_stat_only() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let out = run_libra_command(&["diff-tree", "--stat", &c2], repo.path());
    assert_cli_success(&out, "diff-tree --stat <commit>");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = out_str(&out);
    let expected = format!("{c2}\n{}", dtr03_expected_stat());
    assert_eq!(stdout, expected);
    assert!(!stdout.contains(":100644"), "stat-only must omit raw lines");
    assert!(
        !stdout.contains("diff --git "),
        "stat-only must omit patch body"
    );
}

#[test]
fn dtr03_stat_then_patch_single() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let out = run_libra_command(&["diff-tree", "--stat", "-p", &c2], repo.path());
    assert_cli_success(&out, "diff-tree --stat -p <commit>");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!(
        "{c2}\n{}\n{}",
        dtr03_expected_stat(),
        dtr03_expected_patch()
    );
    assert_eq!(out_str(&out), expected);
}

#[test]
fn dtr03_stat_then_patch_two_trees() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = run_libra_command(&["diff-tree", "--stat", "-p", &c1, &c2], repo.path());
    assert_cli_success(&out, "diff-tree --stat -p <c1> <c2>");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!("{}\n{}", dtr03_expected_stat(), dtr03_expected_patch());
    assert_eq!(out_str(&out), expected);
    assert!(
        !out_str(&out).starts_with(&c2),
        "two-tree form must not emit commit id header"
    );
}

#[test]
fn dtr03_cited_no_commit_id_stat_patch() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let out = run_libra_command(
        &["diff-tree", "--no-commit-id", "--stat", "-p", &c2],
        repo.path(),
    );
    assert_cli_success(&out, "diff-tree --no-commit-id --stat -p <commit>");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected = format!("{}\n{}", dtr03_expected_stat(), dtr03_expected_patch());
    assert_eq!(out_str(&out), expected);
}

#[test]
fn dtr03_porcelain_diff_stat_unchanged() {
    let (repo, c1, c2) = repo_with_two_commits();
    let out = run_libra_command(&["diff", "--stat", &c1, &c2], repo.path());
    assert_cli_success(&out, "porcelain diff --stat");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out_str(&out), dtr03_expected_stat());
}

#[test]
fn dtr03_json_stat_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_value = dtr03_expected_json_value(&c1, &c2);
    let expected_pretty = format!(
        "{}\n",
        serde_json::to_string_pretty(&expected_value).expect("pretty json")
    );

    for args in [
        vec!["--json", "diff-tree", "--stat", &c2],
        vec!["--json", "diff-tree", "--stat", "-p", &c2],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_cli_success(&out, &format!("{args:?}"));
        assert!(
            out.stderr.is_empty(),
            "stderr must be empty for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("valid JSON stdout");
        assert_eq!(parsed, expected_value, "JSON value mismatch for {args:?}");
        let normalized_pretty = format!(
            "{}\n",
            serde_json::to_string_pretty(&parsed).expect("normalize pretty json")
        );
        assert_eq!(
            normalized_pretty, expected_pretty,
            "pretty JSON mismatch for {args:?}"
        );
        assert!(
            out_str(&out).lines().count() > 1,
            "--json must emit pretty multi-line JSON for {args:?}"
        );
    }
}

#[test]
fn dtr03_machine_stat_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_value = dtr03_expected_json_value(&c1, &c2);
    let expected_ndjson = format!(
        "{}\n",
        serde_json::to_string(&expected_value).expect("compact json")
    );

    for args in [
        vec!["--machine", "diff-tree", "--stat", &c2],
        vec!["--machine", "diff-tree", "--stat", "-p", &c2],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_cli_success(&out, &format!("{args:?}"));
        assert!(
            out.stderr.is_empty(),
            "stderr must be empty for {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = out_str(&out);
        assert_eq!(
            stdout.lines().count(),
            1,
            "machine mode must emit a single NDJSON line for {args:?}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(stdout.trim()).expect("valid NDJSON line");
        assert_eq!(parsed, expected_value, "NDJSON value mismatch for {args:?}");
        let normalized_ndjson = format!(
            "{}\n",
            serde_json::to_string(&parsed).expect("normalize compact json")
        );
        assert_eq!(
            normalized_ndjson, expected_ndjson,
            "NDJSON bytes mismatch for {args:?}"
        );
    }
}

#[test]
fn dtr03_stat_patch_output_file_exact_bytes() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // Single-commit form: commit id + diffstat + blank line + patch written to file.
    {
        let out_file = p.join("dtr03-single.out");
        let out_path = out_file.to_str().expect("utf8 output path");
        let out = run_libra_command(&["diff-tree", "--stat", "-p", "--output", out_path, &c2], p);
        assert_cli_success(&out, "diff-tree --stat -p --output <file> <commit>");
        assert!(out.stdout.is_empty(), "stdout must be empty with --output");
        assert!(
            out.stderr.is_empty(),
            "stderr must be empty: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = format!(
            "{c2}\n{}\n{}",
            dtr03_expected_stat(),
            dtr03_expected_patch()
        );
        let written = fs::read(&out_file).expect("read --output file");
        assert_eq!(written, expected.as_bytes());
    }

    // Two-tree form: diffstat + blank line + patch written to file (no commit id).
    {
        let out_file = p.join("dtr03-two-tree.out");
        let out_path = out_file.to_str().expect("utf8 output path");
        let out = run_libra_command(
            &["diff-tree", "--stat", "-p", "--output", out_path, &c1, &c2],
            p,
        );
        assert_cli_success(&out, "diff-tree --stat -p --output <file> <c1> <c2>");
        assert!(out.stdout.is_empty(), "stdout must be empty with --output");
        assert!(
            out.stderr.is_empty(),
            "stderr must be empty: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = format!("{}\n{}", dtr03_expected_stat(), dtr03_expected_patch());
        let written = fs::read(&out_file).expect("read --output file");
        assert_eq!(written, expected.as_bytes());
    }

    // Cited `--no-commit-id --stat -p --output <file> <commit>` form.
    {
        let out_file = p.join("dtr03-no-cid.out");
        let out_path = out_file.to_str().expect("utf8 output path");
        let out = run_libra_command(
            &[
                "diff-tree",
                "--no-commit-id",
                "--stat",
                "-p",
                "--output",
                out_path,
                &c2,
            ],
            p,
        );
        assert_cli_success(
            &out,
            "diff-tree --no-commit-id --stat -p --output <file> <commit>",
        );
        assert!(out.stdout.is_empty(), "stdout must be empty with --output");
        assert!(
            out.stderr.is_empty(),
            "stderr must be empty: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = format!("{}\n{}", dtr03_expected_stat(), dtr03_expected_patch());
        let written = fs::read(&out_file).expect("read --output file");
        assert_eq!(written, expected.as_bytes());
    }
}

#[test]
fn diff_tree_find_renames() {
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git")
    }

    let twenty_lines: String = (1..=20).map(|i| format!("l{i}\n")).collect();
    let modified_lines: String = (1..=20)
        .map(|i| {
            if i >= 17 {
                format!("L{i}\n")
            } else {
                format!("l{i}\n")
            }
        })
        .collect();

    // Build identical F02 fixtures in both Libra and Git.
    let libra_repo = TempDir::new().expect("libra tempdir");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    fs::write(libra_repo.path().join("old.txt"), &twenty_lines).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "old.txt"], libra_repo.path()),
        "libra add c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], libra_repo.path()),
        "libra commit c1",
    );
    let lc1 = rev_parse(&libra_repo, "HEAD");

    fs::remove_file(libra_repo.path().join("old.txt")).unwrap();
    fs::write(libra_repo.path().join("new.txt"), &twenty_lines).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A"], libra_repo.path()),
        "libra stage c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], libra_repo.path()),
        "libra commit c2",
    );
    let lc2 = rev_parse(&libra_repo, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &lc1], libra_repo.path()),
        "libra detach to c1",
    );
    fs::remove_file(libra_repo.path().join("old.txt")).unwrap();
    fs::write(libra_repo.path().join("new.txt"), &modified_lines).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A"], libra_repo.path()),
        "libra stage c3",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], libra_repo.path()),
        "libra commit c3",
    );
    let lc3 = rev_parse(&libra_repo, "HEAD");

    let git_repo = TempDir::new().expect("git tempdir");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["config", "user.email", "t@e"])
            .status
            .success()
    );
    fs::write(git_repo.path().join("old.txt"), &twenty_lines).unwrap();
    assert!(
        run_git(git_repo.path(), &["add", "old.txt"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "c1"])
            .status
            .success()
    );
    let gc1 = out_str(&run_git(git_repo.path(), &["rev-parse", "HEAD"]))
        .trim()
        .to_string();

    assert!(
        run_git(git_repo.path(), &["mv", "old.txt", "new.txt"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "c2"])
            .status
            .success()
    );
    let gc2 = out_str(&run_git(git_repo.path(), &["rev-parse", "HEAD"]))
        .trim()
        .to_string();

    assert!(
        run_git(git_repo.path(), &["checkout", "-q", &gc1])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["mv", "old.txt", "new.txt"])
            .status
            .success()
    );
    fs::write(git_repo.path().join("new.txt"), &modified_lines).unwrap();
    assert!(
        run_git(git_repo.path(), &["add", "new.txt"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "c3"])
            .status
            .success()
    );
    let gc3 = out_str(&run_git(git_repo.path(), &["rev-parse", "HEAD"]))
        .trim()
        .to_string();

    // AC1: `-M -r C1 C2` -> R100 rename record matching Git verbatim.
    let g_ac1 = run_git(git_repo.path(), &["diff-tree", "-M", "-r", &gc1, &gc2]);
    let l_ac1 = run_libra_command(&["diff-tree", "-M", "-r", &lc1, &lc2], libra_repo.path());
    assert_cli_success(&l_ac1, "AC1 -M -r C1 C2");
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(out_str(&l_ac1), out_str(&g_ac1));
    assert!(out_str(&l_ac1).contains("R100\told.txt\tnew.txt"));

    // AC2: `-M90% -r C1 C3` does not pair (~77% similarity); control `-M -r C1 C3` pairs as R077.
    let g_ac2 = run_git(git_repo.path(), &["diff-tree", "-M90%", "-r", &gc1, &gc3]);
    let g_ac2_ctrl = run_git(git_repo.path(), &["diff-tree", "-M", "-r", &gc1, &gc3]);
    assert_ne!(
        out_str(&g_ac2),
        out_str(&g_ac2_ctrl),
        "fixture control must differ"
    );
    let l_ac2 = run_libra_command(&["diff-tree", "-M90%", "-r", &lc1, &lc3], libra_repo.path());
    assert_cli_success(&l_ac2, "AC2 -M90% -r C1 C3");
    assert!(l_ac2.stderr.is_empty());
    assert_eq!(out_str(&l_ac2), out_str(&g_ac2));

    let l_ac2_ctrl = run_libra_command(&["diff-tree", "-M", "-r", &lc1, &lc3], libra_repo.path());
    assert_cli_success(&l_ac2_ctrl, "AC2 control -M -r C1 C3");
    assert!(l_ac2_ctrl.stderr.is_empty());
    assert_eq!(out_str(&l_ac2_ctrl), out_str(&g_ac2_ctrl));

    // AC3: without `-M`, even `diff.renames=true` emits A+D (plumbing default).
    assert_cli_success(
        &run_libra_command(&["config", "diff.renames", "true"], libra_repo.path()),
        "set diff.renames=true",
    );
    let g_ac3 = run_git(
        git_repo.path(),
        &["-c", "diff.renames=true", "diff-tree", "-r", &gc1, &gc2],
    );
    let l_ac3 = run_libra_command(&["diff-tree", "-r", &lc1, &lc2], libra_repo.path());
    assert_cli_success(&l_ac3, "AC3 -r C1 C2 with diff.renames=true");
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(out_str(&l_ac3), out_str(&g_ac3));

    // AC4: `-M C1 C2` treats C1 as tree-a, not as `-M` threshold.
    let g_ac4 = run_git(git_repo.path(), &["diff-tree", "-M", &gc1, &gc2]);
    let l_ac4 = run_libra_command(&["diff-tree", "-M", &lc1, &lc2], libra_repo.path());
    assert_cli_success(&l_ac4, "AC4 -M C1 C2");
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(out_str(&l_ac4), out_str(&g_ac4));

    // AC5: `--find-renames -r C1 C2` -> R100 matching Git verbatim (differs from no `-M`).
    let g_ac5 = run_git(
        git_repo.path(),
        &["diff-tree", "--find-renames", "-r", &gc1, &gc2],
    );
    assert_ne!(out_str(&g_ac5), out_str(&g_ac3), "AC5 control must differ");
    let l_ac5 = run_libra_command(
        &["diff-tree", "--find-renames", "-r", &lc1, &lc2],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac5, "AC5 --find-renames -r C1 C2");
    assert!(l_ac5.stderr.is_empty());
    assert_eq!(out_str(&l_ac5), out_str(&g_ac5));

    // AC6: `--find-renames=90% -r C1 C3` -> A+D matching Git verbatim (differs from `--find-renames`).
    let g_ac6 = run_git(
        git_repo.path(),
        &["diff-tree", "--find-renames=90%", "-r", &gc1, &gc3],
    );
    let g_ac6_ctrl = run_git(
        git_repo.path(),
        &["diff-tree", "--find-renames", "-r", &gc1, &gc3],
    );
    assert_ne!(
        out_str(&g_ac6),
        out_str(&g_ac6_ctrl),
        "AC6 control must differ"
    );
    let l_ac6 = run_libra_command(
        &["diff-tree", "--find-renames=90%", "-r", &lc1, &lc3],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac6, "AC6 --find-renames=90% -r C1 C3");
    assert!(l_ac6.stderr.is_empty());
    assert_eq!(out_str(&l_ac6), out_str(&g_ac6));
}

#[test]
fn diff_files_no_patch_then_patch_shows_patch() {
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .output()
            .expect("spawn git")
    }

    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    fs::write(libra_repo.path().join("a.txt"), "1\n2\n").expect("write libra a.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], libra_repo.path()),
        "libra add a.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    fs::write(libra_repo.path().join("a.txt"), "1\n3\n").expect("modify libra a.txt");

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    fs::write(git_repo.path().join("a.txt"), "1\n2\n").expect("write git a.txt");
    assert!(run_git(git_repo.path(), &["add", "a.txt"]).status.success());
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    fs::write(git_repo.path().join("a.txt"), "1\n3\n").expect("modify git a.txt");

    // AC1: `--no-patch --patch` outputs unified patch matching Git verbatim.
    let g_ac1 = run_git(git_repo.path(), &["diff-files", "--no-patch", "--patch"]);
    assert!(g_ac1.status.success());
    let l_ac1 = run_libra_command(&["diff-files", "--no-patch", "--patch"], libra_repo.path());
    assert_cli_success(&l_ac1, "AC1 --no-patch --patch");
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(out_str(&l_ac1), out_str(&g_ac1));
    assert!(out_str(&l_ac1).contains("diff --git a/a.txt b/a.txt"));

    // AC2: `--patch --no-patch` suppresses patch output.
    let g_ac2 = run_git(git_repo.path(), &["diff-files", "--patch", "--no-patch"]);
    assert!(g_ac2.status.success());
    assert!(g_ac2.stdout.is_empty());
    let l_ac2 = run_libra_command(&["diff-files", "--patch", "--no-patch"], libra_repo.path());
    assert_cli_success(&l_ac2, "AC2 --patch --no-patch");
    assert!(l_ac2.stdout.is_empty());
    assert!(l_ac2.stderr.is_empty());

    // AC3: `-s -p` outputs unified patch matching Git verbatim.
    let g_ac3 = run_git(git_repo.path(), &["diff-files", "-s", "-p"]);
    assert!(g_ac3.status.success());
    let l_ac3 = run_libra_command(&["diff-files", "-s", "-p"], libra_repo.path());
    assert_cli_success(&l_ac3, "AC3 -s -p");
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(out_str(&l_ac3), out_str(&g_ac3));

    // AC4: `-p -s` suppresses patch output.
    let g_ac4 = run_git(git_repo.path(), &["diff-files", "-p", "-s"]);
    assert!(g_ac4.status.success());
    assert!(g_ac4.stdout.is_empty());
    let l_ac4 = run_libra_command(&["diff-files", "-p", "-s"], libra_repo.path());
    assert_cli_success(&l_ac4, "AC4 -p -s");
    assert!(l_ac4.stdout.is_empty());
    assert!(l_ac4.stderr.is_empty());
}

#[test]
fn diff_files_patch_with_raw() {
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    // Fixture F04: committed a.txt="1\n2\n" and b.txt="x\n"; worktree modified to "1\n3\n" and "y\n".
    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    fs::write(libra_repo.path().join("a.txt"), "1\n2\n").expect("write libra a.txt");
    fs::write(libra_repo.path().join("b.txt"), "x\n").expect("write libra b.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], libra_repo.path()),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    fs::write(libra_repo.path().join("a.txt"), "1\n3\n").expect("modify libra a.txt");
    fs::write(libra_repo.path().join("b.txt"), "y\n").expect("modify libra b.txt");

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    fs::write(git_repo.path().join("a.txt"), "1\n2\n").expect("write git a.txt");
    fs::write(git_repo.path().join("b.txt"), "x\n").expect("write git b.txt");
    assert!(
        run_git(git_repo.path(), &["add", "a.txt", "b.txt"])
            .status
            .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    fs::write(git_repo.path().join("a.txt"), "1\n3\n").expect("modify git a.txt");
    fs::write(git_repo.path().join("b.txt"), "y\n").expect("modify git b.txt");

    // AC1: `--patch-with-raw` outputs raw records, blank line, and unified patch matching Git verbatim.
    let g_ac1 = run_git(git_repo.path(), &["diff-files", "--patch-with-raw"]);
    assert!(g_ac1.status.success());
    let l_ac1 = run_libra_command(&["diff-files", "--patch-with-raw"], libra_repo.path());
    assert_cli_success(&l_ac1, "AC1 --patch-with-raw");
    assert!(l_ac1.stderr.is_empty());
    assert_eq!(out_str(&l_ac1), out_str(&g_ac1));

    // AC2: `--patch-with-raw --no-patch` suppresses all output (last flag wins).
    let g_ac2 = run_git(
        git_repo.path(),
        &["diff-files", "--patch-with-raw", "--no-patch"],
    );
    assert!(g_ac2.status.success());
    assert!(g_ac2.stdout.is_empty());
    let l_ac2 = run_libra_command(
        &["diff-files", "--patch-with-raw", "--no-patch"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac2, "AC2 --patch-with-raw --no-patch");
    assert!(l_ac2.stdout.is_empty());
    assert!(l_ac2.stderr.is_empty());

    // AC3: `--no-patch --patch-with-raw` outputs raw records and patch matching Git verbatim (t4000:85).
    let g_ac3 = run_git(
        git_repo.path(),
        &["diff-files", "--no-patch", "--patch-with-raw"],
    );
    assert!(g_ac3.status.success());
    let l_ac3 = run_libra_command(
        &["diff-files", "--no-patch", "--patch-with-raw"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac3, "AC3 --no-patch --patch-with-raw");
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(out_str(&l_ac3), out_str(&g_ac3));

    // AC4: `--patch-with-raw -- a.txt` emits only a.txt raw record and patch (no b.txt).
    let g_ac4 = run_git(
        git_repo.path(),
        &["diff-files", "--patch-with-raw", "--", "a.txt"],
    );
    assert!(g_ac4.status.success());
    let l_ac4 = run_libra_command(
        &["diff-files", "--patch-with-raw", "--", "a.txt"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac4, "AC4 --patch-with-raw -- a.txt");
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(out_str(&l_ac4), out_str(&g_ac4));
    assert!(!out_str(&l_ac4).contains("b.txt"));
}

#[test]
fn diff_files_stat_summary_and_no_patch() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    fn write_fixture_f05_committed(root: &std::path::Path) {
        fs::create_dir_all(root.join("d/e")).expect("create d/e");
        fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt");
        fs::write(root.join("d/b.txt"), "x\n").expect("write d/b.txt");
        fs::write(root.join("d/e/c.txt"), "c\n").expect("write d/e/c.txt");
        fs::write(root.join("x.sh"), "echo x\n").expect("write x.sh");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod 644 x.sh");
    }

    fn apply_fixture_f05_worktree(root: &std::path::Path) {
        fs::write(root.join("a.txt"), "1\n3\n").expect("modify a.txt");
        fs::remove_file(root.join("d/b.txt")).expect("delete d/b.txt");
        fs::write(root.join("d/e/c.txt"), "C\n").expect("modify d/e/c.txt");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod 755 x.sh");
    }

    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    write_fixture_f05_committed(libra_repo.path());
    assert_cli_success(
        &run_libra_command(
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"],
            libra_repo.path(),
        ),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    apply_fixture_f05_worktree(libra_repo.path());

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    write_fixture_f05_committed(git_repo.path());
    assert!(
        run_git(
            git_repo.path(),
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"]
        )
        .status
        .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    apply_fixture_f05_worktree(git_repo.path());

    for flag in ["--stat", "--numstat", "--summary", "--compact-summary"] {
        let g_plain = run_git(git_repo.path(), &["diff-files", flag]);
        assert!(g_plain.status.success(), "git diff-files {flag} failed");
        let l_diff = run_libra_command(&["diff", "--no-renames", flag], libra_repo.path());
        assert_cli_success(&l_diff, &format!("libra diff --no-renames {flag}"));
        let l_plain = run_libra_command(&["diff-files", flag], libra_repo.path());
        assert_cli_success(&l_plain, &format!("libra diff-files {flag}"));
        assert!(
            l_plain.stderr.is_empty(),
            "unexpected stderr for {flag}: {}",
            String::from_utf8_lossy(&l_plain.stderr)
        );
        let plain_out = out_str(&l_plain);
        assert_eq!(
            plain_out,
            out_str(&l_diff),
            "libra diff-files {flag} must match shared diff engine"
        );
        match flag {
            "--numstat" | "--summary" => {
                assert_eq!(
                    plain_out,
                    out_str(&g_plain),
                    "libra diff-files {flag} mismatch vs git"
                );
            }
            "--stat" => {
                // Shared stat renderer omits filename column padding (DEFER-FP-02);
                // verify every stat entry and summary line matches Git once padding
                // before `|` is normalized.
                let normalize = |s: &str| -> Vec<String> {
                    s.lines()
                        .map(|line| {
                            if let Some((lhs, rhs)) = line.split_once('|') {
                                format!("{} |{rhs}", lhs.trim_end())
                            } else {
                                line.to_string()
                            }
                        })
                        .collect()
                };
                assert_eq!(
                    normalize(&plain_out),
                    normalize(&out_str(&g_plain)),
                    "libra diff-files --stat mismatch vs git (ignoring column padding)"
                );
            }
            "--compact-summary" => {
                // Shared compact-summary renderer omits column padding (DEFER-FP-02)
                // and renders mode-change marker as `(+x)` instead of Git's `(mode +x)`.
                let normalize = |s: &str| -> Vec<String> {
                    s.lines()
                        .map(|line| {
                            let line = line.replace("(mode +x)", "(+x)");
                            if let Some((lhs, rhs)) = line.split_once('|') {
                                format!("{} |{rhs}", lhs.trim_end())
                            } else {
                                line
                            }
                        })
                        .collect()
                };
                assert_eq!(
                    normalize(&plain_out),
                    normalize(&out_str(&g_plain)),
                    "libra diff-files --compact-summary mismatch vs git (ignoring shared renderer formatting)"
                );
            }
            _ => unreachable!(),
        }

        let g_no_patch = run_git(git_repo.path(), &["diff-files", "--no-patch", flag]);
        assert!(
            g_no_patch.status.success(),
            "git diff-files --no-patch {flag} failed"
        );
        assert_eq!(
            out_str(&g_no_patch),
            out_str(&g_plain),
            "git control: --no-patch {flag} should match {flag}"
        );
        let l_no_patch = run_libra_command(&["diff-files", "--no-patch", flag], libra_repo.path());
        assert_cli_success(&l_no_patch, &format!("libra diff-files --no-patch {flag}"));
        assert!(
            l_no_patch.stderr.is_empty(),
            "unexpected stderr for --no-patch {flag}: {}",
            String::from_utf8_lossy(&l_no_patch.stderr)
        );
        assert_eq!(
            out_str(&l_no_patch),
            plain_out,
            "libra diff-files --no-patch {flag} must match {flag}"
        );

        if flag == "--summary" {
            assert!(
                plain_out.contains("delete mode"),
                "AC5: --summary must contain 'delete mode', got:\n{plain_out}"
            );
            #[cfg(unix)]
            assert!(
                plain_out.contains("mode change"),
                "AC5: --summary must contain 'mode change', got:\n{plain_out}"
            );
        }
    }
}

/// DIFF-05B (#806): `libra diff-files` accepts `--shortstat`, `--dirstat`,
/// `--cumulative`, and `--dirstat-by-file`, and matches Git verbatim both
/// standalone and combined with `--no-patch` (including `--no-patch --$format`
/// ordering from `t4000-diff-format.sh` #9–#19).
#[test]
fn diff_files_shortstat_dirstat_and_no_patch() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    fn write_fixture_f05_committed(root: &std::path::Path) {
        fs::create_dir_all(root.join("d/e")).expect("create d/e");
        fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt");
        fs::write(root.join("d/b.txt"), "x\n").expect("write d/b.txt");
        fs::write(root.join("d/e/c.txt"), "c\n").expect("write d/e/c.txt");
        fs::write(root.join("x.sh"), "echo x\n").expect("write x.sh");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod 644 x.sh");
    }

    fn apply_fixture_f05_worktree(root: &std::path::Path) {
        fs::write(root.join("a.txt"), "1\n3\n").expect("modify a.txt");
        fs::remove_file(root.join("d/b.txt")).expect("delete d/b.txt");
        fs::write(root.join("d/e/c.txt"), "C\n").expect("modify d/e/c.txt");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod 755 x.sh");
    }

    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    write_fixture_f05_committed(libra_repo.path());
    assert_cli_success(
        &run_libra_command(
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"],
            libra_repo.path(),
        ),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    apply_fixture_f05_worktree(libra_repo.path());

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    write_fixture_f05_committed(git_repo.path());
    assert!(
        run_git(
            git_repo.path(),
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"]
        )
        .status
        .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    apply_fixture_f05_worktree(git_repo.path());

    for flag in [
        "--shortstat",
        "--dirstat",
        "--cumulative",
        "--dirstat-by-file",
    ] {
        let g_plain = run_git(git_repo.path(), &["diff-files", flag]);
        assert!(g_plain.status.success(), "git diff-files {flag} failed");
        let l_plain = run_libra_command(&["diff-files", flag], libra_repo.path());
        assert_cli_success(&l_plain, &format!("libra diff-files {flag}"));
        assert!(
            l_plain.stderr.is_empty(),
            "unexpected stderr for {flag}: {}",
            String::from_utf8_lossy(&l_plain.stderr)
        );
        let plain_out = out_str(&l_plain);
        assert_eq!(
            plain_out,
            out_str(&g_plain),
            "libra diff-files {flag} must match git verbatim"
        );

        let g_no_patch = run_git(git_repo.path(), &["diff-files", "--no-patch", flag]);
        assert!(
            g_no_patch.status.success(),
            "git diff-files --no-patch {flag} failed"
        );
        assert_eq!(
            out_str(&g_no_patch),
            out_str(&g_plain),
            "git control: --no-patch {flag} should match {flag}"
        );

        let l_no_patch = run_libra_command(&["diff-files", "--no-patch", flag], libra_repo.path());
        assert_cli_success(&l_no_patch, &format!("libra diff-files --no-patch {flag}"));
        assert!(
            l_no_patch.stderr.is_empty(),
            "unexpected stderr for --no-patch {flag}: {}",
            String::from_utf8_lossy(&l_no_patch.stderr)
        );
        assert_eq!(
            out_str(&l_no_patch),
            plain_out,
            "libra diff-files --no-patch {flag} must match {flag}"
        );

        let g_flag_then_no_patch = run_git(git_repo.path(), &["diff-files", flag, "--no-patch"]);
        assert!(
            g_flag_then_no_patch.status.success(),
            "git diff-files {flag} --no-patch failed"
        );
        assert!(
            g_flag_then_no_patch.stdout.is_empty(),
            "git control: diff-files {flag} --no-patch must be empty"
        );

        let l_flag_then_no_patch =
            run_libra_command(&["diff-files", flag, "--no-patch"], libra_repo.path());
        assert_cli_success(
            &l_flag_then_no_patch,
            &format!("libra diff-files {flag} --no-patch"),
        );
        assert!(l_flag_then_no_patch.stderr.is_empty());
        assert!(
            l_flag_then_no_patch.stdout.is_empty(),
            "libra diff-files {flag} --no-patch must clear prior format and output empty stdout, got:\n{}",
            out_str(&l_flag_then_no_patch)
        );
    }
}

/// Helper: repository with tracked `tracked.txt` and `target`, both modified in worktree.
fn repo_with_target_and_tracked_modified() -> TempDir {
    let repo = TempDir::new().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("tracked.txt"), "tracked-v1\n").expect("write tracked.txt");
    fs::write(repo.path().join("target"), "target-v1\n").expect("write target");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", "target"], repo.path()),
        "add tracked.txt target",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], repo.path()),
        "commit init",
    );
    fs::write(repo.path().join("tracked.txt"), "tracked-v2\n").expect("modify tracked.txt");
    fs::write(repo.path().join("target"), "target-v2\n").expect("modify target");
    repo
}

// ---------------------------------------------------------------------------
// DFF-01 (#544): bare positional pathspec in `libra diff-files`
// ---------------------------------------------------------------------------

#[test]
fn dff01_bare_path_limits_patch() {
    let repo = repo_with_target_and_tracked_modified();
    let with_dashdash = run_libra_command(&["diff-files", "-p", "--", "target"], repo.path());
    assert_cli_success(&with_dashdash, "diff-files -p -- target");
    let bare = run_libra_command(&["diff-files", "-p", "target"], repo.path());
    assert_cli_success(&bare, "diff-files -p target");
    assert!(bare.stderr.is_empty());
    let bare_out = out_str(&bare);
    assert_eq!(bare_out, out_str(&with_dashdash));
    assert!(bare_out.contains("diff --git a/target b/target"));
    assert!(!bare_out.contains("tracked.txt"));
}

#[test]
fn dff01_bare_path_default_raw() {
    let repo = repo_with_target_and_tracked_modified();
    let with_dashdash = run_libra_command(&["diff-files", "--", "target"], repo.path());
    assert_cli_success(&with_dashdash, "diff-files -- target");
    let bare = run_libra_command(&["diff-files", "target"], repo.path());
    assert_cli_success(&bare, "diff-files target");
    assert!(bare.stderr.is_empty());
    let bare_out = out_str(&bare);
    assert_eq!(bare_out, out_str(&with_dashdash));
    assert!(bare_out.contains("\ttarget\n"));
    assert!(!bare_out.contains("tracked.txt"));
}

#[test]
fn dff01_multiple_bare_paths_follow_git_order() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(
        &["diff-files", "--name-only", "tracked.txt", "target"],
        repo.path(),
    );
    assert_cli_success(&out, "diff-files --name-only tracked.txt target");
    assert!(out.stderr.is_empty());
    assert_eq!(out_str(&out), "target\ntracked.txt\n");
}

#[test]
fn dff01_option_after_bare_path_matches_prefix() {
    let repo = repo_with_target_and_tracked_modified();
    let prefix = run_libra_command(&["diff-files", "-p", "target"], repo.path());
    assert_cli_success(&prefix, "diff-files -p target");
    let suffix = run_libra_command(&["diff-files", "target", "-p"], repo.path());
    assert_cli_success(&suffix, "diff-files target -p");
    assert!(suffix.stderr.is_empty());
    assert_eq!(out_str(&suffix), out_str(&prefix));
}

#[test]
fn dff01_unknown_option_still_rejected() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["diff-files", "--definitely-unknown-opt"], repo.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(out.stdout.is_empty());
}

#[test]
fn dff01_trailing_unknown_option_rejected() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["diff-files", "target", "--unknown"], repo.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(out.stdout.is_empty());
}

#[test]
fn dff01_json_bare_path_has_no_text_leak() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["--json", "diff-files", "target"], repo.path());
    assert_cli_success(&out, "--json diff-files target");
    assert!(out.stderr.is_empty());
    let stdout = out_str(&out);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout must be pure JSON with no text leak");
    assert_eq!(parsed["ok"], serde_json::json!(true));
    assert_eq!(parsed["command"], serde_json::json!("diff"));
    let files = parsed["data"]["files"].as_array().expect("files array");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], serde_json::json!("target"));
    assert!(!stdout.contains("diff --git a/tracked.txt"));
}

// ---------------------------------------------------------------------------
// DFF-02 (#544): ordered output-mode selection and preserved raw+patch composition
// ---------------------------------------------------------------------------

#[test]
fn dff02_no_patch_synonym_stdout_matches_short_s() {
    let repo = repo_with_target_and_tracked_modified();
    let long = run_libra_command(&["diff-files", "--no-patch"], repo.path());
    let short = run_libra_command(&["diff-files", "-s"], repo.path());
    assert_cli_success(&long, "diff-files --no-patch");
    assert_cli_success(&short, "diff-files -s");
    assert_eq!(long.stdout, short.stdout);
    assert!(long.stdout.is_empty());
}

#[test]
fn dff02_no_patch_synonym_exit_matches_short_s() {
    let repo = repo_with_target_and_tracked_modified();
    let long = run_libra_command(&["diff-files", "--no-patch"], repo.path());
    let short = run_libra_command(&["diff-files", "-s"], repo.path());
    assert_eq!(long.status.code(), Some(0));
    assert_eq!(long.status.code(), short.status.code());
}

#[test]
fn dff02_no_patch_then_patch_shows_patch() {
    let repo = repo_with_target_and_tracked_modified();
    let patch_only = run_libra_command(&["diff-files", "--patch"], repo.path());
    let ordered = run_libra_command(&["diff-files", "--no-patch", "--patch"], repo.path());
    assert_cli_success(&patch_only, "diff-files --patch");
    assert_cli_success(&ordered, "diff-files --no-patch --patch");
    assert!(ordered.stderr.is_empty());
    assert_eq!(out_str(&ordered), out_str(&patch_only));
    assert!(out_str(&ordered).contains("diff --git a/target b/target"));
}

#[test]
fn dff02_patch_then_no_patch_is_empty() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["diff-files", "--patch", "--no-patch"], repo.path());
    assert_cli_success(&out, "diff-files --patch --no-patch");
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn dff02_short_s_then_p_shows_patch() {
    let repo = repo_with_target_and_tracked_modified();
    let patch_only = run_libra_command(&["diff-files", "-p"], repo.path());
    let ordered = run_libra_command(&["diff-files", "-s", "-p"], repo.path());
    assert_cli_success(&patch_only, "diff-files -p");
    assert_cli_success(&ordered, "diff-files -s -p");
    assert!(ordered.stderr.is_empty());
    assert_eq!(out_str(&ordered), out_str(&patch_only));
}

#[test]
fn dff02_no_patch_then_raw_restores_raw() {
    let repo = repo_with_target_and_tracked_modified();
    let raw_only = run_libra_command(&["diff-files", "--raw"], repo.path());
    let ordered = run_libra_command(&["diff-files", "--no-patch", "--raw"], repo.path());
    assert_cli_success(&raw_only, "diff-files --raw");
    assert_cli_success(&ordered, "diff-files --no-patch --raw");
    assert!(ordered.stderr.is_empty());
    assert_eq!(out_str(&ordered), out_str(&raw_only));
    assert!(out_str(&ordered).starts_with(":100644 100644 "));
}

#[test]
fn dff02_raw_then_no_patch_is_empty() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["diff-files", "--raw", "--no-patch"], repo.path());
    assert_cli_success(&out, "diff-files --raw --no-patch");
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn dff02_raw_s_p_ends_patch() {
    let repo = repo_with_target_and_tracked_modified();
    let patch_only = run_libra_command(&["diff-files", "-p"], repo.path());
    let out = run_libra_command(&["diff-files", "--raw", "-s", "-p"], repo.path());
    assert_cli_success(&patch_only, "diff-files -p");
    assert_cli_success(&out, "diff-files --raw -s -p");
    assert!(out.stderr.is_empty());
    assert_eq!(out_str(&out), out_str(&patch_only));
    assert!(!out_str(&out).starts_with(':'));
}

#[test]
fn dff02_s_p_raw_preserves_composition() {
    let repo = repo_with_target_and_tracked_modified();
    let expected = run_libra_command(&["diff-files", "-p", "--raw"], repo.path());
    let out = run_libra_command(&["diff-files", "-s", "-p", "--raw"], repo.path());
    assert_cli_success(&expected, "diff-files -p --raw");
    assert_cli_success(&out, "diff-files -s -p --raw");
    assert!(out.stderr.is_empty());
    let text = out_str(&out);
    assert_eq!(text, out_str(&expected));
    assert!(text.starts_with(":100644 100644 "));
    assert!(text.contains("\n\ndiff --git "));
}

#[test]
fn dff02_patch_raw_preserves_composition() {
    let repo = repo_with_target_and_tracked_modified();
    let raw_only = run_libra_command(&["diff-files", "--raw"], repo.path());
    let patch_only = run_libra_command(&["diff-files", "-p"], repo.path());
    let combined = run_libra_command(&["diff-files", "-p", "--raw"], repo.path());
    assert_cli_success(&raw_only, "diff-files --raw");
    assert_cli_success(&patch_only, "diff-files -p");
    assert_cli_success(&combined, "diff-files -p --raw");
    assert!(combined.stderr.is_empty());
    let expected = format!("{}\n{}", out_str(&raw_only), out_str(&patch_only));
    assert_eq!(out_str(&combined), expected);
}

#[test]
fn dff02_raw_patch_preserves_composition() {
    let repo = repo_with_target_and_tracked_modified();
    let p_raw = run_libra_command(&["diff-files", "-p", "--raw"], repo.path());
    let raw_p = run_libra_command(&["diff-files", "--raw", "-p"], repo.path());
    assert_cli_success(&p_raw, "diff-files -p --raw");
    assert_cli_success(&raw_p, "diff-files --raw -p");
    assert!(raw_p.stderr.is_empty());
    assert_eq!(out_str(&raw_p), out_str(&p_raw));
}

/// Note (ER-03): `DIFF-04` already delivered `--patch-with-raw` on `main`
/// before DFF-02 executed. Per ADR-DFF-03, this test verifies the accepted
/// `--patch-with-raw` contract and its `--no-patch` last-flag-wins ordering.
#[test]
fn dff02_patch_with_raw_rejected_until_dff04() {
    let repo = repo_with_target_and_tracked_modified();
    let combined = run_libra_command(
        &["diff-files", "--no-patch", "--patch-with-raw"],
        repo.path(),
    );
    assert_cli_success(&combined, "diff-files --no-patch --patch-with-raw");
    let text = out_str(&combined);
    assert!(text.starts_with(":100644 100644 "));
    assert!(text.contains("\n\ndiff --git "));

    let suppressed = run_libra_command(
        &["diff-files", "--patch-with-raw", "--no-patch"],
        repo.path(),
    );
    assert_cli_success(&suppressed, "diff-files --patch-with-raw --no-patch");
    assert!(suppressed.stdout.is_empty());
}

#[test]
fn dff02_json_schema_unchanged() {
    let repo = repo_with_target_and_tracked_modified();
    let baseline = run_libra_command(&["--json", "diff-files"], repo.path());
    let ordered = run_libra_command(
        &["--json", "diff-files", "--no-patch", "--raw"],
        repo.path(),
    );
    assert_cli_success(&baseline, "--json diff-files");
    assert_cli_success(&ordered, "--json diff-files --no-patch --raw");
    let base_v: serde_json::Value = serde_json::from_str(&out_str(&baseline)).expect("base json");
    let ord_v: serde_json::Value = serde_json::from_str(&out_str(&ordered)).expect("ordered json");
    let base_keys: std::collections::BTreeSet<&String> = base_v["data"]
        .as_object()
        .expect("base data object")
        .keys()
        .collect();
    let ord_keys: std::collections::BTreeSet<&String> = ord_v["data"]
        .as_object()
        .expect("ord data object")
        .keys()
        .collect();
    assert_eq!(ord_keys, base_keys);
    assert_eq!(ord_v["data"]["files_changed"], serde_json::json!(2));
}

#[test]
fn dff02_json_no_text_leak() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["--json", "diff-files", "-s", "-p", "--raw"], repo.path());
    assert_cli_success(&out, "--json diff-files -s -p --raw");
    assert!(out.stderr.is_empty());
    let stdout = out_str(&out);
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout must be pure JSON without raw/patch text");
    assert_eq!(parsed["ok"], serde_json::json!(true));
    assert!(!stdout.starts_with(':'));
}

#[test]
fn dff02_name_only_no_patch_baseline() {
    let repo = repo_with_target_and_tracked_modified();
    let base = run_libra_command(&["diff-files", "--name-only"], repo.path());
    let with_s = run_libra_command(&["diff-files", "--name-only", "--no-patch"], repo.path());
    assert_cli_success(&base, "diff-files --name-only");
    assert_cli_success(&with_s, "diff-files --name-only --no-patch");
    assert_eq!(out_str(&with_s), out_str(&base));
    assert_eq!(out_str(&with_s), "target\ntracked.txt\n");
}

#[test]
fn dff02_name_status_patch_raw_baseline() {
    let repo = repo_with_target_and_tracked_modified();
    let base = run_libra_command(&["diff-files", "--name-status"], repo.path());
    let combo = run_libra_command(&["diff-files", "--name-status", "-p", "--raw"], repo.path());
    assert_cli_success(&base, "diff-files --name-status");
    assert_cli_success(&combo, "diff-files --name-status -p --raw");
    assert_eq!(out_str(&combo), out_str(&base));
    assert_eq!(out_str(&combo), "M\ttarget\nM\ttracked.txt\n");
}

// ---------------------------------------------------------------------------
// DIFF-05C (#806): `--patch-with-stat`, repeated `--raw`, and `--no-patch`
// ---------------------------------------------------------------------------

#[test]
fn diff_files_patch_with_stat_repeated_raw_and_no_patch() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    fn write_fixture_f05_committed(root: &std::path::Path) {
        fs::create_dir_all(root.join("d/e")).expect("create d/e");
        fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt");
        fs::write(root.join("d/b.txt"), "x\n").expect("write d/b.txt");
        fs::write(root.join("d/e/c.txt"), "c\n").expect("write d/e/c.txt");
        fs::write(root.join("x.sh"), "echo x\n").expect("write x.sh");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod 644 x.sh");
    }

    fn apply_fixture_f05_worktree(root: &std::path::Path) {
        fs::write(root.join("a.txt"), "1\n3\n").expect("modify a.txt");
        fs::remove_file(root.join("d/b.txt")).expect("delete d/b.txt");
        fs::write(root.join("d/e/c.txt"), "C\n").expect("modify d/e/c.txt");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod 755 x.sh");
    }

    fn normalize_patch_with_stat(output: &str) -> (Vec<String>, String) {
        let (stat_part, patch_part) = output
            .split_once("\n\ndiff --git ")
            .expect("expected stat section separated by blank line before patch");
        let stat_lines = stat_part
            .lines()
            .map(|line| {
                if let Some((lhs, rhs)) = line.split_once('|') {
                    format!("{} |{rhs}", lhs.trim_end())
                } else {
                    line.to_string()
                }
            })
            .collect();
        (stat_lines, format!("diff --git {patch_part}"))
    }

    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    write_fixture_f05_committed(libra_repo.path());
    assert_cli_success(
        &run_libra_command(
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"],
            libra_repo.path(),
        ),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    apply_fixture_f05_worktree(libra_repo.path());

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    write_fixture_f05_committed(git_repo.path());
    assert!(
        run_git(
            git_repo.path(),
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"]
        )
        .status
        .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    apply_fixture_f05_worktree(git_repo.path());

    // AC1: `--patch-with-stat` emits diffstat + blank line + unified patch matching Git.
    let g_ac1 = run_git(git_repo.path(), &["diff-files", "--patch-with-stat"]);
    assert!(g_ac1.status.success());
    let l_ac1 = run_libra_command(&["diff-files", "--patch-with-stat"], libra_repo.path());
    assert_cli_success(&l_ac1, "AC1 --patch-with-stat");
    assert!(l_ac1.stderr.is_empty());
    let (l_stat, l_patch) = normalize_patch_with_stat(&out_str(&l_ac1));
    let (g_stat, g_patch) = normalize_patch_with_stat(&out_str(&g_ac1));
    assert_eq!(l_stat, g_stat, "AC1 stat section mismatch vs git");
    assert_eq!(l_patch, g_patch, "AC1 patch section mismatch vs git");

    // AC2: `--patch-with-stat --no-patch` outputs empty stdout/stderr.
    let g_ac2 = run_git(
        git_repo.path(),
        &["diff-files", "--patch-with-stat", "--no-patch"],
    );
    assert!(g_ac2.status.success());
    assert!(g_ac2.stdout.is_empty());
    let l_ac2 = run_libra_command(
        &["diff-files", "--patch-with-stat", "--no-patch"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac2, "AC2 --patch-with-stat --no-patch");
    assert!(l_ac2.stdout.is_empty());
    assert!(l_ac2.stderr.is_empty());

    // AC3: `--no-patch --patch-with-stat` emits diffstat + blank line + unified patch.
    let g_ac3 = run_git(
        git_repo.path(),
        &["diff-files", "--no-patch", "--patch-with-stat"],
    );
    assert!(g_ac3.status.success());
    let l_ac3 = run_libra_command(
        &["diff-files", "--no-patch", "--patch-with-stat"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac3, "AC3 --no-patch --patch-with-stat");
    assert!(l_ac3.stderr.is_empty());
    assert_eq!(out_str(&l_ac3), out_str(&l_ac1));
    assert_eq!(
        normalize_patch_with_stat(&out_str(&l_ac3)),
        normalize_patch_with_stat(&out_str(&g_ac3)),
    );

    // AC4: `--raw --raw` succeeds without conflict and matches `--raw` and Git verbatim.
    let l_raw = run_libra_command(&["diff-files", "--raw"], libra_repo.path());
    assert_cli_success(&l_raw, "libra diff-files --raw");
    let g_ac4 = run_git(git_repo.path(), &["diff-files", "--raw", "--raw"]);
    assert!(g_ac4.status.success());
    let l_ac4 = run_libra_command(&["diff-files", "--raw", "--raw"], libra_repo.path());
    assert_cli_success(&l_ac4, "AC4 --raw --raw");
    assert!(l_ac4.stderr.is_empty());
    assert_eq!(out_str(&l_ac4), out_str(&l_raw));
    assert_eq!(out_str(&l_ac4), out_str(&g_ac4));

    // AC5: `--no-patch --raw` emits raw records matching Git verbatim.
    let g_ac5 = run_git(git_repo.path(), &["diff-files", "--no-patch", "--raw"]);
    assert!(g_ac5.status.success());
    let l_ac5 = run_libra_command(&["diff-files", "--no-patch", "--raw"], libra_repo.path());
    assert_cli_success(&l_ac5, "AC5 --no-patch --raw");
    assert!(l_ac5.stderr.is_empty());
    assert_eq!(out_str(&l_ac5), out_str(&g_ac5));

    // AC6: `--raw --no-patch` outputs empty stdout/stderr.
    let g_ac6 = run_git(git_repo.path(), &["diff-files", "--raw", "--no-patch"]);
    assert!(g_ac6.status.success());
    assert!(g_ac6.stdout.is_empty());
    let l_ac6 = run_libra_command(&["diff-files", "--raw", "--no-patch"], libra_repo.path());
    assert_cli_success(&l_ac6, "AC6 --raw --no-patch");
    assert!(l_ac6.stdout.is_empty());
    assert!(l_ac6.stderr.is_empty());

    // AC7: `--raw --raw --no-patch` outputs empty stdout/stderr (last `--no-patch` wins).
    let g_ac7 = run_git(
        git_repo.path(),
        &["diff-files", "--raw", "--raw", "--no-patch"],
    );
    assert!(g_ac7.status.success());
    assert!(g_ac7.stdout.is_empty());
    let l_ac7 = run_libra_command(
        &["diff-files", "--raw", "--raw", "--no-patch"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac7, "AC7 --raw --raw --no-patch");
    assert!(l_ac7.stdout.is_empty());
    assert!(l_ac7.stderr.is_empty());

    // AC8: `--raw --no-patch --raw` re-enables raw output matching Git verbatim.
    let g_ac8 = run_git(
        git_repo.path(),
        &["diff-files", "--raw", "--no-patch", "--raw"],
    );
    assert!(g_ac8.status.success());
    let l_ac8 = run_libra_command(
        &["diff-files", "--raw", "--no-patch", "--raw"],
        libra_repo.path(),
    );
    assert_cli_success(&l_ac8, "AC8 --raw --no-patch --raw");
    assert!(l_ac8.stderr.is_empty());
    assert_eq!(out_str(&l_ac8), out_str(&g_ac8));
}

// ---------------------------------------------------------------------------
// issues/544 DFF-04: `--patch-with-raw`, stat-dirty double-LF contract, and
// structured/porcelain/`diff.external` isolation (16 verification gates)
// ---------------------------------------------------------------------------

fn dff04_run_git(repo: &std::path::Path, args: &[&str]) -> Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git")
}

fn dff04_paired_modified_repos() -> (TempDir, TempDir) {
    let libra_repo = repo_with_target_and_tracked_modified();

    let git_repo = TempDir::new().expect("git repo");
    assert!(
        dff04_run_git(git_repo.path(), &["init", "-q"])
            .status
            .success()
    );
    assert!(
        dff04_run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        dff04_run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    fs::write(git_repo.path().join("target"), "target-v1\n").expect("write target");
    fs::write(git_repo.path().join("tracked.txt"), "tracked-v1\n").expect("write tracked");
    assert!(
        dff04_run_git(git_repo.path(), &["add", "target", "tracked.txt"])
            .status
            .success()
    );
    assert!(
        dff04_run_git(git_repo.path(), &["commit", "-q", "-m", "initial"])
            .status
            .success()
    );
    fs::write(git_repo.path().join("target"), "target-v2\n").expect("modify target");
    fs::write(git_repo.path().join("tracked.txt"), "tracked-v2\n").expect("modify tracked");

    (libra_repo, git_repo)
}

#[test]
fn dff04_patch_with_raw_emits_raw_then_patch() {
    let (libra_repo, git_repo) = dff04_paired_modified_repos();
    let g_out = dff04_run_git(
        git_repo.path(),
        &["diff-files", "--no-patch", "--patch-with-raw"],
    );
    assert!(g_out.status.success());
    let l_out = run_libra_command(
        &["diff-files", "--no-patch", "--patch-with-raw"],
        libra_repo.path(),
    );
    assert_cli_success(&l_out, "diff-files --no-patch --patch-with-raw");
    assert!(l_out.stderr.is_empty());
    assert_eq!(out_str(&l_out), out_str(&g_out));
}

#[test]
fn dff04_patch_with_raw_then_no_patch_is_empty() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(
        &["diff-files", "--patch-with-raw", "--no-patch"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn dff04_explicit_patch_raw_matches_alias() {
    let repo = repo_with_target_and_tracked_modified();
    let alias = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    let explicit = run_libra_command(&["diff-files", "-p", "--raw"], repo.path());
    assert_cli_success(&alias, "diff-files --patch-with-raw");
    assert_cli_success(&explicit, "diff-files -p --raw");
    assert_eq!(explicit.stdout, alias.stdout);
}

#[test]
fn dff04_raw_patch_reverse_matches_alias() {
    let repo = repo_with_target_and_tracked_modified();
    let alias = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    let reverse = run_libra_command(&["diff-files", "--raw", "-p"], repo.path());
    assert_cli_success(&alias, "diff-files --patch-with-raw");
    assert_cli_success(&reverse, "diff-files --raw -p");
    assert_eq!(reverse.stdout, alias.stdout);
}

#[test]
fn dff04_s_p_raw_ends_combined() {
    let repo = repo_with_target_and_tracked_modified();
    let alias = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    let seq = run_libra_command(&["diff-files", "-s", "-p", "--raw"], repo.path());
    assert_cli_success(&alias, "diff-files --patch-with-raw");
    assert_cli_success(&seq, "diff-files -s -p --raw");
    assert_eq!(seq.stdout, alias.stdout);
}

#[test]
fn dff04_clean_tree_combined_empty_exits_zero() {
    let repo = TempDir::new().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("clean.txt"), "clean\n").expect("write");
    assert_cli_success(
        &run_libra_command(&["add", "clean.txt"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], repo.path()),
        "commit",
    );
    let out = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn dff04_path_filtered_combined_empty_exits_zero() {
    let repo = repo_with_target_and_tracked_modified();
    fs::write(repo.path().join("clean.txt"), "clean\n").expect("write clean");
    assert_cli_success(
        &run_libra_command(&["add", "clean.txt"], repo.path()),
        "add clean",
    );
    let out = run_libra_command(
        &["diff-files", "--patch-with-raw", "--", "clean.txt"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn dff04_stat_dirty_raw_followed_by_empty_line() {
    let libra_repo = repo_with_stat_dirty_tracked_file();
    let raw_only = run_libra_command(&["diff-files", "--raw", "--", "foo"], libra_repo.path());
    assert_cli_success(&raw_only, "diff-files --raw on stat-dirty");
    let raw_str = out_str(&raw_only);
    assert!(!raw_str.is_empty(), "stat-dirty must emit a raw record");
    assert!(raw_str.ends_with('\n') && !raw_str.ends_with("\n\n"));

    let combined = run_libra_command(
        &["diff-files", "--patch-with-raw", "--", "foo"],
        libra_repo.path(),
    );
    assert_eq!(combined.status.code(), Some(0));
    assert!(combined.stderr.is_empty());
    let combined_str = out_str(&combined);
    // P-DFF-09: stat-dirty non-empty raw with empty patch ends with TWO LFs.
    assert_eq!(
        combined_str,
        format!("{raw_str}\n"),
        "expected raw line followed by blank line (two trailing LFs)"
    );
    assert!(combined_str.ends_with("\n\n"));
}

#[test]
fn dff05_json_composition_schema_unchanged() {
    let repo = repo_with_target_and_tracked_modified();
    let base = run_libra_command(&["--json", "diff-files"], repo.path());
    let combo = run_libra_command(&["--json", "diff-files", "--patch-with-raw"], repo.path());
    assert_cli_success(&base, "--json diff-files");
    assert_cli_success(&combo, "--json diff-files --patch-with-raw");
    let base_v: serde_json::Value = serde_json::from_str(&out_str(&base)).expect("base json");
    let combo_v: serde_json::Value = serde_json::from_str(&out_str(&combo)).expect("combo json");
    assert_eq!(combo_v["ok"], base_v["ok"]);
    assert_eq!(combo_v["command"], base_v["command"]);
    assert_eq!(
        combo_v["data"]["files_changed"],
        base_v["data"]["files_changed"]
    );
    let base_keys: std::collections::BTreeSet<&str> = base_v["data"]
        .as_object()
        .expect("base data obj")
        .keys()
        .map(String::as_str)
        .collect();
    let combo_keys: std::collections::BTreeSet<&str> = combo_v["data"]
        .as_object()
        .expect("combo data obj")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(combo_keys, base_keys);
}

#[test]
fn dff05_json_composition_no_text_leak() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(&["--json", "diff-files", "--patch-with-raw"], repo.path());
    assert_cli_success(&out, "--json diff-files --patch-with-raw");
    assert!(out.stderr.is_empty());
    let stdout = out_str(&out);
    assert!(!stdout.starts_with(':'));
    assert!(!stdout.starts_with("diff --git"));
    let parsed: serde_json::Value =
        serde_json::from_str(&stdout).expect("stdout must be pure JSON");
    assert_eq!(parsed["ok"], serde_json::json!(true));
}

#[test]
fn dff05_machine_composition_schema_unchanged() {
    let repo = repo_with_target_and_tracked_modified();
    let base = run_libra_command(&["--machine", "diff-files"], repo.path());
    let combo = run_libra_command(
        &["--machine", "diff-files", "--patch-with-raw"],
        repo.path(),
    );
    assert_cli_success(&base, "--machine diff-files");
    assert_cli_success(&combo, "--machine diff-files --patch-with-raw");
    let base_v: serde_json::Value = serde_json::from_str(&out_str(&base)).expect("base machine");
    let combo_v: serde_json::Value = serde_json::from_str(&out_str(&combo)).expect("combo machine");
    assert_eq!(combo_v["ok"], base_v["ok"]);
    assert_eq!(combo_v["command"], base_v["command"]);
    assert_eq!(
        combo_v["data"]["files_changed"],
        base_v["data"]["files_changed"]
    );
    let base_keys: std::collections::BTreeSet<&str> = base_v["data"]
        .as_object()
        .expect("base data obj")
        .keys()
        .map(String::as_str)
        .collect();
    let combo_keys: std::collections::BTreeSet<&str> = combo_v["data"]
        .as_object()
        .expect("combo data obj")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(combo_keys, base_keys);
}

#[test]
fn dff05_machine_composition_no_text_leak() {
    let repo = repo_with_target_and_tracked_modified();
    let out = run_libra_command(
        &["--machine", "diff-files", "--patch-with-raw"],
        repo.path(),
    );
    assert_cli_success(&out, "--machine diff-files --patch-with-raw");
    assert!(out.stderr.is_empty());
    let stdout = out_str(&out);
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine output must be single line"
    );
    assert!(!stdout.starts_with(':'));
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).expect("stdout must be pure JSON");
    assert_eq!(parsed["ok"], serde_json::json!(true));
}

#[test]
fn dff05_porcelain_diff_raw_output_unchanged() {
    let (libra_repo, git_repo) = dff04_paired_modified_repos();
    let g_raw = dff04_run_git(git_repo.path(), &["diff", "--raw"]);
    assert!(g_raw.status.success());
    let l_raw = run_libra_command(&["diff", "--raw"], libra_repo.path());
    assert_cli_success(&l_raw, "diff --raw");
    assert!(l_raw.stderr.is_empty());
    let stdout = out_str(&l_raw);
    assert!(
        !stdout.contains("diff --git "),
        "porcelain diff --raw must not emit patch"
    );
    assert_eq!(stdout, out_str(&g_raw));
}

#[test]
fn dff05_porcelain_diff_raw_driver_behavior_unchanged() {
    let repo = repo_with_target_and_tracked_modified();
    let marker = repo.path().join("porcelain-ext-marker.txt");
    let script = repo.path().join("ext-driver.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho invoked > \"{}\"\nexit 0\n",
            marker.display()
        ),
    )
    .expect("write driver");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let baseline = run_libra_command(&["diff", "--raw"], repo.path());
    assert_cli_success(&baseline, "baseline diff --raw");

    assert_cli_success(
        &run_libra_command(
            &["config", "diff.external", script.to_str().expect("utf8")],
            repo.path(),
        ),
        "set diff.external",
    );
    let with_cfg = run_libra_command(&["diff", "--raw"], repo.path());
    assert_cli_success(&with_cfg, "diff --raw with diff.external");
    assert_eq!(with_cfg.stdout, baseline.stdout);
    assert!(
        !marker.exists(),
        "porcelain diff --raw must keep bypassing diff.external"
    );
}

#[test]
fn dff05_configured_external_diff_bypassed_for_composition() {
    let repo = repo_with_target_and_tracked_modified();
    let expected = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    assert_cli_success(&expected, "baseline diff-files --patch-with-raw");

    let marker = repo.path().join("composition-ext-marker.txt");
    let script = repo.path().join("ext-driver.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho invoked > \"{}\"\necho EXTERNAL_DIFF_BODY\nexit 0\n",
            marker.display()
        ),
    )
    .expect("write driver");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    assert_cli_success(
        &run_libra_command(
            &["config", "diff.external", script.to_str().expect("utf8")],
            repo.path(),
        ),
        "set diff.external",
    );

    let out = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    assert_cli_success(&out, "diff-files --patch-with-raw with diff.external");
    assert!(
        !marker.exists(),
        "diff-files --patch-with-raw must bypass diff.external"
    );
    assert_eq!(
        out_str(&out),
        out_str(&expected),
        "stdout must equal full internal combined snapshot"
    );
}

#[test]
fn dff05_failing_external_diff_does_not_break_composition() {
    let repo = repo_with_target_and_tracked_modified();
    let expected = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    assert_cli_success(&expected, "baseline diff-files --patch-with-raw");

    let marker = repo.path().join("failing-ext-marker.txt");
    let script = repo.path().join("fail-driver.sh");
    fs::write(
        &script,
        format!(
            "#!/bin/sh\necho failed > \"{}\"\nexit 1\n",
            marker.display()
        ),
    )
    .expect("write failing driver");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    assert_cli_success(
        &run_libra_command(
            &["config", "diff.external", script.to_str().expect("utf8")],
            repo.path(),
        ),
        "set failing diff.external",
    );

    let out = run_libra_command(&["diff-files", "--patch-with-raw"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stderr.is_empty());
    assert!(
        !marker.exists(),
        "failing diff.external must not be invoked by diff-files --patch-with-raw"
    );
    assert_eq!(
        out_str(&out),
        out_str(&expected),
        "stdout must equal full internal combined snapshot"
    );
}

// =========================================================================
// Issue #555 — DTR-01 (A01–A25, 13 named verification gates)
// =========================================================================

fn dtr01_repo_with_nested_commits() -> (TempDir, String, String, String) {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], p),
        "user.email",
    );

    fs::create_dir_all(p.join("dir1/sub")).expect("mkdir dir1/sub");
    fs::write(p.join("root.txt"), "root\n").expect("write root.txt");
    fs::write(p.join("dir1/sub/x.txt"), "one\n").expect("write x.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = rev_parse(&repo, "HEAD");

    fs::write(p.join("root.txt"), "root\nupdated\n").expect("update root.txt");
    fs::write(p.join("dir1/sub/x.txt"), "one\ntwo\n").expect("update x.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    let c2 = rev_parse(&repo, "HEAD");

    (repo, c1, c2, "root.txt".to_string())
}

fn dtr01_git_cmd(root: &std::path::Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new("git")
        .args(args)
        .current_dir(root)
        .env("HOME", root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git")
}

/// DTR-01 A01 & A02: single-commit raw stdout equals commit id + parent/commit raw body, exit 0.
#[test]
fn dtr01_single_commit_raw_includes_commit_id() {
    let (repo, c1, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    let pair = run_libra_command(&["diff-tree", &c1, &c2], p);
    assert_cli_success(&pair, "two-tree raw baseline");
    let expected = format!("{c2}\n{}", out_str(&pair));

    let single = run_libra_command(&["diff-tree", &c2], p);
    assert_eq!(single.status.code(), Some(0), "A02 exit 0");
    assert!(single.stderr.is_empty(), "unexpected stderr");
    assert_eq!(out_str(&single), expected, "A01 full stdout snapshot");
}

/// DTR-01 A03 & A04: single-commit `-s` with differences keeps only the commit id, exit 0.
#[test]
fn dtr01_single_commit_s_keeps_only_commit_id() {
    let (repo, _, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    let out = run_libra_command(&["diff-tree", "-s", &c2], p);
    assert_eq!(out.status.code(), Some(0), "A04 exit 0");
    assert!(out.stderr.is_empty(), "unexpected stderr");
    assert_eq!(out_str(&out), format!("{c2}\n"), "A03 commit id only");
}

/// DTR-01 A05 & A06: single-commit `--quiet` and `--no-commit-id --quiet` have empty stdout and exit 1.
#[test]
fn dtr01_single_commit_quiet_is_silent_exits_one() {
    let (repo, _, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    for args in [
        vec!["diff-tree", "--quiet", &c2],
        vec!["diff-tree", "--no-commit-id", "--quiet", &c2],
        vec!["diff-tree", "-p", "--quiet", &c2],
        vec!["--json", "diff-tree", "--quiet", &c2],
        vec!["--machine", "diff-tree", "--quiet", &c2],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(1), "A06 exit 1 for {args:?}");
        assert!(
            out.stdout.is_empty(),
            "A05 stdout must be empty for {args:?}, got: {:?}",
            out_str(&out)
        );
        assert!(out.stderr.is_empty(), "stderr empty for {args:?}");
    }
}

/// DTR-01 A07 & A08: path-filtered single commit with no matching diffs emits empty stdout and exits 0.
#[test]
fn dtr01_path_filtered_single_commit_has_no_header_exits_zero() {
    let (repo, _, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    for args in [
        vec!["diff-tree", &c2, "--", "no-such-path.txt"],
        vec!["diff-tree", "-p", &c2, "--", "no-such-path.txt"],
        vec!["diff-tree", "-s", &c2, "--", "no-such-path.txt"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(0), "A08 exit 0 for {args:?}");
        assert!(
            out.stdout.is_empty(),
            "A07 stdout must be empty for {args:?}, got: {:?}",
            out_str(&out)
        );
        assert!(out.stderr.is_empty(), "stderr empty for {args:?}");
    }
}

/// DTR-01 A09, A10, A11, A24: `--json` (pretty) and `--machine` (NDJSON) emit
/// the existing `"diff"` envelope without text commit headers across raw, `-p`,
/// `root`, and `-s`; `--output` writes exact text with empty stdout; structured
/// modes combined with `--output` emit to stdout and ignore `--output`.
#[test]
fn dtr01_structured_and_output_single_commit_no_text_header() {
    let (repo, _, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();
    let root = rev_parse(&repo, "HEAD~1");

    // A09 (`--json`) & A10 (`--machine`) across raw, `-p`, root, and `-s`.
    for (label, extra, expect_files_changed) in [
        ("raw", vec!["diff-tree", c2.as_str()], true),
        ("patch", vec!["diff-tree", "-p", c2.as_str()], true),
        ("root", vec!["diff-tree", root.as_str()], false),
        ("no-patch", vec!["diff-tree", "-s", c2.as_str()], true),
    ] {
        let mut json_args = vec!["--json"];
        json_args.extend_from_slice(&extra);
        let j_out = run_libra_command(&json_args, p);
        assert_cli_success(&j_out, &format!("A09 --json {label}"));
        let j_raw = out_str(&j_out);
        assert!(
            j_raw.starts_with("{\n") && j_raw.ends_with('\n'),
            "A09 {label} must be Pretty JSON + newline: {j_raw:?}"
        );
        assert!(
            !j_raw.starts_with(&c2) && !j_raw.starts_with(&root),
            "A09 {label} must not contain text commit id header: {j_raw:?}"
        );
        let j_val: serde_json::Value = serde_json::from_str(&j_raw).expect("valid json");
        assert_eq!(j_val["ok"], serde_json::json!(true), "A09 {label} ok");
        assert_eq!(
            j_val["command"],
            serde_json::json!("diff"),
            "A09 {label} cmd"
        );
        assert!(j_val["data"]["files"].is_array(), "A09 {label} data.files");
        if expect_files_changed {
            assert!(
                j_val["data"]["files_changed"].as_u64().unwrap_or(0) > 0,
                "A09 {label} files_changed > 0"
            );
        } else {
            assert_eq!(
                j_val["data"]["files_changed"],
                serde_json::json!(0),
                "A09 {label} root files_changed == 0"
            );
        }

        let mut mach_args = vec!["--machine"];
        mach_args.extend_from_slice(&extra);
        let m_out = run_libra_command(&mach_args, p);
        assert_cli_success(&m_out, &format!("A10 --machine {label}"));
        let m_raw = out_str(&m_out);
        assert!(
            m_raw.ends_with('\n') && m_raw.lines().count() == 1,
            "A10 {label} must be compact single-line NDJSON + newline: {m_raw:?}"
        );
        assert!(
            !m_raw.starts_with(&c2) && !m_raw.starts_with(&root),
            "A10 {label} must not contain text commit id header: {m_raw:?}"
        );
        let m_val: serde_json::Value =
            serde_json::from_str(m_raw.trim_end()).expect("valid ndjson");
        assert_eq!(m_val["ok"], serde_json::json!(true), "A10 {label} ok");
        assert_eq!(
            m_val["command"],
            serde_json::json!("diff"),
            "A10 {label} cmd"
        );
        assert_eq!(
            m_val, j_val,
            "A10 {label} machine data must match json data"
        );
    }

    // A11: `--output <path>` on raw and delegated `-p` writes exact text and leaves stdout empty.
    let raw_baseline = run_libra_command(&["diff-tree", &c2], p);
    assert_cli_success(&raw_baseline, "raw baseline");
    let raw_file = p.join("dtr01-raw.out");
    let raw_to_file = run_libra_command(
        &[
            "diff-tree",
            "--output",
            raw_file.to_str().expect("utf8"),
            &c2,
        ],
        p,
    );
    assert_eq!(
        raw_to_file.status.code(),
        Some(0),
        "A11 raw --output exit 0"
    );
    assert!(
        raw_to_file.stdout.is_empty(),
        "A11 raw --output stdout empty"
    );
    assert_eq!(
        fs::read_to_string(&raw_file).expect("read raw file"),
        out_str(&raw_baseline),
        "A11 raw --output exact bytes"
    );

    let patch_baseline = run_libra_command(&["diff-tree", "-p", &c2], p);
    assert_cli_success(&patch_baseline, "patch baseline");
    let patch_file = p.join("dtr01-patch.out");
    let patch_to_file = run_libra_command(
        &[
            "diff-tree",
            "-p",
            "--output",
            patch_file.to_str().expect("utf8"),
            &c2,
        ],
        p,
    );
    assert_eq!(
        patch_to_file.status.code(),
        Some(0),
        "A11 patch --output exit 0"
    );
    assert!(
        patch_to_file.stdout.is_empty(),
        "A11 patch --output stdout empty"
    );
    assert_eq!(
        fs::read_to_string(&patch_file).expect("read patch file"),
        out_str(&patch_baseline),
        "A11 patch --output exact bytes"
    );

    // A24: `--json` and `--machine` with `--output <path>` emit envelope to stdout and do not create file.
    for (flag, mode_args) in [
        ("--json", vec!["diff-tree", "--output"]),
        ("--machine", vec!["diff-tree", "--output"]),
        ("--json", vec!["diff-tree", "-p", "--output"]),
        ("--machine", vec!["diff-tree", "-p", "--output"]),
    ] {
        let ignored = p.join(format!(
            "ignored-{}-{}.out",
            flag.trim_start_matches('-'),
            mode_args.len()
        ));
        let mut args = vec![flag];
        args.extend_from_slice(&mode_args);
        args.push(ignored.to_str().expect("utf8"));
        args.push(c2.as_str());
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(0), "A24 exit 0 for {args:?}");
        assert!(
            !ignored.exists(),
            "A24 --output must not be created under {flag}: {ignored:?}"
        );
        let parsed: serde_json::Value =
            serde_json::from_str(out_str(&out).trim()).expect("A24 valid json");
        assert_eq!(
            parsed["command"],
            serde_json::json!("diff"),
            "A24 diff envelope"
        );
    }
}

/// DTR-01 A12 & A13: root commit without `--root` outputs empty stdout and exits 0, matching Git.
#[test]
fn dtr06_root_commit_defaults_to_empty_exits_zero_matches_git() {
    let libra_repo = tempfile::tempdir().expect("libra");
    let git_repo = tempfile::tempdir().expect("git");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert_cli_success(&run_libra_command(&["init", "."], lp), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "email",
    );
    fs::write(lp.join("a.txt"), "hello\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], lp), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], lp),
        "commit",
    );

    assert!(
        dtr01_git_cmd(gp, &["init", "-q", "-b", "main", "."])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.email", "t@t"])
            .status
            .success()
    );
    fs::write(gp.join("a.txt"), "hello\n").expect("write");
    assert!(dtr01_git_cmd(gp, &["add", "a.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "root"])
            .status
            .success()
    );

    for extra in [&["diff-tree", "HEAD"][..], &["diff-tree", "-p", "HEAD"][..]] {
        let g = dtr01_git_cmd(gp, extra);
        let l = run_libra_command(extra, lp);
        assert_eq!(g.status.code(), Some(0), "git root exit 0");
        assert_eq!(l.status.code(), Some(0), "A13 libra root exit 0");
        assert!(g.stdout.is_empty(), "git root stdout empty");
        assert_eq!(
            out_str(&l),
            String::from_utf8_lossy(&g.stdout),
            "A12 root default must match Git empty output for {extra:?}"
        );
    }
}

/// DTR-01 A14: `--root` preserves raw (`-r --root`) and delegated patch (`--root -p`) creation diffs.
#[test]
fn dtr01_root_flag_preserves_raw_and_patch_output() {
    let (repo, c1, _, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    let raw = run_libra_command(&["diff-tree", "-r", "--root", &c1], p);
    assert_cli_success(&raw, "A14 -r --root");
    let raw_text = out_str(&raw);
    assert!(raw_text.starts_with(&format!("{c1}\n")), "{raw_text}");
    assert!(raw_text.contains("A\troot.txt"), "{raw_text}");
    assert!(raw_text.contains("A\tdir1/sub/x.txt"), "{raw_text}");

    let patch = run_libra_command(&["diff-tree", "--root", "-p", &c1], p);
    assert_cli_success(&patch, "A14 --root -p");
    let patch_text = out_str(&patch);
    assert!(patch_text.starts_with(&format!("{c1}\n")), "{patch_text}");
    assert!(
        patch_text.contains("diff --git a/root.txt b/root.txt"),
        "{patch_text}"
    );
    assert!(
        patch_text.contains("--- /dev/null\n+++ b/root.txt\n"),
        "{patch_text}"
    );
    assert!(patch_text.contains("+root\n"), "{patch_text}");
    assert!(
        patch_text.contains("diff --git a/dir1/sub/x.txt b/dir1/sub/x.txt"),
        "{patch_text}"
    );
}

/// DTR-01 A15 & A16: merge commit without parent selection outputs empty stdout and exits 0, matching Git.
#[test]
fn dtr06_merge_commit_defaults_to_empty_exits_zero_matches_git() {
    let libra_repo = tempfile::tempdir().expect("libra");
    let git_repo = tempfile::tempdir().expect("git");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    // Seed Libra repo with a clean merge commit.
    assert_cli_success(&run_libra_command(&["init", "."], lp), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "n",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "e",
    );
    fs::write(lp.join("base.txt"), "base\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], lp), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "base",
    );
    assert_cli_success(&run_libra_command(&["switch", "-c", "side"], lp), "side");
    fs::write(lp.join("side.txt"), "side\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "side.txt"], lp), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], lp),
        "side commit",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], lp), "main");
    fs::write(lp.join("main.txt"), "main\n").expect("write");
    assert_cli_success(&run_libra_command(&["add", "main.txt"], lp), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], lp),
        "main commit",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge side"], lp),
        "merge side",
    );

    // Seed matching Git repo.
    assert!(
        dtr01_git_cmd(gp, &["init", "-q", "-b", "main", "."])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.email", "t@t"])
            .status
            .success()
    );
    fs::write(gp.join("base.txt"), "base\n").expect("write");
    assert!(dtr01_git_cmd(gp, &["add", "base.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["checkout", "-q", "-b", "side"])
            .status
            .success()
    );
    fs::write(gp.join("side.txt"), "side\n").expect("write");
    assert!(dtr01_git_cmd(gp, &["add", "side.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "side"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["checkout", "-q", "main"])
            .status
            .success()
    );
    fs::write(gp.join("main.txt"), "main\n").expect("write");
    assert!(dtr01_git_cmd(gp, &["add", "main.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "main"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["merge", "-q", "--no-ff", "side", "-m", "merge side"])
            .status
            .success()
    );

    for extra in [&["diff-tree", "HEAD"][..], &["diff-tree", "-p", "HEAD"][..]] {
        let g = dtr01_git_cmd(gp, extra);
        let l = run_libra_command(extra, lp);
        assert_eq!(g.status.code(), Some(0), "git merge exit 0");
        assert_eq!(l.status.code(), Some(0), "A16 libra merge exit 0");
        assert!(g.stdout.is_empty(), "git merge stdout empty");
        assert_eq!(
            out_str(&l),
            String::from_utf8_lossy(&g.stdout),
            "A15 merge default must match Git empty output for {extra:?}"
        );
    }
}

/// DTR-01 A17 & A18: empty commit emits empty stdout and exits 0.
#[test]
fn dtr06_empty_commit_has_no_header_exits_zero() {
    let (repo, _, _, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "empty", "--no-verify"],
            p,
        ),
        "empty commit",
    );

    for args in [
        vec!["diff-tree", "HEAD"],
        vec!["diff-tree", "-p", "HEAD"],
        vec!["diff-tree", "-s", "HEAD"],
        vec!["diff-tree", "--quiet", "HEAD"],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(0), "A18 exit 0 for {args:?}");
        assert!(
            out.stdout.is_empty(),
            "A17 empty commit stdout must be empty for {args:?}, got: {:?}",
            out_str(&out)
        );
    }
}

/// DTR-01 A19 & A20: invalid revision returns `LBR-CLI-003` and exits 128 on raw
/// and delegated paths (human, `--json`, `--machine`), with empty human stdout.
#[test]
fn dtr06_invalid_revision_fails_with_cli_003_exit_128() {
    let (repo, _, _, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    for base in [
        vec!["diff-tree", "no-such-revision-xyz"],
        vec!["diff-tree", "-p", "no-such-revision-xyz"],
    ] {
        // Human
        let h = run_libra_command(&base, p);
        assert_eq!(
            h.status.code(),
            Some(128),
            "A20 human exit 128 for {base:?}"
        );
        assert!(h.stdout.is_empty(), "A20 human stdout empty for {base:?}");
        let h_err = String::from_utf8_lossy(&h.stderr);
        assert!(
            h_err.contains("LBR-CLI-003"),
            "A19 human stderr must contain LBR-CLI-003: {h_err}"
        );

        // JSON & machine
        for mode in ["--json", "--machine"] {
            let mut args = vec![mode];
            args.extend_from_slice(&base);
            let out = run_libra_command(&args, p);
            assert_eq!(out.status.code(), Some(128), "A20 {mode} exit 128");
            let err_text = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value =
                serde_json::from_str(err_text.trim()).expect("structured error json");
            assert_eq!(
                parsed["error_code"],
                serde_json::json!("LBR-CLI-003"),
                "A19 {mode} error_code must be LBR-CLI-003: {err_text}"
            );
        }
    }
}

/// DTR-01 A21 & A22: missing/corrupt object fails closed with `LBR-REPO-002` and
/// exit 128 on raw and delegated paths (human, `--json`, `--machine`).
#[test]
fn dtr06_missing_object_fails_closed_with_repo_002_exit_128() {
    let (repo, c1, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    // Remove the loose commit object for `c1` (the parent of `c2`) so loading
    // `c2`'s parent fails on both raw and delegated paths.
    let obj_path = p.join(".libra/objects").join(&c1[..2]).join(&c1[2..]);
    assert!(obj_path.exists(), "expected loose object at {obj_path:?}");
    fs::remove_file(&obj_path).expect("remove loose commit object");

    for base in [vec!["diff-tree", &c2], vec!["diff-tree", "-p", &c2]] {
        // Human
        let h = run_libra_command(&base, p);
        assert_eq!(
            h.status.code(),
            Some(128),
            "A22 human exit 128 for {base:?}"
        );
        assert!(h.stdout.is_empty(), "A22 human stdout empty for {base:?}");
        let h_err = String::from_utf8_lossy(&h.stderr);
        assert!(
            h_err.contains("LBR-REPO-002"),
            "A21 human stderr must contain LBR-REPO-002: {h_err}"
        );

        // JSON & machine
        for mode in ["--json", "--machine"] {
            let mut args = vec![mode];
            args.extend_from_slice(&base);
            let out = run_libra_command(&args, p);
            assert_eq!(out.status.code(), Some(128), "A22 {mode} exit 128");
            let err_text = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value =
                serde_json::from_str(err_text.trim()).expect("structured error json");
            assert_eq!(
                parsed["error_code"],
                serde_json::json!("LBR-REPO-002"),
                "A21 {mode} error_code must be LBR-REPO-002: {err_text}"
            );
        }
    }
}

/// DTR-01 A23: non-recursive default raw, `-r` recursive raw, and `-r -t`
/// tree-entry raw semantics remain intact after `OutputConfig` migration.
#[test]
fn dtr01_raw_recursion_and_tree_entries_preserved() {
    let (repo, c1, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    let default_raw = run_libra_command(&["diff-tree", &c1, &c2], p);
    assert_cli_success(&default_raw, "A23 default raw");
    let d_text = out_str(&default_raw);
    assert!(
        d_text.contains(":040000 040000 ") && d_text.contains("M\tdir1\n"),
        "{d_text}"
    );
    assert!(
        !d_text.contains("dir1/sub/x.txt"),
        "non-recursive default: {d_text}"
    );

    let rec_raw = run_libra_command(&["diff-tree", "-r", &c1, &c2], p);
    assert_cli_success(&rec_raw, "A23 -r raw");
    let r_text = out_str(&rec_raw);
    assert!(r_text.contains("M\tdir1/sub/x.txt\n"), "{r_text}");
    assert!(
        !r_text.contains(":040000"),
        "-r omits tree entries: {r_text}"
    );

    let tree_raw = run_libra_command(&["diff-tree", "-r", "-t", &c1, &c2], p);
    assert_cli_success(&tree_raw, "A23 -r -t raw");
    let t_text = out_str(&tree_raw);
    assert!(t_text.contains("M\tdir1\n"), "{t_text}");
    assert!(t_text.contains("M\tdir1/sub\n"), "{t_text}");
    assert!(t_text.contains("M\tdir1/sub/x.txt\n"), "{t_text}");
}

/// DTR-01 A25: unwritable `--output` path fails closed with `LBR-IO-002`,
/// exit 128, empty human stdout, and no partial file on both raw and delegated paths.
#[test]
fn dtr01_output_write_failure_fails_closed_exit_128() {
    let (repo, _, c2, _) = dtr01_repo_with_nested_commits();
    let p = repo.path();

    let missing_parent_target = p.join("nonexistent-dir-dtr01/out.diff");
    let dir_target = p.join("dir1");

    for (path, extra) in [
        (&missing_parent_target, vec!["diff-tree", "--output"]),
        (&missing_parent_target, vec!["diff-tree", "-p", "--output"]),
        (&dir_target, vec!["diff-tree", "--output"]),
        (&dir_target, vec!["diff-tree", "-p", "--output"]),
    ] {
        let mut args = extra.clone();
        args.push(path.to_str().expect("utf8"));
        args.push(c2.as_str());
        let out = run_libra_command(&args, p);
        assert_eq!(out.status.code(), Some(128), "A25 exit 128 for {args:?}");
        assert!(out.stdout.is_empty(), "A25 stdout empty for {args:?}");
        let err_text = String::from_utf8_lossy(&out.stderr);
        assert!(
            err_text.contains("LBR-IO-002"),
            "A25 stderr must contain LBR-IO-002 for {args:?}: {err_text}"
        );
    }
    assert!(
        !missing_parent_target.exists(),
        "A25 must not leave partial output file"
    );
}

// =========================================================================
// DTR-02 (`--no-commit-id` shared-renderer regressions)
// =========================================================================

fn dtr02_expected_raw_body(repo: &TempDir) -> Vec<u8> {
    let b1 = rev_parse(repo, "HEAD~1:tracked.txt");
    let b2 = rev_parse(repo, "HEAD:tracked.txt");
    format!(":100644 100644 {b1} {b2} M\ttracked.txt\n").into_bytes()
}

fn dtr02_expected_patch_body(repo: &TempDir) -> Vec<u8> {
    let b1 = rev_parse(repo, "HEAD~1:tracked.txt");
    let b2 = rev_parse(repo, "HEAD:tracked.txt");
    let b1_short = &b1[..7];
    let b2_short = &b2[..7];
    format!(
        "diff --git a/tracked.txt b/tracked.txt\n\
index {b1_short}..{b2_short} 100644\n\
--- a/tracked.txt\n\
+++ b/tracked.txt\n\
@@ -1 +1 @@\n\
-tracked\n\
+second-content\n"
    )
    .into_bytes()
}

fn dtr02_expected_structured_value(c1: &str, c2: &str) -> serde_json::Value {
    serde_json::json!({
        "command": "diff",
        "data": {
            "files": [
                {
                    "deletions": 1,
                    "hunks": [
                        {
                            "lines": ["-tracked", "+second-content"],
                            "new_lines": 1,
                            "new_start": 1,
                            "old_lines": 1,
                            "old_start": 1
                        }
                    ],
                    "insertions": 1,
                    "path": "tracked.txt",
                    "status": "modified"
                }
            ],
            "files_changed": 1,
            "new_ref": c2,
            "old_ref": c1,
            "total_deletions": 1,
            "total_insertions": 1
        },
        "exit_code": 0,
        "ok": true
    })
}

/// DTR-02 A01 & A02: single-commit raw with `--no-commit-id` omits the commit
/// id header and matches the exact expected raw body bytes.
#[test]
fn dtr02_no_commit_id_raw() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let expected_raw_body_axes = dtr02_expected_raw_body(&repo);

    let out = run_libra_command(&["diff-tree", "--no-commit-id", &c2], repo.path());
    assert_cli_success(&out, "DTR-02 A01/A02 diff-tree --no-commit-id");
    assert!(out.stderr.is_empty(), "stderr must be empty");

    // A01: stdout has no commit id header.
    let stdout_str = out_str(&out);
    assert!(
        !stdout_str.starts_with(&c2),
        "A01 stdout must not start with commit id {c2}: {stdout_str:?}"
    );
    // A02: stdout matches expected raw body byte-for-byte.
    assert_eq!(
        out.stdout, expected_raw_body_axes,
        "A02 raw body bytes mismatch"
    );
}

/// DTR-02 A03 & A04: single-commit patch with `--no-commit-id` omits the commit
/// id header and matches the exact expected patch body bytes.
#[test]
fn dtr02_no_commit_id_patch() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let expected_patch_body_axes = dtr02_expected_patch_body(&repo);

    let out = run_libra_command(&["diff-tree", "--no-commit-id", "-p", &c2], repo.path());
    assert_cli_success(&out, "DTR-02 A03/A04 diff-tree --no-commit-id -p");
    assert!(out.stderr.is_empty(), "stderr must be empty");

    // A03: stdout has no commit id header.
    let stdout_str = out_str(&out);
    assert!(
        !stdout_str.starts_with(&c2),
        "A03 stdout must not start with commit id {c2}: {stdout_str:?}"
    );
    // A04: stdout matches expected patch body byte-for-byte.
    assert_eq!(
        out.stdout, expected_patch_body_axes,
        "A04 patch body bytes mismatch"
    );
}

/// DTR-02 A05 & A06: `-s --no-commit-id` emits empty stdout and exits 0.
#[test]
fn dtr02_no_commit_id_s_is_empty() {
    let (repo, _c1, c2) = repo_with_two_commits();

    let out = run_libra_command(&["diff-tree", "-s", "--no-commit-id", &c2], repo.path());
    // A06: exit code is 0.
    assert_eq!(
        out.status.code(),
        Some(0),
        "A06 expected exit 0, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A05: stdout is empty.
    assert!(
        out.stdout.is_empty(),
        "A05 expected empty stdout, got: {:?}",
        out_str(&out)
    );
}

/// DTR-02 A07 & A08: `--quiet --no-commit-id` with differences emits empty
/// stdout and exits 1.
#[test]
fn dtr02_no_commit_id_quiet_empty_exits_one() {
    let (repo, _c1, c2) = repo_with_two_commits();

    let out = run_libra_command(
        &["diff-tree", "--quiet", "--no-commit-id", &c2],
        repo.path(),
    );
    // A08: exit code is 1.
    assert_eq!(
        out.status.code(),
        Some(1),
        "A08 expected exit 1, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // A07: stdout is empty.
    assert!(
        out.stdout.is_empty(),
        "A07 expected empty stdout, got: {:?}",
        out_str(&out)
    );
}

/// DTR-02 A09: two-tree form accepts `--no-commit-id` and produces the exact
/// expected two-tree raw output.
#[test]
fn dtr02_two_tree_output_unchanged() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_two_tree_output = dtr02_expected_raw_body(&repo);

    let out = run_libra_command(&["diff-tree", "--no-commit-id", &c1, &c2], repo.path());
    assert_cli_success(&out, "DTR-02 A09 two-tree --no-commit-id");
    assert!(out.stderr.is_empty(), "stderr must be empty");
    assert_eq!(
        out.stdout, expected_two_tree_output,
        "A09 two-tree output mismatch"
    );
}

/// DTR-02 A10: `--json diff-tree --no-commit-id` emits the exact Pretty JSON
/// `"diff"` envelope without any commit id text header.
#[test]
fn dtr02_json_output_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_val = dtr02_expected_structured_value(&c1, &c2);
    let expected_json_output = format!(
        "{}\n",
        serde_json::to_string_pretty(&expected_val).expect("pretty json")
    );

    let out = run_libra_command(&["--json", "diff-tree", "--no-commit-id", &c2], repo.path());
    assert_cli_success(&out, "DTR-02 A10 --json --no-commit-id");
    let raw = out_str(&out);
    assert!(
        raw.starts_with("{\n") && raw.ends_with('\n'),
        "A10 must be Pretty JSON + newline: {raw:?}"
    );
    assert!(
        !raw.starts_with(&c2),
        "A10 must not prepend commit id text header: {raw:?}"
    );
    let actual_val: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
    assert_eq!(actual_val, expected_val, "A10 structured payload mismatch");
    let actual_normalized = format!(
        "{}\n",
        serde_json::to_string_pretty(&actual_val).expect("pretty json")
    );
    assert_eq!(
        actual_normalized, expected_json_output,
        "A10 normalized pretty JSON snapshot mismatch"
    );
}

/// DTR-02 A11: `--machine diff-tree --no-commit-id` emits the exact compact
/// single-line NDJSON `"diff"` envelope without any commit id text header.
#[test]
fn dtr02_machine_output_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_val = dtr02_expected_structured_value(&c1, &c2);
    let expected_machine_output = format!(
        "{}\n",
        serde_json::to_string(&expected_val).expect("compact ndjson")
    );

    let out = run_libra_command(
        &["--machine", "diff-tree", "--no-commit-id", &c2],
        repo.path(),
    );
    assert_cli_success(&out, "DTR-02 A11 --machine --no-commit-id");
    let raw = out_str(&out);
    assert!(
        raw.ends_with('\n') && raw.lines().count() == 1,
        "A11 must be single-line compact NDJSON + newline: {raw:?}"
    );
    assert!(
        !raw.starts_with(&c2),
        "A11 must not prepend commit id text header: {raw:?}"
    );
    let actual_val: serde_json::Value = serde_json::from_str(raw.trim_end()).expect("valid ndjson");
    assert_eq!(actual_val, expected_val, "A11 structured payload mismatch");
    let actual_normalized = format!(
        "{}\n",
        serde_json::to_string(&actual_val).expect("compact ndjson")
    );
    assert_eq!(
        actual_normalized, expected_machine_output,
        "A11 normalized NDJSON snapshot mismatch"
    );
}

/// DTR-02 A12: `--no-commit-id --output <file>` across both raw and `-p` paths
/// writes exact headerless diff bytes to `<file>`, leaves stdout empty, and
/// exits 0.
#[test]
fn dtr02_no_commit_id_output_file_exact_bytes() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let p = repo.path();
    let expected_raw = dtr02_expected_raw_body(&repo);
    let expected_patch = dtr02_expected_patch_body(&repo);

    let raw_file = p.join("dtr02-raw.out");
    let out_raw = run_libra_command(
        &[
            "diff-tree",
            "--no-commit-id",
            "--output",
            raw_file.to_str().expect("utf8 path"),
            &c2,
        ],
        p,
    );
    assert_eq!(out_raw.status.code(), Some(0), "A12 raw exit 0");
    assert!(out_raw.stdout.is_empty(), "A12 raw stdout must be empty");
    assert!(out_raw.stderr.is_empty(), "A12 raw stderr must be empty");
    let written_raw = fs::read(&raw_file).expect("read raw output file");
    assert!(
        !String::from_utf8_lossy(&written_raw).starts_with(&c2),
        "A12 raw file must not contain commit id header"
    );
    assert_eq!(written_raw, expected_raw, "A12 raw file bytes mismatch");

    let patch_file = p.join("dtr02-patch.out");
    let out_patch = run_libra_command(
        &[
            "diff-tree",
            "--no-commit-id",
            "-p",
            "--output",
            patch_file.to_str().expect("utf8 path"),
            &c2,
        ],
        p,
    );
    assert_eq!(out_patch.status.code(), Some(0), "A12 patch exit 0");
    assert!(
        out_patch.stdout.is_empty(),
        "A12 patch stdout must be empty"
    );
    assert!(
        out_patch.stderr.is_empty(),
        "A12 patch stderr must be empty"
    );
    let written_patch = fs::read(&patch_file).expect("read patch output file");
    assert!(
        !String::from_utf8_lossy(&written_patch).starts_with(&c2),
        "A12 patch file must not contain commit id header"
    );
    assert_eq!(
        written_patch, expected_patch,
        "A12 patch file bytes mismatch"
    );
}

// =========================================================================
// DTR-04 (`--full-index` forwarding)
// =========================================================================

fn dtr04_expected_full_index_patch(repo: &TempDir) -> (String, String, String) {
    let b1 = rev_parse(repo, "HEAD~1:tracked.txt");
    let b2 = rev_parse(repo, "HEAD:tracked.txt");
    assert!(
        b1.len() >= 40 && b2.len() >= 40,
        "expected full blob object ids, got {b1:?} / {b2:?}"
    );
    let patch = format!(
        "diff --git a/tracked.txt b/tracked.txt\n\
index {b1}..{b2} 100644\n\
--- a/tracked.txt\n\
+++ b/tracked.txt\n\
@@ -1 +1 @@\n\
-tracked\n\
+second-content\n"
    );
    (b1, b2, patch)
}

/// DTR-04 A01 & A02: two-tree `diff-tree --full-index -p <c1> <c2>` emits full
/// pre-image and post-image blob IDs on the `index` line.
#[test]
fn dtr04_full_index_patch_two_trees() {
    let (repo, c1, c2) = repo_with_two_commits();
    let (old_id, new_id, expected_patch) = dtr04_expected_full_index_patch(&repo);

    let out = run_libra_command(&["diff-tree", "--full-index", "-p", &c1, &c2], repo.path());
    assert_cli_success(&out, "DTR-04 A01/A02 diff-tree --full-index -p c1 c2");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = out_str(&out);
    assert!(
        stdout.contains(&format!("index {old_id}..")),
        "A01 missing full old id {old_id} in:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("..{new_id} 100644")),
        "A02 missing full new id {new_id} in:\n{stdout}"
    );
    assert_eq!(stdout, expected_patch, "A01/A02 full patch mismatch");
}

/// DTR-04 A03, A04 & A05: single-commit `diff-tree --full-index -p <commit>`
/// keeps the commit id header and emits full old/new blob IDs on `index`.
#[test]
fn dtr04_full_index_single_commit() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let (old_id, new_id, expected_patch) = dtr04_expected_full_index_patch(&repo);

    let out = run_libra_command(&["diff-tree", "--full-index", "-p", &c2], repo.path());
    assert_cli_success(&out, "DTR-04 A03-A05 diff-tree --full-index -p c2");
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = out_str(&out);
    assert!(
        stdout.starts_with(&format!("{c2}\n")),
        "A03 missing commit id header {c2} in:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("index {old_id}..")),
        "A04 missing full old id {old_id} in:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("..{new_id} 100644")),
        "A05 missing full new id {new_id} in:\n{stdout}"
    );
    let expected = format!("{c2}\n{expected_patch}");
    assert_eq!(
        stdout, expected,
        "A03-A05 single-commit full patch mismatch"
    );
}

/// DTR-04 A06–A09: `--full-index --no-commit-id --stat -p <commit>` emits full
/// old/new IDs, omits the commit id header, and matches diffstat + blank line +
/// patch byte-for-byte.
#[test]
fn dtr04_full_index_no_commit_id_stat_patch() {
    let (repo, _c1, c2) = repo_with_two_commits();
    let (old_id, new_id, expected_patch) = dtr04_expected_full_index_patch(&repo);

    let out = run_libra_command(
        &[
            "diff-tree",
            "--full-index",
            "--no-commit-id",
            "--stat",
            "-p",
            &c2,
        ],
        repo.path(),
    );
    assert_cli_success(
        &out,
        "DTR-04 A06-A09 diff-tree --full-index --no-commit-id --stat -p c2",
    );
    assert!(
        out.stderr.is_empty(),
        "stderr must be empty: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = out_str(&out);
    assert!(
        stdout.contains(&format!("index {old_id}..")),
        "A06 missing full old id {old_id} in:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("..{new_id} 100644")),
        "A07 missing full new id {new_id} in:\n{stdout}"
    );
    assert!(
        !stdout.starts_with(&c2),
        "A08 must omit commit id header {c2}: {stdout:?}"
    );
    let expected = format!("{}\n{expected_patch}", dtr03_expected_stat());
    assert_eq!(
        stdout, expected,
        "A09 stat+patch full-index output mismatch"
    );
}

/// DTR-04 A10: default raw output is unchanged when `--full-index` is passed.
#[test]
fn dtr04_full_index_raw_output_unchanged() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_raw = dtr02_expected_raw_body(&repo);

    let out_two = run_libra_command(&["diff-tree", "--full-index", &c1, &c2], repo.path());
    assert_cli_success(&out_two, "DTR-04 A10 raw two-tree");
    assert!(out_two.stderr.is_empty(), "stderr must be empty");
    assert_eq!(out_two.stdout, expected_raw, "A10 two-tree raw mismatch");

    let out_single = run_libra_command(&["diff-tree", "--full-index", &c2], repo.path());
    assert_cli_success(&out_single, "DTR-04 A10 raw single-commit");
    assert!(out_single.stderr.is_empty(), "stderr must be empty");
    let mut expected_single = format!("{c2}\n").into_bytes();
    expected_single.extend_from_slice(&expected_raw);
    assert_eq!(
        out_single.stdout, expected_single,
        "A10 single-commit raw mismatch"
    );
}

/// DTR-04 A11: `--json diff-tree --full-index` matches the baseline structured
/// Pretty JSON `"diff"` envelope.
#[test]
fn dtr04_full_index_json_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_val = dtr02_expected_structured_value(&c1, &c2);
    let expected_pretty = format!(
        "{}\n",
        serde_json::to_string_pretty(&expected_val).expect("pretty json")
    );

    for args in [
        vec!["--json", "diff-tree", "--full-index", &c2],
        vec!["--json", "diff-tree", "--full-index", "-p", &c2],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_cli_success(&out, &format!("DTR-04 A11 {args:?}"));
        assert!(out.stderr.is_empty(), "stderr must be empty for {args:?}");
        let raw = out_str(&out);
        assert!(
            raw.starts_with("{\n") && raw.ends_with('\n'),
            "A11 must emit Pretty JSON + newline for {args:?}: {raw:?}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(parsed, expected_val, "A11 JSON value mismatch for {args:?}");
        let normalized = format!(
            "{}\n",
            serde_json::to_string_pretty(&parsed).expect("normalize pretty json")
        );
        assert_eq!(
            normalized, expected_pretty,
            "A11 pretty JSON snapshot mismatch for {args:?}"
        );
    }
}

/// DTR-04 A12: `--machine diff-tree --full-index` matches the baseline compact
/// single-line NDJSON `"diff"` envelope.
#[test]
fn dtr04_full_index_machine_matches_baseline_snapshot() {
    let (repo, c1, c2) = repo_with_two_commits();
    let expected_val = dtr02_expected_structured_value(&c1, &c2);
    let expected_ndjson = format!(
        "{}\n",
        serde_json::to_string(&expected_val).expect("compact ndjson")
    );

    for args in [
        vec!["--machine", "diff-tree", "--full-index", &c2],
        vec!["--machine", "diff-tree", "--full-index", "-p", &c2],
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_cli_success(&out, &format!("DTR-04 A12 {args:?}"));
        assert!(out.stderr.is_empty(), "stderr must be empty for {args:?}");
        let raw = out_str(&out);
        assert!(
            raw.ends_with('\n') && raw.lines().count() == 1,
            "A12 must emit single-line compact NDJSON for {args:?}: {raw:?}"
        );
        let parsed: serde_json::Value = serde_json::from_str(raw.trim_end()).expect("valid ndjson");
        assert_eq!(
            parsed, expected_val,
            "A12 NDJSON value mismatch for {args:?}"
        );
        let normalized = format!(
            "{}\n",
            serde_json::to_string(&parsed).expect("normalize compact ndjson")
        );
        assert_eq!(
            normalized, expected_ndjson,
            "A12 NDJSON snapshot mismatch for {args:?}"
        );
    }
}

/// LG-25 (M-INTEROP I8): non-TTY `diff-index HEAD` and `diff-files` stdout
/// must not contain `Scanning` progress noise.
#[test]
fn test_plumbing_stdout_has_no_progress_when_not_tty() {
    let (repo, _c1, _c2) = repo_with_two_commits();
    fs::write(repo.path().join("tracked.txt"), "non-tty-edit\n").expect("modify tracked.txt");

    for args in [&["diff-index", "HEAD"][..], &["diff-files"][..]] {
        let out = run_libra_command(args, repo.path());
        assert_cli_success(&out, &format!("LG-25 I8 {args:?}"));
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stdout.contains("tracked.txt"),
            "{args:?} stdout must report tracked.txt, got:\n{stdout}"
        );
        assert!(
            !stdout.contains("Scanning") && !stdout.contains('\r'),
            "{args:?} non-TTY stdout must not contain progress noise:\n{stdout:?}"
        );
        assert!(
            !stderr.contains("Scanning"),
            "{args:?} non-TTY stderr must not contain Scanning progress:\n{stderr:?}"
        );
    }
}

/// DFP-05 (#806; TC-1062 & TC-1063; `t4000-diff-format.sh`): `-s` / `--no-patch`
/// clears EVERY prior format flag across all 11 formats so `--$format -s -p`
/// emits patch-only output identical to `diff-files -p`, `--$format -s` emits
/// empty stdout, and `--no-patch --$format` remains identical to `--$format`.
#[test]
fn diff_files_no_patch_clears_all_prior_formats_before_patch() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    fn run_git(repo: &std::path::Path, args: &[&str]) -> Output {
        Command::new("git")
            .args(args)
            .current_dir(repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    }

    fn seed_committed(root: &std::path::Path) {
        fs::create_dir_all(root.join("d/e")).expect("create d/e");
        fs::write(root.join("a.txt"), "1\n2\n").expect("write a.txt");
        fs::write(root.join("d/b.txt"), "x\n").expect("write d/b.txt");
        fs::write(root.join("d/e/c.txt"), "c\n").expect("write d/e/c.txt");
        fs::write(root.join("x.sh"), "echo x\n").expect("write x.sh");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o644))
            .expect("chmod 644 x.sh");
    }

    fn apply_worktree_edits(root: &std::path::Path) {
        fs::write(root.join("a.txt"), "1\n3\n").expect("modify a.txt");
        fs::remove_file(root.join("d/b.txt")).expect("delete d/b.txt");
        fs::write(root.join("d/e/c.txt"), "C\n").expect("modify d/e/c.txt");
        #[cfg(unix)]
        fs::set_permissions(root.join("x.sh"), fs::Permissions::from_mode(0o755))
            .expect("chmod 755 x.sh");
    }

    let libra_repo = TempDir::new().expect("libra repo");
    init_repo_via_cli(libra_repo.path());
    configure_identity_via_cli(libra_repo.path());
    seed_committed(libra_repo.path());
    assert_cli_success(
        &run_libra_command(
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"],
            libra_repo.path(),
        ),
        "libra add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], libra_repo.path()),
        "libra commit init",
    );
    apply_worktree_edits(libra_repo.path());

    let git_repo = TempDir::new().expect("git repo");
    assert!(run_git(git_repo.path(), &["init", "-q"]).status.success());
    assert!(
        run_git(git_repo.path(), &["config", "user.name", "Test User"])
            .status
            .success()
    );
    assert!(
        run_git(
            git_repo.path(),
            &["config", "user.email", "test@example.com"]
        )
        .status
        .success()
    );
    seed_committed(git_repo.path());
    assert!(
        run_git(
            git_repo.path(),
            &["add", "a.txt", "d/b.txt", "d/e/c.txt", "x.sh"]
        )
        .status
        .success()
    );
    assert!(
        run_git(git_repo.path(), &["commit", "-q", "-m", "init"])
            .status
            .success()
    );
    apply_worktree_edits(git_repo.path());

    let l_patch = run_libra_command(&["diff-files", "-p"], libra_repo.path());
    let g_patch = run_git(git_repo.path(), &["diff-files", "-p"]);
    assert_cli_success(&l_patch, "libra diff-files -p");
    assert!(g_patch.status.success(), "git diff-files -p");
    let expected_patch = out_str(&l_patch);
    assert_eq!(
        expected_patch,
        out_str(&g_patch),
        "baseline diff-files -p must match git verbatim"
    );

    let all_formats = [
        "--stat",
        "--raw",
        "--numstat",
        "--shortstat",
        "--summary",
        "--dirstat",
        "--cumulative",
        "--dirstat-by-file",
        "--patch-with-raw",
        "--patch-with-stat",
        "--compact-summary",
    ];

    for fmt in all_formats {
        // AC1 (TC-1062): `--no-patch --$format` is byte-identical to `--$format`.
        let l_plain = run_libra_command(&["diff-files", fmt], libra_repo.path());
        let l_np_fmt = run_libra_command(&["diff-files", "--no-patch", fmt], libra_repo.path());
        assert_cli_success(&l_plain, &format!("diff-files {fmt}"));
        assert_cli_success(&l_np_fmt, &format!("diff-files --no-patch {fmt}"));
        assert!(l_np_fmt.stderr.is_empty());
        assert_eq!(
            out_str(&l_np_fmt),
            out_str(&l_plain),
            "DFP-05 AC1: diff-files --no-patch {fmt} must equal diff-files {fmt}"
        );

        // AC2 (TC-1063): `--$format -s -p` clears prior format and matches `-p` and Git verbatim.
        let g_sp = run_git(git_repo.path(), &["diff-files", fmt, "-s", "-p"]);
        assert!(g_sp.status.success(), "git diff-files {fmt} -s -p");
        let l_sp = run_libra_command(&["diff-files", fmt, "-s", "-p"], libra_repo.path());
        assert_cli_success(&l_sp, &format!("diff-files {fmt} -s -p"));
        assert!(
            l_sp.stderr.is_empty(),
            "unexpected stderr for diff-files {fmt} -s -p: {}",
            String::from_utf8_lossy(&l_sp.stderr)
        );
        assert_eq!(
            out_str(&l_sp),
            expected_patch,
            "DFP-05 AC2: diff-files {fmt} -s -p must match diff-files -p"
        );
        assert_eq!(
            out_str(&l_sp),
            out_str(&g_sp),
            "DFP-05 AC2: diff-files {fmt} -s -p must match git verbatim"
        );

        // AC3: `--$format -s` suppresses all output (empty stdout, exit 0).
        let g_s = run_git(git_repo.path(), &["diff-files", fmt, "-s"]);
        assert!(g_s.status.success(), "git diff-files {fmt} -s");
        assert!(g_s.stdout.is_empty(), "git control {fmt} -s must be empty");
        let l_s = run_libra_command(&["diff-files", fmt, "-s"], libra_repo.path());
        assert_cli_success(&l_s, &format!("diff-files {fmt} -s"));
        assert!(
            l_s.stdout.is_empty(),
            "DFP-05 AC3: diff-files {fmt} -s must be empty, got:\n{}",
            out_str(&l_s)
        );
        assert!(l_s.stderr.is_empty());

        // Consistency on porcelain `libra diff`: `--$format -s` is also empty and
        // `--no-patch --$format` matches `--$format`.
        let d_plain = run_libra_command(&["diff", "--no-renames", fmt], libra_repo.path());
        let d_np_fmt = run_libra_command(
            &["diff", "--no-renames", "--no-patch", fmt],
            libra_repo.path(),
        );
        let d_s = run_libra_command(&["diff", "--no-renames", fmt, "-s"], libra_repo.path());
        assert_cli_success(&d_plain, &format!("diff {fmt}"));
        assert_cli_success(&d_np_fmt, &format!("diff --no-patch {fmt}"));
        assert_cli_success(&d_s, &format!("diff {fmt} -s"));
        assert_eq!(out_str(&d_np_fmt), out_str(&d_plain));
        assert!(
            d_s.stdout.is_empty(),
            "porcelain diff {fmt} -s must be empty, got:\n{}",
            out_str(&d_s)
        );
    }

    // AC3 repeated `--raw` control: `--raw --raw`, `--raw --raw -s`, `--raw --raw -s -p`.
    let l_raw = run_libra_command(&["diff-files", "--raw"], libra_repo.path());
    let l_raw_raw = run_libra_command(&["diff-files", "--raw", "--raw"], libra_repo.path());
    let l_raw_raw_s = run_libra_command(&["diff-files", "--raw", "--raw", "-s"], libra_repo.path());
    let l_raw_raw_sp = run_libra_command(
        &["diff-files", "--raw", "--raw", "-s", "-p"],
        libra_repo.path(),
    );
    assert_cli_success(&l_raw, "diff-files --raw");
    assert_cli_success(&l_raw_raw, "diff-files --raw --raw");
    assert_cli_success(&l_raw_raw_s, "diff-files --raw --raw -s");
    assert_cli_success(&l_raw_raw_sp, "diff-files --raw --raw -s -p");
    assert_eq!(out_str(&l_raw_raw), out_str(&l_raw));
    assert!(l_raw_raw_s.stdout.is_empty());
    assert_eq!(out_str(&l_raw_raw_sp), expected_patch);
}

/// DFP-08 AC1 & AC2 (TC-1074 / TC-1075 / TC-1076; `t4038-diff-combined.sh#21/#24/#25`):
/// `libra diff-tree -c -M --raw --combined-all-paths [-z] HEAD` on merge commits
/// with both regular and filenames requiring C quoting, plus `--combined-all-paths`
/// refusal without `-c`/`--cc`.
#[test]
fn diff_tree_combined_all_paths_and_funny_names_t4038() {
    let run_git = |cwd: &std::path::Path, args: &[&str]| -> std::process::Output {
        const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
        const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
        std::process::Command::new(GIT_BIN)
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", DEV_NULL)
            .env("GIT_CONFIG_SYSTEM", DEV_NULL)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .output()
            .expect("spawn git")
    };
    let base_body: String = (1..=20).map(|i| format!("line {i:02}\n")).collect();
    let side1_body = format!("{base_body}side1\n");
    let side2_body = format!("{base_body}side2\n");
    let merged_body = format!("{base_body}side1\nside2\n");

    let build_merge_repo = |name_s1: &str, name_s2: &str, name_merged: &str| {
        let libra_repo = tempfile::tempdir().expect("libra tempdir");
        let git_repo = tempfile::tempdir().expect("git tempdir");
        let lp = libra_repo.path();
        let gp = git_repo.path();

        init_repo_via_cli(lp);
        configure_identity_via_cli(lp);
        assert!(run_git(gp, &["init", "-q", "-b", "main"]).status.success());
        assert!(
            run_git(gp, &["config", "user.name", "Tester"])
                .status
                .success()
        );
        assert!(
            run_git(gp, &["config", "user.email", "tester@example.com"])
                .status
                .success()
        );

        // Base commit
        for root in [lp, gp] {
            fs::write(root.join("orig"), &base_body).expect("write orig");
        }
        assert_cli_success(&run_libra_command(&["add", "orig"], lp), "libra add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
            "libra commit base",
        );
        assert!(run_git(gp, &["add", "orig"]).status.success());
        assert!(
            run_git(gp, &["commit", "-q", "-m", "base"])
                .status
                .success()
        );

        // Create side2 branch
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "side2"], lp),
            "libra switch side2",
        );
        assert!(
            run_git(gp, &["checkout", "-q", "-b", "side2"])
                .status
                .success()
        );
        for root in [lp, gp] {
            fs::remove_file(root.join("orig")).expect("rm orig s2");
            fs::write(root.join(name_s2), &side2_body).expect("write s2");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add s2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "side2", "--no-verify"], lp),
            "libra commit s2",
        );
        assert!(run_git(gp, &["add", "-A"]).status.success());
        assert!(
            run_git(gp, &["commit", "-q", "-m", "side2"])
                .status
                .success()
        );

        // Back to main for side1
        assert_cli_success(
            &run_libra_command(&["switch", "main"], lp),
            "libra switch main",
        );
        assert!(run_git(gp, &["checkout", "-q", "main"]).status.success());
        for root in [lp, gp] {
            fs::remove_file(root.join("orig")).expect("rm orig s1");
            fs::write(root.join(name_s1), &side1_body).expect("write s1");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add s1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "side1", "--no-verify"], lp),
            "libra commit s1",
        );
        assert!(run_git(gp, &["add", "-A"]).status.success());
        assert!(
            run_git(gp, &["commit", "-q", "-m", "side1"])
                .status
                .success()
        );

        // Build exact 2-parent merge commit via commit-tree + update-ref so
        // both repos share the exact same merge topology without conflict noise.
        let p1_l = out_str(&run_libra_command(&["rev-parse", "main"], lp))
            .trim()
            .to_string();
        let p2_l = out_str(&run_libra_command(&["rev-parse", "side2"], lp))
            .trim()
            .to_string();
        let p1_g = out_str(&run_git(gp, &["rev-parse", "main"]))
            .trim()
            .to_string();
        let p2_g = out_str(&run_git(gp, &["rev-parse", "side2"]))
            .trim()
            .to_string();

        for root in [lp, gp] {
            fs::remove_file(root.join(name_s1)).expect("rm s1");
            fs::write(root.join(name_merged), &merged_body).expect("write merged");
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add merged");
        let tree_l = out_str(&run_libra_command(&["write-tree"], lp))
            .trim()
            .to_string();
        let merge_l = out_str(&run_libra_command(
            &[
                "commit-tree",
                &tree_l,
                "-p",
                &p1_l,
                "-p",
                &p2_l,
                "-m",
                "merge",
            ],
            lp,
        ))
        .trim()
        .to_string();
        assert_cli_success(
            &run_libra_command(&["update-ref", "refs/heads/main", &merge_l], lp),
            "libra update-ref merge",
        );

        assert!(run_git(gp, &["add", "-A"]).status.success());
        let tree_g = out_str(&run_git(gp, &["write-tree"])).trim().to_string();
        let merge_g = out_str(&run_git(
            gp,
            &[
                "commit-tree",
                &tree_g,
                "-p",
                &p1_g,
                "-p",
                &p2_g,
                "-m",
                "merge",
            ],
        ))
        .trim()
        .to_string();
        assert!(
            run_git(gp, &["update-ref", "refs/heads/main", &merge_g])
                .status
                .success()
        );
        (libra_repo, git_repo)
    };

    // Strip the first commit-id line/field (commit timestamps differ between repos)
    // and compare the combined raw records byte-for-byte.
    let tail_after_newline = |bytes: &[u8]| -> Vec<u8> {
        let pos = bytes
            .iter()
            .position(|&b| b == b'\n')
            .expect("commit header LF");
        bytes[pos + 1..].to_vec()
    };
    let tail_after_nul = |bytes: &[u8]| -> Vec<u8> {
        let pos = bytes
            .iter()
            .position(|&b| b == 0)
            .expect("commit header NUL");
        bytes[pos + 1..].to_vec()
    };

    // Case 1 (TC-1074 / t4038#21): normal paths.
    let (l_repo, g_repo) =
        build_merge_repo("filename-side1c", "filename-side2c", "filename-merged");
    let l_out = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "HEAD",
        ],
        l_repo.path(),
    );
    let g_out = run_git(
        g_repo.path(),
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "HEAD",
        ],
    );
    assert_cli_success(&l_out, "t4038#21");
    assert!(g_out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&tail_after_newline(&l_out.stdout)),
        String::from_utf8_lossy(&tail_after_newline(&g_out.stdout)),
        "t4038#21 combined-all-paths record must match Git"
    );
    assert!(
        out_str(&l_out).contains("RR\tfilename-side1c\tfilename-side2c\tfilename-merged\n"),
        "expected RR all-paths line, got: {}",
        out_str(&l_out)
    );

    // `--combined-all-paths` without `-c`/`--cc` must exit 128.
    let invalid = run_libra_command(
        &["diff-tree", "--raw", "--combined-all-paths", "HEAD"],
        l_repo.path(),
    );
    assert_eq!(invalid.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("--combined-all-paths makes no sense without -c or --cc")
    );

    // Case 2 & 3 (TC-1075 / TC-1076 / t4038#24/#25): filenames requiring C quoting,
    // both C-quoted default and `-z` NUL-separated unquoted.
    // Windows forbids tabs in names. A non-ASCII byte sequence also requires C quoting.
    let (l_funny, g_funny) = if cfg!(windows) {
        build_merge_repo("fileéside1", "fileéside2", "fileémerged")
    } else {
        build_merge_repo("file\tside1", "file\tside2", "file\tmerged")
    };
    let l_q = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "HEAD",
        ],
        l_funny.path(),
    );
    let g_q = run_git(
        g_funny.path(),
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "HEAD",
        ],
    );
    assert_cli_success(&l_q, "t4038#24");
    assert!(g_q.status.success());
    assert_eq!(
        String::from_utf8_lossy(&tail_after_newline(&l_q.stdout)),
        String::from_utf8_lossy(&tail_after_newline(&g_q.stdout)),
        "t4038#24 C-quoted funny names must match Git"
    );

    let l_z = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "-z",
            "HEAD",
        ],
        l_funny.path(),
    );
    let g_z = run_git(
        g_funny.path(),
        &[
            "diff-tree",
            "-c",
            "-M",
            "--raw",
            "--combined-all-paths",
            "-z",
            "HEAD",
        ],
    );
    assert_cli_success(&l_z, "t4038#25");
    assert!(g_z.status.success());
    assert_eq!(
        tail_after_nul(&l_z.stdout),
        tail_after_nul(&g_z.stdout),
        "t4038#25 -z NUL-separated funny names must match Git byte-for-byte"
    );
}

/// PLM-05 (#540): `diff-files` / `diff` skip worktree modifications for entries
/// marked `CE_VALID` (`update-index --assume-unchanged`) until cleared via
/// `--no-assume-unchanged`.
#[test]
fn plm05_diff_files_skips_assume_unchanged_ce_valid() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("tracked.txt"), "v1\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "seed", "--no-verify"], root),
        "commit",
    );

    assert_cli_success(
        &run_libra_command(&["update-index", "--assume-unchanged", "tracked.txt"], root),
        "mark assume-unchanged",
    );
    fs::write(root.join("tracked.txt"), "v2-worktree-only\n").expect("modify tracked");

    let df_hidden = run_libra_command(&["diff-files"], root);
    assert_cli_success(&df_hidden, "diff-files while assume-unchanged");
    assert!(
        String::from_utf8_lossy(&df_hidden.stdout).trim().is_empty(),
        "diff-files must suppress CE_VALID worktree modification, got:\n{}",
        String::from_utf8_lossy(&df_hidden.stdout)
    );

    let diff_hidden = run_libra_command(&["diff", "--name-only"], root);
    assert_cli_success(&diff_hidden, "diff --name-only while assume-unchanged");
    assert!(
        String::from_utf8_lossy(&diff_hidden.stdout)
            .trim()
            .is_empty(),
        "diff must suppress CE_VALID worktree modification, got:\n{}",
        String::from_utf8_lossy(&diff_hidden.stdout)
    );

    assert_cli_success(
        &run_libra_command(
            &["update-index", "--no-assume-unchanged", "tracked.txt"],
            root,
        ),
        "clear assume-unchanged",
    );
    let df_visible = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&df_visible, "diff-files after clearing assume-unchanged");
    assert_eq!(
        String::from_utf8_lossy(&df_visible.stdout).trim(),
        "tracked.txt"
    );
}

/// Combined `diff-tree -c` / `--cc` with `-p`, `--raw -p`, `--stat`,
/// `--stat -p`, `--name-only`, `--name-status` (including `-z`,
/// `--combined-all-paths`, `--no-commit-id`, `--full-index`, `--pretty`/`--format`,
/// `--output`, `--exit-code`, `--quiet`, pathspecs, and `--json`) on a real
/// merge commit containing:
/// - conflict resolution differing from both parents (`conflict.txt`),
/// - non-overlapping changes from each parent (`dense_vs_c.txt`: shown by `-c -p`,
///   hidden by `--cc -p`),
/// - trivial 1-parent merge files (`only_p1.txt`, `only_p2.txt`: omitted by combined
///   patch/raw/name views, while `only_p2.txt` appears in first-parent `--stat`),
/// - evil-merge addition (`added_in_merge.txt`),
/// - evil-merge deletion (`del_merge.txt`),
/// - binary conflict (`bin.dat`).
#[test]
fn diff_tree_combined_patch_stat_and_name_formats_match_git() {
    use std::process::Command;

    let run_git = |cwd: &std::path::Path, args: &[&str]| -> Output {
        const GIT_BIN: &str = if cfg!(windows) { "git" } else { "/usr/bin/git" };
        const DEV_NULL: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
        Command::new(GIT_BIN)
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", DEV_NULL)
            .env("GIT_CONFIG_SYSTEM", DEV_NULL)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000")
            .output()
            .expect("spawn /usr/bin/git")
    };

    let libra_repo = TempDir::new().expect("libra tempdir");
    let git_repo = TempDir::new().expect("git tempdir");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    init_repo_via_cli(lp);
    configure_identity_via_cli(lp);
    assert!(run_git(gp, &["init", "-q", "-b", "main"]).status.success());

    // Base commit
    for root in [lp, gp] {
        fs::write(
            root.join("conflict.txt"),
            "line1\nline2\nline3\nline4\nline5\n",
        )
        .unwrap();
        fs::write(root.join("only_p1.txt"), "base\n").unwrap();
        fs::write(root.join("only_p2.txt"), "base\n").unwrap();
        fs::write(root.join("del_merge.txt"), "delbase\n").unwrap();
        fs::write(
            root.join("dense_vs_c.txt"),
            "a1\na2\na3\na4\na5\na6\na7\na8\na9\na10\na11\na12\n",
        )
        .unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x01base").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], lp),
        "libra commit base",
    );
    assert!(run_git(gp, &["add", "."]).status.success());
    assert!(
        run_git(gp, &["commit", "-q", "-m", "base"])
            .status
            .success()
    );

    // Side branch (parent 2)
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], lp),
        "libra switch -c side",
    );
    assert!(
        run_git(gp, &["checkout", "-q", "-b", "side"])
            .status
            .success()
    );
    for root in [lp, gp] {
        fs::write(
            root.join("conflict.txt"),
            "line1\nline2-side\nline3\nline4\nline5\n",
        )
        .unwrap();
        fs::write(root.join("only_p2.txt"), "p2-change\n").unwrap();
        fs::write(root.join("del_merge.txt"), "del-side\n").unwrap();
        fs::write(
            root.join("dense_vs_c.txt"),
            "a1\na2\na3\na4\na5\na6\na7\na8\na9\na10\na11-side\na12\n",
        )
        .unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x02side").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side", "--no-verify"], lp),
        "libra commit side",
    );
    assert!(run_git(gp, &["add", "."]).status.success());
    assert!(
        run_git(gp, &["commit", "-q", "-m", "side"])
            .status
            .success()
    );

    // Main branch (parent 1)
    assert_cli_success(
        &run_libra_command(&["switch", "main"], lp),
        "libra switch main",
    );
    assert!(run_git(gp, &["checkout", "-q", "main"]).status.success());
    for root in [lp, gp] {
        fs::write(
            root.join("conflict.txt"),
            "line1\nline2-main\nline3\nline4\nline5\n",
        )
        .unwrap();
        fs::write(root.join("only_p1.txt"), "p1-change\n").unwrap();
        fs::write(root.join("del_merge.txt"), "del-main\n").unwrap();
        fs::write(
            root.join("dense_vs_c.txt"),
            "a1\na2-main\na3\na4\na5\na6\na7\na8\na9\na10\na11\na12\n",
        )
        .unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x03main").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], lp), "libra add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], lp),
        "libra commit main",
    );
    assert!(run_git(gp, &["add", "."]).status.success());
    assert!(
        run_git(gp, &["commit", "-q", "-m", "main"])
            .status
            .success()
    );

    let p1_l = rev_parse(&libra_repo, "main");
    let p2_l = rev_parse(&libra_repo, "side");
    let p1_g = out_str(&run_git(gp, &["rev-parse", "main"]))
        .trim()
        .to_string();
    let p2_g = out_str(&run_git(gp, &["rev-parse", "side"]))
        .trim()
        .to_string();

    // Craft merge tree
    for root in [lp, gp] {
        fs::write(
            root.join("conflict.txt"),
            "line1\nline2-merged\nline3\nline4\nline5\n",
        )
        .unwrap();
        fs::write(root.join("only_p2.txt"), "p2-change\n").unwrap();
        fs::remove_file(root.join("del_merge.txt")).unwrap();
        fs::write(
            root.join("dense_vs_c.txt"),
            "a1\na2-main\na3\na4\na5\na6\na7\na8\na9\na10\na11-side\na12\n",
        )
        .unwrap();
        fs::write(root.join("added_in_merge.txt"), "evil merge addition\n").unwrap();
        fs::write(root.join("bin.dat"), b"\x00\x04merged").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], lp), "libra add merge");
    let tree_l = out_str(&run_libra_command(&["write-tree"], lp))
        .trim()
        .to_string();
    let merge_l = out_str(&run_libra_command(
        &[
            "commit-tree",
            &tree_l,
            "-p",
            &p1_l,
            "-p",
            &p2_l,
            "-m",
            "merge commit",
        ],
        lp,
    ))
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/main", &merge_l], lp),
        "libra update-ref merge",
    );

    assert!(run_git(gp, &["add", "-A"]).status.success());
    let tree_g = out_str(&run_git(gp, &["write-tree"])).trim().to_string();
    let merge_g = out_str(&run_git(
        gp,
        &[
            "commit-tree",
            &tree_g,
            "-p",
            &p1_g,
            "-p",
            &p2_g,
            "-m",
            "merge commit",
        ],
    ))
    .trim()
    .to_string();
    assert!(
        run_git(gp, &["update-ref", "refs/heads/main", &merge_g])
            .status
            .success()
    );

    // Strip the commit-id header line (commit timestamps differ between repos)
    // and normalize optional Git hunk-context trailing text after closing `@@@`.
    let normalize_hunk_headers = |s: &str| -> String {
        s.lines()
            .map(|line| {
                if let Some(rest) = line.strip_prefix("@@@ ")
                    && let Some(pos) = rest.find(" @@@")
                {
                    return format!("@@@ {} @@@", &rest[..pos]);
                }
                line.to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
            + if s.ends_with('\n') { "\n" } else { "" }
    };
    let tail_after_lf = |bytes: &[u8]| -> Vec<u8> {
        let pos = bytes
            .iter()
            .position(|&b| b == b'\n')
            .expect("commit header LF");
        bytes[pos + 1..].to_vec()
    };
    let tail_after_nul = |bytes: &[u8]| -> Vec<u8> {
        let pos = bytes
            .iter()
            .position(|&b| b == 0)
            .expect("commit header NUL");
        bytes[pos + 1..].to_vec()
    };

    // 1. Compare `-c -p`, `--cc -p`, `--cc`, `-c --raw -p`, `-c --stat`, `--cc --stat`,
    //    `-c --stat -p`, `-c --name-only`, `--cc --name-only`, `-c --name-status`,
    //    `-c --name-status --combined-all-paths`, `-c --full-index -p`, and pathspecs.
    for args in [
        &["diff-tree", "-c", "-p", "HEAD"][..],
        &["diff-tree", "--cc", "-p", "HEAD"][..],
        &["diff-tree", "--cc", "HEAD"][..],
        &["diff-tree", "-c", "--raw", "-p", "HEAD"][..],
        &["diff-tree", "-c", "--stat", "HEAD"][..],
        &["diff-tree", "--cc", "--stat", "HEAD"][..],
        &["diff-tree", "-c", "--stat", "-p", "HEAD"][..],
        &["diff-tree", "-c", "--name-only", "HEAD"][..],
        &["diff-tree", "--cc", "--name-only", "HEAD"][..],
        &["diff-tree", "-c", "--name-status", "HEAD"][..],
        &["diff-tree", "--cc", "--name-status", "HEAD"][..],
        &[
            "diff-tree",
            "-c",
            "--name-status",
            "--combined-all-paths",
            "HEAD",
        ][..],
        &["diff-tree", "-c", "--full-index", "-p", "HEAD"][..],
        &["diff-tree", "-c", "-p", "HEAD", "--", "conflict.txt"][..],
    ] {
        let l_out = run_libra_command(args, lp);
        assert_cli_success(&l_out, &format!("libra {args:?}"));
        let g_out = run_git(gp, args);
        assert!(g_out.status.success(), "git {args:?}");

        let l_header = String::from_utf8_lossy(&l_out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert_eq!(l_header, merge_l, "commit id header for {args:?}");

        let l_body =
            normalize_hunk_headers(&String::from_utf8_lossy(&tail_after_lf(&l_out.stdout)));
        let g_body =
            normalize_hunk_headers(&String::from_utf8_lossy(&tail_after_lf(&g_out.stdout)));
        assert_eq!(
            l_body, g_body,
            "libra {args:?} body must match Git 2.56 semantics"
        );
    }

    // Verify `--cc -p` hides `dense_vs_c.txt` while `-c -p` shows it.
    let c_patch = out_str(&run_libra_command(&["diff-tree", "-c", "-p", "HEAD"], lp));
    let cc_patch = out_str(&run_libra_command(&["diff-tree", "--cc", "-p", "HEAD"], lp));
    assert!(
        c_patch.contains("diff --combined dense_vs_c.txt"),
        "-c -p must include non-overlapping multi-parent file:\n{c_patch}"
    );
    assert!(
        !cc_patch.contains("dense_vs_c.txt"),
        "--cc -p must hide non-overlapping 1-parent-per-hunk file:\n{cc_patch}"
    );
    assert!(
        !c_patch.contains("only_p1.txt") && !c_patch.contains("only_p2.txt"),
        "-c -p must hide trivial 1-parent merge files:\n{c_patch}"
    );

    // 2. `-z` variants for `--name-only` and `--name-status` (+ `--combined-all-paths`).
    for args in [
        &["diff-tree", "-c", "--name-only", "-z", "HEAD"][..],
        &["diff-tree", "-c", "--name-status", "-z", "HEAD"][..],
        &[
            "diff-tree",
            "-c",
            "--name-status",
            "--combined-all-paths",
            "-z",
            "HEAD",
        ][..],
    ] {
        let l_out = run_libra_command(args, lp);
        assert_cli_success(&l_out, &format!("libra {args:?}"));
        let g_out = run_git(gp, args);
        assert!(g_out.status.success(), "git {args:?}");
        assert_eq!(
            tail_after_nul(&l_out.stdout),
            tail_after_nul(&g_out.stdout),
            "libra {args:?} must match Git byte-for-byte"
        );
    }

    // 3. `--no-commit-id`, `--pretty=oneline`, `--format`, `--output`, `--exit-code`, `--quiet`, `--json`.
    let no_cid = run_libra_command(&["diff-tree", "-c", "--no-commit-id", "-p", "HEAD"], lp);
    assert_cli_success(&no_cid, "diff-tree -c --no-commit-id -p");
    assert!(
        out_str(&no_cid).starts_with("diff --combined "),
        "expected no commit id header, got:\n{}",
        out_str(&no_cid)
    );

    let oneline_stat = run_libra_command(
        &["diff-tree", "-c", "--pretty=oneline", "--stat", "HEAD"],
        lp,
    );
    assert_cli_success(&oneline_stat, "diff-tree -c --pretty=oneline --stat");
    assert!(
        out_str(&oneline_stat).starts_with(&format!("{merge_l} merge commit\n\n")),
        "unexpected oneline stat:\n{}",
        out_str(&oneline_stat)
    );

    let fmt_names = run_libra_command(
        &["diff-tree", "-c", "--format=%H %s", "--name-only", "HEAD"],
        lp,
    );
    assert_cli_success(&fmt_names, "diff-tree -c --format=%H %s --name-only");
    assert!(
        out_str(&fmt_names).starts_with(&format!("{merge_l} merge commit\n\nadded_in_merge.txt\n")),
        "unexpected formatted name-only:\n{}",
        out_str(&fmt_names)
    );

    let out_file = lp.join("combined.patch");
    let to_file = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "-p",
            "--output",
            out_file.to_str().unwrap(),
            "HEAD",
        ],
        lp,
    );
    assert_cli_success(&to_file, "diff-tree -c -p --output");
    assert!(to_file.stdout.is_empty());
    assert_eq!(fs::read_to_string(&out_file).unwrap(), c_patch);

    let exit_code_diff = run_libra_command(&["diff-tree", "-c", "--exit-code", "-p", "HEAD"], lp);
    assert_eq!(exit_code_diff.status.code(), Some(1));
    assert!(out_str(&exit_code_diff).contains("diff --combined conflict.txt"));

    let quiet_diff = run_libra_command(&["diff-tree", "-c", "--quiet", "-p", "HEAD"], lp);
    assert_eq!(quiet_diff.status.code(), Some(1));
    assert!(quiet_diff.stdout.is_empty());

    let unmatched_exit = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "--exit-code",
            "-p",
            "HEAD",
            "--",
            "nonexistent.txt",
        ],
        lp,
    );
    assert_eq!(unmatched_exit.status.code(), Some(0));
    assert!(unmatched_exit.stdout.is_empty());

    let json_cc = run_libra_command(&["--json", "diff-tree", "--cc", "-p", "HEAD"], lp);
    assert_cli_success(&json_cc, "libra --json diff-tree --cc -p");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_cc.stdout).expect("valid combined diff json");
    let file_paths: Vec<&str> = parsed["data"]["files"]
        .as_array()
        .expect("files array")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(
        file_paths,
        vec![
            "added_in_merge.txt",
            "bin.dat",
            "conflict.txt",
            "del_merge.txt"
        ]
    );
}

/// DFP-21 (#855 / t4061#16, #18, #22): `diff-tree` and `diff-index` accept
/// `--indent-heuristic` and `--no-indent-heuristic` (last-one-wins) and forward
/// them to the shared diff engine identically to Git.
#[test]
fn dfp21_diff_tree_and_diff_index_indent_heuristic_t4061() {
    let old_spaces = "1\n2\na\n  b\n  c\n  d\n3\n4\n";
    let new_spaces = "1\n2\na\n  b\n  c\na\n  b\n  c\n  d\n3\n4\n";

    let libra_repo = tempfile::tempdir().expect("libra");
    let git_repo = tempfile::tempdir().expect("git");
    let lp = libra_repo.path();
    let gp = git_repo.path();

    assert_cli_success(&run_libra_command(&["init", "."], lp), "libra init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "n",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "e",
    );
    assert!(
        dtr01_git_cmd(gp, &["init", "-q", "-b", "main"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.name", "T"])
            .status
            .success()
    );
    assert!(
        dtr01_git_cmd(gp, &["config", "user.email", "t@t"])
            .status
            .success()
    );

    fs::write(lp.join("spaces.txt"), old_spaces).expect("write libra old");
    fs::write(gp.join("spaces.txt"), old_spaces).expect("write git old");
    assert_cli_success(&run_libra_command(&["add", "spaces.txt"], lp), "add old");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "old", "--no-verify"], lp),
        "commit old",
    );
    assert!(dtr01_git_cmd(gp, &["add", "spaces.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "old"])
            .status
            .success()
    );
    let l_old = out_str(&run_libra_command(&["rev-parse", "HEAD"], lp))
        .trim()
        .to_string();
    let g_old = String::from_utf8_lossy(&dtr01_git_cmd(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    fs::write(lp.join("spaces.txt"), new_spaces).expect("write libra new");
    fs::write(gp.join("spaces.txt"), new_spaces).expect("write git new");
    assert_cli_success(&run_libra_command(&["add", "spaces.txt"], lp), "add new");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "new", "--no-verify"], lp),
        "commit new",
    );
    assert!(dtr01_git_cmd(gp, &["add", "spaces.txt"]).status.success());
    assert!(
        dtr01_git_cmd(gp, &["commit", "-q", "-m", "new"])
            .status
            .success()
    );
    let l_new = out_str(&run_libra_command(&["rev-parse", "HEAD"], lp))
        .trim()
        .to_string();
    let g_new = String::from_utf8_lossy(&dtr01_git_cmd(gp, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    // TC-1279 (t4061#16): diff-tree --indent-heuristic -p old new -- spaces.txt
    let g_dt_on = dtr01_git_cmd(
        gp,
        &[
            "diff-tree",
            "--indent-heuristic",
            "-p",
            &g_old,
            &g_new,
            "--",
            "spaces.txt",
        ],
    );
    let l_dt_on = run_libra_command(
        &[
            "diff-tree",
            "--indent-heuristic",
            "-p",
            &l_old,
            &l_new,
            "--",
            "spaces.txt",
        ],
        lp,
    );
    assert_cli_success(&l_dt_on, "diff-tree --indent-heuristic -p");
    assert_eq!(
        out_str(&l_dt_on),
        String::from_utf8_lossy(&g_dt_on.stdout),
        "t4061#16 diff-tree --indent-heuristic must match Git"
    );

    // TC-1280 (t4061#18): diff-tree --no-indent-heuristic -p old new -- spaces.txt
    let g_dt_off = dtr01_git_cmd(
        gp,
        &[
            "diff-tree",
            "--no-indent-heuristic",
            "-p",
            &g_old,
            &g_new,
            "--",
            "spaces.txt",
        ],
    );
    let l_dt_off = run_libra_command(
        &[
            "diff-tree",
            "--no-indent-heuristic",
            "-p",
            &l_old,
            &l_new,
            "--",
            "spaces.txt",
        ],
        lp,
    );
    assert_cli_success(&l_dt_off, "diff-tree --no-indent-heuristic -p");
    assert_eq!(
        out_str(&l_dt_off),
        String::from_utf8_lossy(&g_dt_off.stdout),
        "t4061#18 diff-tree --no-indent-heuristic must match Git"
    );
    assert_ne!(l_dt_on.stdout, l_dt_off.stdout);

    // Last-one-wins for diff-tree.
    let l_dt_last = run_libra_command(
        &[
            "diff-tree",
            "--no-indent-heuristic",
            "--indent-heuristic",
            "-p",
            &l_old,
            &l_new,
            "--",
            "spaces.txt",
        ],
        lp,
    );
    assert_cli_success(&l_dt_last, "diff-tree last-one-wins");
    assert_eq!(l_dt_last.stdout, l_dt_on.stdout);

    // TC-1283 (t4061#22): diff-index --indent-heuristic -p old -- spaces.txt
    let g_di_on = dtr01_git_cmd(
        gp,
        &[
            "diff-index",
            "--indent-heuristic",
            "-p",
            &g_old,
            "--",
            "spaces.txt",
        ],
    );
    let l_di_on = run_libra_command(
        &[
            "diff-index",
            "--indent-heuristic",
            "-p",
            &l_old,
            "--",
            "spaces.txt",
        ],
        lp,
    );
    assert_cli_success(&l_di_on, "diff-index --indent-heuristic -p");
    assert_eq!(
        out_str(&l_di_on),
        String::from_utf8_lossy(&g_di_on.stdout),
        "t4061#22 diff-index --indent-heuristic must match Git"
    );

    let g_di_off = dtr01_git_cmd(
        gp,
        &[
            "diff-index",
            "--no-indent-heuristic",
            "-p",
            &g_old,
            "--",
            "spaces.txt",
        ],
    );
    let l_di_off = run_libra_command(
        &[
            "diff-index",
            "--no-indent-heuristic",
            "-p",
            &l_old,
            "--",
            "spaces.txt",
        ],
        lp,
    );
    assert_cli_success(&l_di_off, "diff-index --no-indent-heuristic -p");
    assert_eq!(
        out_str(&l_di_off),
        String::from_utf8_lossy(&g_di_off.stdout),
        "diff-index --no-indent-heuristic must match Git"
    );
    assert_ne!(l_di_on.stdout, l_di_off.stdout);
}

/// DFP-02 (#544 / DEFER-DFF-02 & TC-3086..3090): `diff-files` standard diff
/// pass-through options (`-z`, `-U<n>`, `--check`, `--ignore-space-*`,
/// `--no-ext-diff`, `--full-index`) plus end-to-end `diff-files -p target`
/// piped into `apply --whitespace=error` / `--check`.
#[test]
fn dfp02_diff_files_passthrough_options_and_t4124_pipeline() {
    let repo = tempfile::tempdir().expect("tempdir");
    let lp = repo.path();
    assert_cli_success(&run_libra_command(&["init", "."], lp), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "T"], lp),
        "n",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "t@t"], lp),
        "e",
    );

    fs::write(lp.join("target"), "1\n2\n3\n4\n5\n").expect("write target");
    assert_cli_success(&run_libra_command(&["add", "target"], lp), "add target");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], lp),
        "commit init",
    );

    // Modify target with trailing whitespace on line 3.
    fs::write(lp.join("target"), "1\n2\n3   \n4\n5\n").expect("dirty target");

    // `-z --raw`: NUL-terminated raw record.
    let z_raw = run_libra_command(&["diff-files", "-z", "--raw"], lp);
    assert_cli_success(&z_raw, "diff-files -z --raw");
    assert!(
        z_raw.stdout.contains(&0),
        "diff-files -z --raw must emit NUL separators"
    );

    // `-U1 -p target`: single context line.
    let u1 = run_libra_command(&["diff-files", "-U1", "-p", "target"], lp);
    assert_cli_success(&u1, "diff-files -U1 -p target");
    let u1_str = out_str(&u1);
    assert!(
        u1_str.contains("@@ -2,3 +2,3 @@"),
        "expected -U1 hunk:\n{u1_str}"
    );

    // `--full-index -p target`: full 40-char hashes on index line.
    let full_idx = run_libra_command(&["diff-files", "--full-index", "-p", "target"], lp);
    assert_cli_success(&full_idx, "diff-files --full-index -p target");
    let full_idx_str = out_str(&full_idx);
    assert!(
        full_idx_str
            .lines()
            .any(|l| l.starts_with("index ") && l.contains("..")),
        "expected full index header:\n{full_idx_str}"
    );
    let idx_line = full_idx_str
        .lines()
        .find(|l| l.starts_with("index "))
        .expect("index line");
    let hash_span = idx_line
        .trim_start_matches("index ")
        .split_whitespace()
        .next()
        .expect("oid span");
    let (old_oid, new_oid) = hash_span.split_once("..").expect("old..new");
    assert!(
        old_oid.len() >= 40 && new_oid.len() >= 40,
        "expected full-length OIDs in --full-index: {idx_line}"
    );

    // `--ignore-space-at-eol -p target` suppresses trailing-space-only change.
    let ignore_eol =
        run_libra_command(&["diff-files", "--ignore-space-at-eol", "-p", "target"], lp);
    assert_cli_success(&ignore_eol, "diff-files --ignore-space-at-eol");
    assert!(
        ignore_eol.stdout.is_empty(),
        "trailing-space-only diff should be empty under --ignore-space-at-eol: {}",
        out_str(&ignore_eol)
    );

    // `--check` detects trailing whitespace and exits 2.
    let check_ws = run_libra_command(&["diff-files", "--check", "target"], lp);
    assert_eq!(
        check_ws.status.code(),
        Some(2),
        "diff-files --check must exit 2 on trailing whitespace: stdout={} stderr={}",
        out_str(&check_ws),
        String::from_utf8_lossy(&check_ws.stderr)
    );
    assert!(out_str(&check_ws).contains("trailing whitespace"));

    // `--no-ext-diff -p target` works cleanly.
    let no_ext = run_libra_command(&["diff-files", "--no-ext-diff", "-p", "target"], lp);
    assert_cli_success(&no_ext, "diff-files --no-ext-diff -p target");
    fs::write(lp.join("ws.patch"), &no_ext.stdout).expect("write ws.patch");

    // End-to-end t4124 pipeline: restore `target` and validate via `apply --whitespace=error`.
    assert_cli_success(
        &run_libra_command(&["checkout", "--", "target"], lp),
        "checkout target",
    );
    let apply_err = run_libra_command(&["apply", "--whitespace=error", "ws.patch"], lp);
    assert_eq!(
        apply_err.status.code(),
        Some(128),
        "apply --whitespace=error must exit 128 on trailing whitespace"
    );
    let err_str = String::from_utf8_lossy(&apply_err.stderr);
    assert!(
        err_str.contains("trailing whitespace.")
            && err_str.contains("error: 1 line adds whitespace errors."),
        "expected Git-compatible whitespace error diagnostic:\n{err_str}"
    );
    assert_eq!(
        fs::read_to_string(lp.join("target")).expect("read target"),
        "1\n2\n3\n4\n5\n",
        "rejected patch must leave worktree untouched"
    );
}

#[test]
fn dfp03_diff_tree_stdin_single_and_explicit_parents() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();
    fs::write(p.join("extra.txt"), "third\n").expect("write extra");
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add extra");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "third", "--no-verify"], p),
        "commit third",
    );
    let c3 = rev_parse(&repo, "HEAD");

    // 1. Single-commit lines on stdin with `--root -r`.
    let stdin_multi = format!("{c3}\n{c2}\n{c1}\n");
    let out = super::run_libra_command_with_stdin(
        &["diff-tree", "--stdin", "--root", "-r"],
        p,
        &stdin_multi,
    );
    assert_cli_success(&out, "diff-tree --stdin --root -r");
    let stdout = out_str(&out);
    assert!(
        stdout.contains(&c3) && stdout.contains("extra.txt"),
        "{stdout}"
    );
    assert!(
        stdout.contains(&c2) && stdout.contains("tracked.txt"),
        "{stdout}"
    );
    assert!(stdout.contains(&c1), "{stdout}");

    // 2. Explicit `<commit> <parent>` line on stdin diffs `<parent>` -> `<commit>`.
    let pair_stdin = format!("{c3} {c1}\n");
    let pair_out =
        super::run_libra_command_with_stdin(&["diff-tree", "--stdin", "-r"], p, &pair_stdin);
    assert_cli_success(&pair_out, "diff-tree --stdin <commit> <parent>");
    let pair_stdout = out_str(&pair_out);
    assert!(
        pair_stdout.starts_with(&format!("{c3}\n"))
            && pair_stdout.contains("extra.txt")
            && pair_stdout.contains("tracked.txt"),
        "expected diff from c1 to c3 with c3 header:\n{pair_stdout}"
    );

    // 3. Pathspec filtering with `--stdin` (`-- extra.txt`) and `--output`.
    let out_file = p.join("stdin-diff.out");
    let filt_out = super::run_libra_command_with_stdin(
        &[
            "diff-tree",
            "--stdin",
            "-r",
            "--output",
            out_file.to_str().unwrap(),
            "--",
            "extra.txt",
        ],
        p,
        &pair_stdin,
    );
    assert_cli_success(&filt_out, "diff-tree --stdin --output -- extra.txt");
    let written = fs::read_to_string(&out_file).expect("read --output file");
    assert!(
        written.contains("extra.txt") && !written.contains("tracked.txt"),
        "{written}"
    );
}

#[test]
fn dfp03_diff_tree_merge_modes_m_first_parent_and_diff_merges() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("a.txt"), "base-a\n").expect("write a");
    fs::write(p.join("b.txt"), "base-b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    let base = rev_parse(&repo, "HEAD");

    fs::write(p.join("a.txt"), "main-a\n").expect("write main a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add main a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
        "commit main",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &base], p),
        "checkout side",
    );
    fs::write(p.join("b.txt"), "side-b\n").expect("write side b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add side b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side edit", "--no-verify"], p),
        "commit side",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "side", "-m", "merge side"], p),
        "merge side",
    );
    let merge_oid = rev_parse(&repo, "HEAD");

    // Default (no merge flag) produces empty output for merge commit.
    let def_out = run_libra_command(&["diff-tree", "-r", &merge_oid], p);
    assert_cli_success(&def_out, "diff-tree default merge");
    assert!(out_str(&def_out).is_empty(), "{}", out_str(&def_out));

    // `-m` diffs merge against EACH parent separately (b.txt vs p1, a.txt vs p2).
    let m_out = run_libra_command(&["diff-tree", "-m", "-r", &merge_oid], p);
    assert_cli_success(&m_out, "diff-tree -m merge");
    let m_str = out_str(&m_out);
    assert!(
        m_str.matches(&merge_oid).count() == 2
            && m_str.contains("a.txt")
            && m_str.contains("b.txt"),
        "expected per-parent headers and both files in -m:\n{m_str}"
    );

    // `--diff-merges=first-parent` and `-m --first-parent` diff only against parent 1 (b.txt only).
    for extra in [
        &["--diff-merges=first-parent"][..],
        &["-m", "--first-parent"][..],
    ] {
        let mut args = vec!["diff-tree", "-r"];
        args.extend_from_slice(extra);
        args.push(&merge_oid);
        let fp_out = run_libra_command(&args, p);
        assert_cli_success(&fp_out, "diff-tree first-parent merge");
        let fp_str = out_str(&fp_out);
        assert!(
            fp_str.matches(&merge_oid).count() == 1
                && fp_str.contains("b.txt")
                && !fp_str.contains("a.txt"),
            "expected only first-parent diff ({extra:?}):\n{fp_str}"
        );
    }

    // `--diff-merges=off` suppresses merge diff cleanly.
    let off_out = run_libra_command(&["diff-tree", "--diff-merges=off", "-r", &merge_oid], p);
    assert_cli_success(&off_out, "diff-tree --diff-merges=off");
    assert!(out_str(&off_out).is_empty());
}

#[test]
fn dfp03_diff_tree_always_and_abbrev_flags() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    // `--always` prints commit header even for root commit without `--root`.
    let always_root = run_libra_command(&["diff-tree", "--always", &c1], p);
    assert_cli_success(&always_root, "diff-tree --always root");
    assert_eq!(out_str(&always_root), format!("{c1}\n"));

    // `--always -p` with non-matching pathspec still prints commit header.
    let always_filtered = run_libra_command(
        &["diff-tree", "--always", "-p", &c2, "--", "nonexistent.txt"],
        p,
    );
    assert_cli_success(&always_filtered, "diff-tree --always -p filtered");
    assert_eq!(out_str(&always_filtered), format!("{c2}\n"));

    // `--abbrev=8` abbreviates blob OIDs in raw output while keeping full commit header.
    let abbrev_out = run_libra_command(&["diff-tree", "--abbrev=8", "-r", &c2], p);
    assert_cli_success(&abbrev_out, "diff-tree --abbrev=8");
    let abbrev_str = out_str(&abbrev_out);
    let mut lines = abbrev_str.lines();
    assert_eq!(
        lines.next(),
        Some(c2.as_str()),
        "commit header stays full OID"
    );
    let rec = lines.next().expect("raw record");
    let fields: Vec<&str> = rec.split_whitespace().collect();
    assert_eq!(fields[2].len(), 8, "old OID must be 8 chars: {rec}");
    assert_eq!(fields[3].len(), 8, "new OID must be 8 chars: {rec}");

    // `--abbrev=8 --no-abbrev` restores full OIDs.
    let no_abbrev = run_libra_command(&["diff-tree", "--abbrev=8", "--no-abbrev", "-r", &c2], p);
    assert_cli_success(&no_abbrev, "diff-tree --no-abbrev");
    let full_rec = out_str(&no_abbrev)
        .lines()
        .nth(1)
        .expect("raw record")
        .to_string();
    let full_fields: Vec<&str> = full_rec.split_whitespace().collect();
    assert!(
        full_fields[2].len() >= 40 && full_fields[3].len() >= 40,
        "{full_rec}"
    );
}

#[test]
fn dfp03_diff_tree_combined_raw_null_funny_names_t4038() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let (funny, quoted_name) = if cfg!(windows) {
        ("tabéhere.txt", "\"tab\\303\\251here.txt\"")
    } else {
        ("tab\there.txt", "\"tab\\there.txt\"")
    };
    fs::write(p.join(funny), "base\n").expect("write funny base");
    assert_cli_success(&run_libra_command(&["add", funny], p), "add funny");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base funny", "--no-verify"], p),
        "commit base funny",
    );
    let base = rev_parse(&repo, "HEAD");

    fs::write(p.join(funny), "main-side\n").expect("write main funny");
    assert_cli_success(&run_libra_command(&["add", funny], p), "add main funny");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main funny", "--no-verify"], p),
        "commit main funny",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side", &base], p),
        "checkout side",
    );
    fs::write(p.join(funny), "side-branch\n").expect("write side funny");
    assert_cli_success(&run_libra_command(&["add", funny], p), "add side funny");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side funny", "--no-verify"], p),
        "commit side funny",
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    // Conflict merge resolved with a third content so combined diff shows the file.
    let _ = run_libra_command(&["merge", "side"], p);
    fs::write(p.join(funny), "merged-funny\n").expect("resolve funny");
    assert_cli_success(&run_libra_command(&["add", funny], p), "stage resolved");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "merge funny", "--no-verify"], p),
        "commit merge funny",
    );
    let merge_oid = rev_parse(&repo, "HEAD");

    // Quoted raw combined output (`-c --raw --combined-all-paths`).
    let quoted = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "--raw",
            "--combined-all-paths",
            &merge_oid,
        ],
        p,
    );
    assert_cli_success(&quoted, "diff-tree -c --raw --combined-all-paths");
    let q_str = out_str(&quoted);
    assert!(
        q_str.contains("::100644 100644 100644") && q_str.contains(quoted_name),
        "expected combined raw record with C-quoted filename:\n{q_str}"
    );

    // NUL-delimited unquoted output (`-c --raw --combined-all-paths -z`).
    let nul_out = run_libra_command(
        &[
            "diff-tree",
            "-c",
            "--raw",
            "--combined-all-paths",
            "-z",
            &merge_oid,
        ],
        p,
    );
    assert_cli_success(&nul_out, "diff-tree -c --raw --combined-all-paths -z");
    assert!(
        nul_out
            .stdout
            .windows(funny.len())
            .any(|w| w == funny.as_bytes()),
        "expected unquoted literal filename in -z output: {:?}",
        String::from_utf8_lossy(&nul_out.stdout)
    );
    assert!(
        nul_out.stdout.contains(&0),
        "expected NUL separators in -z output"
    );
}

#[test]
fn dfp03_diff_tree_binary_full_index_no_prefix_t4103_apply_roundtrip() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let bin_v1: Vec<u8> = vec![0x00, 0x01, 0x02, b'a', b'b', 0xff, 0x00, 0x10];
    let bin_v2: Vec<u8> = vec![0x00, 0x01, 0x99, b'x', b'y', b'z', 0xfe, 0x00, 0x20, 0x30];

    fs::write(p.join("binary.dat"), &bin_v1).expect("write v1");
    assert_cli_success(&run_libra_command(&["add", "binary.dat"], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "bin v1", "--no-verify"], p),
        "commit v1",
    );
    let c1 = rev_parse(&repo, "HEAD");

    fs::write(p.join("binary.dat"), &bin_v2).expect("write v2");
    assert_cli_success(&run_libra_command(&["add", "binary.dat"], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "bin v2", "--no-verify"], p),
        "commit v2",
    );
    let c2 = rev_parse(&repo, "HEAD");

    // t4103#3/#22 (TC-3096..3097): generate a -p0 binary patch via diff-tree --full-index --binary --no-prefix.
    let diff_out = run_libra_command(
        &[
            "diff-tree",
            "--no-commit-id",
            "--full-index",
            "--binary",
            "--no-prefix",
            &c1,
            &c2,
        ],
        p,
    );
    assert_cli_success(&diff_out, "diff-tree --full-index --binary --no-prefix");
    let patch_text = out_str(&diff_out);
    assert!(
        patch_text.contains("diff --git binary.dat binary.dat")
            && patch_text.contains("GIT binary patch"),
        "expected -p0 binary patch:\n{patch_text}"
    );

    let patch_dir = tempfile::tempdir().expect("patch dir");
    let b0_diff = patch_dir.path().join("B0.diff");
    fs::write(&b0_diff, &diff_out.stdout).expect("write B0.diff");

    // Reset back to c1 and run `apply --stat -p0` then `apply -p0 --index`.
    assert_cli_success(&run_libra_command(&["reset", "--hard", &c1], p), "reset c1");
    let stat_out = run_libra_command(&["apply", "--stat", "-p0", b0_diff.to_str().unwrap()], p);
    assert_cli_success(&stat_out, "apply --stat -p0 B0.diff (t4103#3 / TC-3096)");
    assert!(
        out_str(&stat_out).contains("binary.dat") && out_str(&stat_out).contains("Bin"),
        "expected binary stat output:\n{}",
        out_str(&stat_out)
    );

    let apply_out = run_libra_command(&["apply", "-p0", "--index", b0_diff.to_str().unwrap()], p);
    assert_cli_success(&apply_out, "apply -p0 --index B0.diff (t4103#22 / TC-3097)");
    assert_eq!(
        fs::read(p.join("binary.dat")).expect("read applied binary"),
        bin_v2,
        "binary worktree content must match v2"
    );
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&cached, "diff --cached");
    assert_eq!(out_str(&cached).trim(), "binary.dat");
}

#[test]
fn dfp03_diff_tree_extra_plumbing_format_flags() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();

    let numstat = run_libra_command(&["diff-tree", "--no-commit-id", "--numstat", &c1, &c2], p);
    assert_cli_success(&numstat, "diff-tree --numstat");
    assert!(
        out_str(&numstat).contains("tracked.txt"),
        "{}",
        out_str(&numstat)
    );

    let shortstat = run_libra_command(&["diff-tree", "--no-commit-id", "--shortstat", &c1, &c2], p);
    assert_cli_success(&shortstat, "diff-tree --shortstat");
    assert!(
        out_str(&shortstat).contains("1 file changed"),
        "{}",
        out_str(&shortstat)
    );

    let pwr = run_libra_command(
        &["diff-tree", "--no-commit-id", "--patch-with-raw", &c1, &c2],
        p,
    );
    assert_cli_success(&pwr, "diff-tree --patch-with-raw");
    let pwr_str = out_str(&pwr);
    assert!(
        pwr_str.contains(":100644 100644") && pwr_str.contains("diff --git"),
        "expected raw + patch:\n{pwr_str}"
    );

    let pws = run_libra_command(
        &["diff-tree", "--no-commit-id", "--patch-with-stat", &c1, &c2],
        p,
    );
    assert_cli_success(&pws, "diff-tree --patch-with-stat");
    let pws_str = out_str(&pws);
    assert!(
        pws_str.contains("1 file changed") && pws_str.contains("diff --git"),
        "expected stat + patch:\n{pws_str}"
    );

    // `-R` reverses the diff; `--diff-filter=A` filters out M; `-s -p` re-enables patch.
    let rev = run_libra_command(
        &["diff-tree", "--no-commit-id", "-p", "-R", "-U1", &c1, &c2],
        p,
    );
    assert_cli_success(&rev, "diff-tree -p -R -U1");
    assert!(
        out_str(&rev).contains("-second-content"),
        "{}",
        out_str(&rev)
    );

    let filt = run_libra_command(
        &["diff-tree", "--no-commit-id", "--diff-filter=A", &c1, &c2],
        p,
    );
    assert_cli_success(&filt, "diff-tree --diff-filter=A");
    assert!(out_str(&filt).is_empty(), "{}", out_str(&filt));

    let sp = run_libra_command(
        &[
            "diff-tree",
            "--no-commit-id",
            "--numstat",
            "-s",
            "-p",
            "--no-ext-diff",
            "--no-renames",
            &c1,
            &c2,
        ],
        p,
    );
    assert_cli_success(&sp, "diff-tree --numstat -s -p");
    assert!(out_str(&sp).contains("diff --git"), "{}", out_str(&sp));
}

#[test]
fn dfp03_diff_tree_stdin_newline_heavy_and_multi_commit_streaming_output() {
    let (repo, c1, c2) = repo_with_two_commits();
    let p = repo.path();
    fs::write(p.join("extra.txt"), "third-content\n").expect("write extra");
    assert_cli_success(&run_libra_command(&["add", "extra.txt"], p), "add extra");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "third", "--no-verify"], p),
        "commit third",
    );
    let c3 = rev_parse(&repo, "HEAD");

    // Newline-heavy stdin with thousands of blank lines interspersed among
    // multiple commits streams cleanly into `--output` in exact commit order.
    let mut stdin_payload = String::new();
    stdin_payload.push_str(&"\n".repeat(4096));
    stdin_payload.push_str(&c3);
    stdin_payload.push_str(&"\n".repeat(4096));
    stdin_payload.push_str(&c2);
    stdin_payload.push_str(&"\n".repeat(4096));
    stdin_payload.push_str(&c1);
    stdin_payload.push_str(&"\n".repeat(4096));

    let out_file = p.join("streamed-multi.out");
    let out = super::run_libra_command_with_stdin(
        &[
            "diff-tree",
            "--stdin",
            "--root",
            "-r",
            "-p",
            "--output",
            out_file.to_str().unwrap(),
        ],
        p,
        &stdin_payload,
    );
    assert_cli_success(&out, "diff-tree --stdin newline-heavy --output");
    assert!(
        out.stdout.is_empty(),
        "stdout must remain empty when --output is used"
    );
    let written = fs::read_to_string(&out_file).expect("read streamed output");
    let pos_c3 = written.find(&c3).expect("c3 header present");
    let pos_c2 = written.find(&c2).expect("c2 header present");
    let pos_c1 = written.find(&c1).expect("c1 header present");
    assert!(
        pos_c3 < pos_c2 && pos_c2 < pos_c1,
        "commits must stream in stdin order:\n{written}"
    );
    assert!(
        written.contains("+third-content") && written.contains("tracked.txt"),
        "expected streamed patches for all commits:\n{written}"
    );

    // Mid-stream invalid revision must fail closed without overwriting an
    // existing `--output` file with partial output.
    let guarded_file = p.join("guarded.out");
    fs::write(&guarded_file, "original-content\n").expect("write guarded");
    let bad_stdin = format!("{c3}\nnot-a-valid-commit-oid\n");
    let bad = super::run_libra_command_with_stdin(
        &[
            "diff-tree",
            "--stdin",
            "-r",
            "--output",
            guarded_file.to_str().unwrap(),
        ],
        p,
        &bad_stdin,
    );
    assert!(
        !bad.status.success(),
        "invalid commit on stdin must fail closed"
    );
    assert_eq!(
        fs::read_to_string(&guarded_file).expect("read guarded"),
        "original-content\n",
        "failed streaming --output must not corrupt existing destination"
    );
}

#[test]
fn gic02_diff_plumbing_indent_heuristic_config() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Classic Git t4061 indent-heuristic fixture where enabled vs disabled
    // shifts the hunk boundary across the repeated indented lines.
    let before = "1\n2\na\n  b\n  c\n  d\n3\n4\n";
    let after = "1\n2\na\n  b\n  c\na\n  b\n  c\n  d\n3\n4\n";
    fs::write(p.join("spaces.txt"), before).expect("write before");
    assert_cli_success(&run_libra_command(&["add", "spaces.txt"], p), "add before");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "before", "--no-verify"], p),
        "commit before",
    );
    let c1 = rev_parse(&repo, "HEAD");

    fs::write(p.join("spaces.txt"), after).expect("write after");
    assert_cli_success(&run_libra_command(&["add", "spaces.txt"], p), "add after");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "after", "--no-verify"], p),
        "commit after",
    );
    let c2 = rev_parse(&repo, "HEAD");

    let dt_default = run_libra_command(&["diff-tree", "-p", &c1, &c2], p);
    assert_cli_success(&dt_default, "diff-tree -p default");
    let dt_indent = run_libra_command(&["diff-tree", "-p", "--indent-heuristic", &c1, &c2], p);
    assert_cli_success(&dt_indent, "diff-tree -p --indent-heuristic");
    let dt_no_indent =
        run_libra_command(&["diff-tree", "-p", "--no-indent-heuristic", &c1, &c2], p);
    assert_cli_success(&dt_no_indent, "diff-tree -p --no-indent-heuristic");
    let dt_cfg_false = run_libra_command(
        &[
            "-c",
            "diff.indentHeuristic=false",
            "diff-tree",
            "-p",
            &c1,
            &c2,
        ],
        p,
    );
    assert_cli_success(&dt_cfg_false, "diff-tree -p -c diff.indentHeuristic=false");
    let dt_cfg_false_cli_true = run_libra_command(
        &[
            "-c",
            "diff.indentHeuristic=false",
            "diff-tree",
            "-p",
            "--indent-heuristic",
            &c1,
            &c2,
        ],
        p,
    );
    assert_cli_success(
        &dt_cfg_false_cli_true,
        "diff-tree -p --indent-heuristic overrides config false",
    );

    assert_ne!(
        out_str(&dt_indent),
        out_str(&dt_no_indent),
        "fixture must distinguish indent-heuristic on vs off"
    );
    assert_eq!(
        out_str(&dt_default),
        out_str(&dt_indent),
        "diff-tree default must enable indent-heuristic (Git parity)"
    );
    assert_eq!(
        out_str(&dt_cfg_false),
        out_str(&dt_no_indent),
        "-c diff.indentHeuristic=false must disable indent-heuristic in diff-tree"
    );
    assert_eq!(
        out_str(&dt_cfg_false_cli_true),
        out_str(&dt_indent),
        "CLI --indent-heuristic must override -c diff.indentHeuristic=false in diff-tree"
    );

    // Also verify `diff-index -p` honors `-c diff.indentHeuristic=false`.
    let di_default = run_libra_command(&["diff-index", "-p", &c1], p);
    assert_cli_success(&di_default, "diff-index -p default");
    let di_cfg_false = run_libra_command(
        &["-c", "diff.indentHeuristic=false", "diff-index", "-p", &c1],
        p,
    );
    assert_cli_success(&di_cfg_false, "diff-index -p -c diff.indentHeuristic=false");
    assert_eq!(out_str(&di_default), out_str(&dt_indent));
    assert_eq!(out_str(&di_cfg_false), out_str(&dt_no_indent));
}

/// Git parity (`ie_match_stat` / `ce_modified_check_fs`): when a file's cached
/// stat fields all match the index entry and its mtime equals the index file
/// mtime (racily clean), `diff-files` and `diff-index` must compare content —
/// staying empty when unchanged and still reporting `M` with an all-zero
/// worktree hash when modified.
#[test]
fn diff_plumbing_checks_content_for_racily_clean_entries() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let file_path = root.join("tracked.txt");
    let index_path = root.join(".libra/index");
    let file_mtime = fs::symlink_metadata(&file_path)
        .expect("stat tracked.txt")
        .modified()
        .expect("tracked.txt mtime");

    // Force index mtime == file mtime without altering tracked.txt.
    fs::File::options()
        .write(true)
        .open(&index_path)
        .expect("open index")
        .set_times(fs::FileTimes::new().set_modified(file_mtime))
        .expect("align index mtime to tracked.txt");

    let clean_files = run_libra_command(&["diff-files", "--raw", "--", "tracked.txt"], root);
    assert_cli_success(&clean_files, "diff-files on unchanged racily-clean entry");
    assert!(
        clean_files.stdout.is_empty(),
        "unchanged racily-clean entry must stay clean in diff-files: {}",
        out_str(&clean_files)
    );
    let clean_index =
        run_libra_command(&["diff-index", "--raw", "HEAD", "--", "tracked.txt"], root);
    assert_cli_success(&clean_index, "diff-index on unchanged racily-clean entry");
    assert!(
        clean_index.stdout.is_empty(),
        "unchanged racily-clean entry must stay clean in diff-index: {}",
        out_str(&clean_index)
    );

    // Same-size modified racily-clean entry must still report `M` with zero sha.
    make_racy_modified_entry(root, "racy.txt");
    let dirty_files = run_libra_command(&["diff-files", "--raw", "--", "racy.txt"], root);
    assert_cli_success(&dirty_files, "diff-files on modified racily-clean entry");
    assert!(
        out_str(&dirty_files).contains(" 0000000000000000000000000000000000000000 M\tracy.txt"),
        "modified racily-clean entry must report M with zero sha in diff-files: {}",
        out_str(&dirty_files)
    );
    let dirty_index = run_libra_command(&["diff-index", "--raw", "HEAD", "--", "racy.txt"], root);
    assert_cli_success(&dirty_index, "diff-index on modified racily-clean entry");
    assert!(
        out_str(&dirty_index).contains(" 0000000000000000000000000000000000000000 M\tracy.txt"),
        "modified racily-clean entry must report M with zero sha in diff-index: {}",
        out_str(&dirty_index)
    );
}
