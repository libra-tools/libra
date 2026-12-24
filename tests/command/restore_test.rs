//! Tests restore command paths for worktree and index targets along with pathspec handling.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
use libra::internal::{db::get_db_conn_instance, model::reference};
use libra::{
    internal::{branch::TRACES_BRANCH, head::Head},
    utils::test::ChangeDirGuard,
};
#[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
use sea_orm::{ActiveModelTrait, Set};

use super::*;

#[test]
fn test_restore_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["restore", "."], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_restore_source_head_unborn_returns_error_without_falling_back() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to write tracked file");

    let output = run_libra_command(&["restore", "--source", "HEAD", "tracked.txt"], repo.path());
    assert_eq!(output.status.code(), Some(128));

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("fatal: failed to resolve checkout source"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 128);

    let content = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read tracked file");
    assert_eq!(content, "modified\n");
}

#[test]
fn test_restore_missing_pathspec_returns_cli_invalid_target() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["restore", "missing.txt"], repo.path());
    assert_eq!(output.status.code(), Some(129));

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("fatal: pathspec 'missing.txt' did not match any files"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
}

#[test]
fn test_restore_staged_source_rejects_staged_new_path_without_mutation() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("candidate.txt"), "staged content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "candidate.txt"], p),
        "add staged-new candidate",
    );
    let before = run_libra_command(&["ls-files", "--stage"], p);
    assert_cli_success(&before, "index before rejected restore");

    for args in [
        &[
            "restore",
            "--staged",
            "--overlay",
            "--source=HEAD",
            "--",
            "candidate.txt",
        ][..],
        &[
            "restore",
            "--staged",
            "--worktree",
            "--overlay",
            "--source=HEAD",
            "--",
            "candidate.txt",
        ][..],
    ] {
        let output = run_libra_command(args, p);
        assert!(!output.status.success(), "{args:?} must fail");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("pathspec 'candidate.txt' did not match any files"),
            "unexpected stderr: {stderr}"
        );
        let after = run_libra_command(&["ls-files", "--stage"], p);
        assert_cli_success(&after, "index after rejected restore");
        assert_eq!(after.stdout, before.stdout);
        assert_eq!(
            std::fs::read_to_string(p.join("candidate.txt")).unwrap(),
            "staged content\n"
        );
    }

    let default = run_libra_command(
        &[
            "restore",
            "--staged",
            "--source=HEAD",
            "--",
            "candidate.txt",
        ],
        p,
    );
    assert_cli_success(&default, "default no-overlay staged restore");
    let after = run_libra_command(&["ls-files", "--stage"], p);
    assert_cli_success(&after, "index after default staged restore");
    assert!(!String::from_utf8_lossy(&after.stdout).contains("candidate.txt"));
    assert_eq!(
        std::fs::read_to_string(p.join("candidate.txt")).unwrap(),
        "staged content\n"
    );

    assert_cli_success(
        &run_libra_command(&["add", "--", "candidate.txt"], p),
        "re-add staged-new candidate",
    );
    let no_overlay = run_libra_command(
        &[
            "restore",
            "--staged",
            "--worktree",
            "--no-overlay",
            "--source=HEAD",
            "--",
            "candidate.txt",
        ],
        p,
    );
    assert_cli_success(&no_overlay, "explicit no-overlay staged+worktree restore");
    let after = run_libra_command(&["ls-files", "--stage"], p);
    assert_cli_success(&after, "index after explicit no-overlay restore");
    assert!(!String::from_utf8_lossy(&after.stdout).contains("candidate.txt"));
    assert!(!p.join("candidate.txt").exists());
}

#[test]
fn test_restore_pathspec_from_file_restores_listed_paths() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("a.txt"), "committed-a\n").unwrap();
    std::fs::write(p.join("b.txt"), "committed-b\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt", "b.txt"], p), "add a/b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add a/b", "--no-verify"], p),
        "commit a/b",
    );

    // Dirty both files, then list them in a pathspec file.
    std::fs::write(p.join("a.txt"), "dirty-a\n").unwrap();
    std::fs::write(p.join("b.txt"), "dirty-b\n").unwrap();
    std::fs::write(p.join("specs.txt"), "a.txt\nb.txt\n").unwrap();

    let output = run_libra_command(&["restore", "--pathspec-from-file", "specs.txt"], p);
    assert_cli_success(&output, "restore --pathspec-from-file");

    assert_eq!(
        std::fs::read_to_string(p.join("a.txt")).unwrap(),
        "committed-a\n",
        "a.txt should be restored from the pathspec file"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("b.txt")).unwrap(),
        "committed-b\n",
        "b.txt should be restored from the pathspec file"
    );
}

#[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
#[tokio::test]
#[serial(cwd)]
async fn test_restore_source_does_not_fall_back_from_unborn_branch_to_hash_prefix() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());

    let head_commit = Head::current_commit()
        .await
        .expect("expected committed repository");
    let branch_name = head_commit.to_string()[..7].to_string();

    let db = get_db_conn_instance().await;
    reference::ActiveModel {
        name: Set(Some(branch_name.clone())),
        kind: Set(reference::ConfigKind::Branch),
        commit: Set(None),
        remote: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .expect("failed to insert unborn branch row");

    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(
        &["restore", "--source", &branch_name, "tracked.txt"],
        repo.path(),
    );
    assert!(
        !output.status.success(),
        "restore unexpectedly succeeded: stdout={}, stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let content = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read tracked file");
    assert_eq!(
        content, "modified\n",
        "restore should not overwrite from hash fallback"
    );
}

// ── Positive paths: worktree / staged / JSON / confirmation ─────────────

#[test]
fn test_restore_worktree_overwrites_modification_with_committed_blob() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(&["restore", "tracked.txt"], repo.path());
    assert_cli_success(&output, "restore from index should succeed");

    let restored = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read restored file");
    assert_eq!(
        restored, "tracked\n",
        "worktree restore should reset content to the indexed blob"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Updated 1 path(s) from the index"),
        "expected confirmation message, got stdout: {stdout}"
    );
}

#[test]
fn restore_stat_snapshot_clean_combined_does_not_report_restored_paths() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let args = [
        "restore",
        "--source",
        "HEAD",
        "--staged",
        "--worktree",
        "tracked.txt",
    ];
    let output = run_libra_command(&args, root);
    assert_cli_success(&output, "restore clean path");
    assert!(
        output.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let output = run_libra_command(
        &[
            "--json",
            "restore",
            "--source",
            "HEAD",
            "--staged",
            "--worktree",
            "tracked.txt",
        ],
        root,
    );
    assert_cli_success(&output, "restore clean path as JSON");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(json["data"]["restored_files"], serde_json::json!([]));
}

#[test]
fn restore_stat_snapshot_matching_worktree_updates_different_index() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let original = fs::read(root.join("tracked.txt")).expect("HEAD bytes");
    fs::write(root.join("tracked.txt"), b"different staged version\n").expect("stage other bytes");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "stage other version",
    );
    fs::write(root.join("tracked.txt"), &original).expect("worktree already matches HEAD");
    let output = run_libra_command(
        &[
            "--json",
            "restore",
            "--source",
            "HEAD",
            "--staged",
            "--worktree",
            "tracked.txt",
        ],
        root,
    );
    assert_cli_success(&output, "restore only mismatched index");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("JSON output");
    assert_eq!(
        json["data"]["restored_files"],
        serde_json::json!(["tracked.txt"])
    );
    assert_eq!(
        fs::read(root.join("tracked.txt")).expect("preserved bytes"),
        original
    );
    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("index");
    let entry = index.get("tracked.txt", 0).expect("entry");
    assert_eq!(entry.size as usize, original.len());
    assert_eq!(entry.mtime.to_string() == "0:0", !cfg!(unix));
    assert!(!skip_worktree_set(root, "tracked.txt"));
    assert_eq!(libra_stdout(&["status", "--porcelain"], root), "");
}

#[test]
fn restore_stat_snapshot_combined_worktree_and_index_records_real_stat() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(
        root.join("tracked.txt"),
        "dirty content with a different length\n",
    )
    .expect("write dirty tracked file");
    mark_skip_worktree(root, "tracked.txt");

    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--source",
                "HEAD",
                "--staged",
                "--worktree",
                "tracked.txt",
            ],
            root,
        ),
        "restore worktree and index",
    );

    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("load index");
    let entry = index.get("tracked.txt", 0).expect("restored stage-0 entry");
    let metadata = fs::symlink_metadata(root.join("tracked.txt")).expect("worktree stat");
    assert_eq!(entry.size as u64, metadata.len());
    assert_eq!(entry.ctime.to_string() == "0:0", !cfg!(unix));
    assert_eq!(entry.mtime.to_string() == "0:0", !cfg!(unix));
    assert!(
        skip_worktree_set(root, "tracked.txt"),
        "skip-worktree flag is preserved"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!(entry.ino, metadata.ino() as u32);
        assert_eq!(entry.dev, metadata.dev() as u32);
    }

    assert_eq!(
        libra_stdout(&["status", "--porcelain"], root),
        "",
        "skip-worktree path remains hidden from status"
    );
}

#[test]
fn restore_stat_snapshot_ordinary_path_remains_clean_then_detects_edit() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("tracked.txt"), "dirty before restore\n").expect("dirty file");
    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--source",
                "HEAD",
                "--staged",
                "--worktree",
                "tracked.txt",
            ],
            root,
        ),
        "restore ordinary path",
    );
    assert!(!skip_worktree_set(root, "tracked.txt"));
    assert_eq!(libra_stdout(&["status", "--porcelain"], root), "");
    fs::write(root.join("tracked.txt"), "edited after restore\n").expect("edit file");
    assert_eq!(
        libra_stdout(&["status", "--porcelain"], root),
        " M tracked.txt\n"
    );
}

#[test]
fn restore_stat_snapshot_staged_only_keeps_worktree_edit_visible() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("tracked.txt"), "changed\n").expect("edit worktree file");

    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "tracked.txt"], root),
        "restore index only",
    );

    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("load index");
    assert!(index.get("tracked.txt", 0).is_some());
    let status = libra_stdout(&["status", "--porcelain"], root);
    assert!(
        status.lines().any(|line| line == " M tracked.txt"),
        "staged-only restore must keep an unstaged edit visible: {status:?}"
    );
}

#[test]
fn restore_stat_snapshot_lfs_uses_smudged_worktree_length() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let content = vec![b'x'; 32 * 1024];
    fs::write(
        root.join(".libra_attributes"),
        "*.bin filter=lfs diff=lfs merge=lfs -text\n",
    )
    .expect("write LFS attributes");
    fs::write(root.join("payload.bin"), &content).expect("write LFS payload");
    let (_, oid) = libra::utils::lfs::generate_pointer_file_result(root.join("payload.bin"))
        .expect("compute LFS object id");
    let lfs_object = root
        .join(".libra/lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::create_dir_all(lfs_object.parent().expect("LFS object parent"))
        .expect("create local LFS object directory");
    fs::write(lfs_object, &content).expect("cache local LFS object");
    assert_cli_success(
        &run_libra_command(&["add", "payload.bin"], root),
        "stage LFS payload",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add LFS payload", "--no-verify"], root),
        "commit LFS payload",
    );
    fs::write(root.join("payload.bin"), b"dirty\n").expect("dirty LFS worktree file");

    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--source",
                "HEAD",
                "--staged",
                "--worktree",
                "payload.bin",
            ],
            root,
        ),
        "restore LFS worktree and index",
    );

    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("load index");
    let entry = index.get("payload.bin", 0).expect("restored LFS entry");
    let metadata = fs::symlink_metadata(root.join("payload.bin")).expect("LFS stat");
    assert_eq!(metadata.len(), content.len() as u64);
    assert_eq!(u64::from(entry.size), metadata.len());
    assert_eq!(entry.mtime.to_string() == "0:0", !cfg!(unix));
    assert_eq!(
        fs::read(root.join("payload.bin")).expect("read smudged file"),
        content
    );
    drop(index);
    // A legitimate epoch mtime must invalidate stat trust without replacing
    // the smudged payload length with the pointer blob's decoded length.
    fs::File::options()
        .write(true)
        .open(root.join("payload.bin"))
        .expect("payload file")
        .set_times(fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH))
        .expect("epoch mtime");
    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--source",
                "HEAD",
                "--staged",
                "--worktree",
                "payload.bin",
            ],
            root,
        ),
        "restore matching LFS payload with untrusted timestamps",
    );
    let index = Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index"))
        .expect("reloaded index");
    let entry = index.get("payload.bin", 0).expect("LFS entry");
    assert_eq!(
        u64::from(entry.size),
        content.len() as u64,
        "smudging timestamps must retain actual payload size"
    );
    assert_eq!(entry.mtime.to_string(), "0:0");
}

#[cfg(unix)]
#[test]
fn restore_stat_snapshot_symlink_uses_link_metadata() {
    use std::os::unix::fs::{MetadataExt, symlink};

    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    symlink("first-target", root.join("tracked-link")).expect("create tracked symlink");
    assert_cli_success(
        &run_libra_command(&["add", "tracked-link"], root),
        "stage symlink",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add symlink", "--no-verify"], root),
        "commit symlink",
    );
    symlink(
        "dirty-target-with-other-length",
        root.join("replacement-link"),
    )
    .expect("create replacement symlink");
    fs::remove_file(root.join("tracked-link")).expect("remove tracked symlink");
    fs::rename(root.join("replacement-link"), root.join("tracked-link"))
        .expect("replace tracked symlink");

    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--source",
                "HEAD",
                "--staged",
                "--worktree",
                "tracked-link",
            ],
            root,
        ),
        "restore symlink worktree and index",
    );

    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("load index");
    let entry = index
        .get("tracked-link", 0)
        .expect("restored symlink entry");
    let metadata = fs::symlink_metadata(root.join("tracked-link")).expect("link metadata");
    assert!(metadata.file_type().is_symlink());
    assert_eq!(entry.mode, 0o120000);
    assert_eq!(entry.size as u64, metadata.len());
    assert_eq!(entry.ino, metadata.ino() as u32);
    assert_eq!(entry.dev, metadata.dev() as u32);
    assert_ne!(entry.ctime.to_string(), "0:0");
    assert_eq!(
        fs::read_link(root.join("tracked-link")).expect("read link"),
        std::path::Path::new("first-target")
    );
}

#[test]
fn test_restore_staged_resets_index_entry_to_head() {
    let repo = create_committed_repo_via_cli();

    std::fs::write(repo.path().join("tracked.txt"), "staged change\n")
        .expect("failed to update tracked file");
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add, "add should stage the tracked change");

    let restore = run_libra_command(&["restore", "--staged", "tracked.txt"], repo.path());
    assert_cli_success(&restore, "restore --staged should succeed");

    let stdout = String::from_utf8_lossy(&restore.stdout);
    assert!(
        stdout.contains("Updated 1 path(s) from HEAD"),
        "expected confirmation message naming HEAD source, got stdout: {stdout}"
    );

    let status = run_libra_command(&["status", "--json"], repo.path());
    assert_cli_success(&status, "status --json should succeed after staged restore");
    let report = parse_json_stdout(&status);
    let staged = report["data"]["staged"]
        .as_object()
        .expect("status data should expose staged");
    let staged_total = ["new", "modified", "deleted"]
        .iter()
        .map(|key| {
            staged
                .get(*key)
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0)
        })
        .sum::<usize>();
    assert_eq!(
        staged_total, 0,
        "after restore --staged, no staged entries should remain (got {staged:?})"
    );

    let worktree = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read worktree file");
    assert_eq!(
        worktree, "staged change\n",
        "restore --staged must not touch the worktree copy"
    );
}

#[test]
fn test_restore_json_envelope_reports_restored_files() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(&["restore", "--json", "tracked.txt"], repo.path());
    assert_cli_success(&output, "restore --json should succeed");

    let envelope = parse_json_stdout(&output);
    assert_eq!(envelope["ok"], Value::Bool(true));
    assert_eq!(envelope["command"], Value::String("restore".to_string()));

    let data = &envelope["data"];
    assert_eq!(data["worktree"], Value::Bool(true));
    assert_eq!(data["staged"], Value::Bool(false));
    assert!(
        data["source"].is_null(),
        "default restore (no --source) should leave source as null, got: {}",
        data["source"]
    );

    let restored = data["restored_files"]
        .as_array()
        .expect("restored_files should be an array");
    assert_eq!(
        restored.len(),
        1,
        "expected exactly one restored file, got: {restored:?}"
    );
    assert_eq!(
        restored[0],
        Value::String("tracked.txt".to_string()),
        "expected tracked.txt in restored_files"
    );

    let deleted = data["deleted_files"]
        .as_array()
        .expect("deleted_files should be an array");
    assert!(
        deleted.is_empty(),
        "no deletions expected, got: {deleted:?}"
    );

    let restored_content = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read restored file");
    assert_eq!(restored_content, "tracked\n");
}

#[test]
fn test_restore_quiet_suppresses_confirmation_but_still_restores() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(&["--quiet", "restore", "tracked.txt"], repo.path());
    assert_cli_success(&output, "quiet restore should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.is_empty(),
        "quiet mode should produce no stdout, got: {stdout}"
    );

    let restored = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read restored file");
    assert_eq!(
        restored, "tracked\n",
        "quiet mode must still perform the restore"
    );
}

// ── Locked-branch guard ─────────────────────────────────────────────────

#[test]
fn test_restore_source_refuses_locked_intent_branch() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(
        &["restore", "--source", "intent", "tracked.txt"],
        repo.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "locked-branch restore should exit 128 (fatal)"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("refusing to restore from locked branch 'intent'"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 128);

    let content = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read tracked file");
    assert_eq!(
        content, "modified\n",
        "locked-source guard must not modify the worktree"
    );
}

#[test]
fn test_restore_source_refuses_locked_branch_with_revision_suffix() {
    // is_locked_revision strips `~1` / `^` / `@{0}` so users cannot
    // end-run the guard with `traces~1` or similar.
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(
        &["restore", "--source", "traces~1", "tracked.txt"],
        repo.path(),
    );
    assert_eq!(
        output.status.code(),
        Some(128),
        "locked-branch restore with revision suffix should still exit 128"
    );

    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        human.contains("refusing to restore from locked branch 'traces~1'"),
        "unexpected stderr: {human}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[tokio::test]
#[serial(cwd)]
async fn test_restore_worktree_refuses_ai_managed_current_branch() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        Head::update_result(Head::Branch(TRACES_BRANCH.to_string()), None)
            .await
            .expect("point HEAD at traces");
    }
    std::fs::write(repo.path().join("tracked.txt"), "modified\n")
        .expect("failed to modify tracked file");

    let output = run_libra_command(&["restore", "tracked.txt"], repo.path());

    assert_eq!(output.status.code(), Some(128));
    let (human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        human.contains("refusing to restore worktree while on locked branch 'traces'"),
        "unexpected stderr: {human}"
    );
    let content = std::fs::read_to_string(repo.path().join("tracked.txt"))
        .expect("failed to read tracked file");
    assert_eq!(
        content, "modified\n",
        "locked-current-branch guard must not modify the worktree"
    );
}

#[test]
fn restore_no_progress_flag_is_accepted_noop() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "modified\n").unwrap();
    // `--no-progress` is accepted and a no-op: Libra's restore renders no
    // progress meter, so the restore proceeds and reverts the file.
    let out = run_libra_command(&["restore", "--no-progress", "tracked.txt"], p);
    assert_cli_success(&out, "restore --no-progress tracked.txt");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

#[test]
fn restore_no_overlay_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "modified\n").unwrap();
    // `--no-overlay` selects the default (non-overlay) mode explicitly; restore
    // proceeds normally. (Its real toggle counterpart `--overlay` — which
    // preserves source-absent tracked paths — is covered by the overlay tests
    // below.)
    let out = run_libra_command(&["restore", "--no-overlay", "tracked.txt"], p);
    assert_cli_success(&out, "restore --no-overlay tracked.txt");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

// ---------------------------------------------------------------------------
// Conflict-stage restore: --ours / --theirs / -2 / -3 / --ignore-unmerged and
// the unmerged guard. Each test builds a real merge conflict on `tracked.txt`
// so the index carries stage 1 (base) / 2 (ours = main) / 3 (theirs = feature).
// ---------------------------------------------------------------------------

fn commit_file_cli(repo: &std::path::Path, file: &str, content: &str, message: &str) {
    std::fs::write(repo.join(file), content).expect("write file");
    assert_cli_success(&run_libra_command(&["add", file], repo), "add file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], repo),
        "commit file",
    );
}

/// Build a repo with an unresolved merge conflict on `tracked.txt`:
/// stage 2 (ours) = "main change\n", stage 3 (theirs) = "feature change\n".
fn create_conflicted_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature",
    );
    commit_file_cli(path, "tracked.txt", "feature change\n", "feature change");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "checkout main",
    );
    commit_file_cli(path, "tracked.txt", "main change\n", "main change");
    // Conflicting merge leaves tracked.txt unmerged (index stages 1/2/3) and a
    // conflict-marked working tree. The non-zero exit is expected.
    let _ = run_libra_command(&["merge", "feature"], path);
    repo
}

fn create_two_path_conflicted_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    for file in ["a-first.txt", "z-blocked.txt"] {
        std::fs::write(path.join(file), "base\n").expect("write conflict base");
    }
    assert_cli_success(
        &run_libra_command(&["add", "a-first.txt", "z-blocked.txt"], path),
        "stage conflict bases",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "conflict bases", "--no-verify"], path),
        "commit conflict bases",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature",
    );
    for file in ["a-first.txt", "z-blocked.txt"] {
        std::fs::write(path.join(file), "feature change\n").expect("write feature change");
    }
    assert_cli_success(
        &run_libra_command(&["add", "a-first.txt", "z-blocked.txt"], path),
        "stage feature changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature changes", "--no-verify"], path),
        "commit feature changes",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "checkout main",
    );
    for file in ["a-first.txt", "z-blocked.txt"] {
        std::fs::write(path.join(file), "main change\n").expect("write main change");
    }
    assert_cli_success(
        &run_libra_command(&["add", "a-first.txt", "z-blocked.txt"], path),
        "stage main changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main changes", "--no-verify"], path),
        "commit main changes",
    );
    let merged = run_libra_command(&["merge", "feature"], path);
    assert!(!merged.status.success(), "merge must leave two conflicts");
    repo
}

/// Build a modify/delete conflict on `tracked.txt` by merging `feature` into
/// `main` (ours = main, theirs = feature). When `theirs_deletes` is true the
/// theirs side (feature) deletes the file and ours (main) modifies it, so the
/// merged index has stage 2 but NO stage 3; otherwise ours (main) deletes and
/// theirs modifies, so stage 2 is absent. Used to exercise the missing-stage
/// (delete-on-restore) behavior of `--ours`/`--theirs`.
fn create_modify_delete_conflict(theirs_deletes: bool) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], path),
        "create feature",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], path),
        "checkout feature",
    );
    if theirs_deletes {
        assert_cli_success(
            &run_libra_command(&["rm", "tracked.txt"], path),
            "rm on feature",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "feature deletes", "--no-verify"], path),
            "commit feature deletion",
        );
    } else {
        commit_file_cli(path, "tracked.txt", "feature change\n", "feature modifies");
    }
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], path),
        "checkout main",
    );
    if theirs_deletes {
        commit_file_cli(path, "tracked.txt", "main change\n", "main modifies");
    } else {
        assert_cli_success(
            &run_libra_command(&["rm", "tracked.txt"], path),
            "rm on main",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main deletes", "--no-verify"], path),
            "commit main deletion",
        );
    }
    // Modify/delete conflict: merge leaves one of stage 2/3 absent. Non-zero exit expected.
    let _ = run_libra_command(&["merge", "feature"], path);
    repo
}

#[test]
fn test_restore_ours_writes_stage2_blob() {
    let repo = create_conflicted_repo();
    let out = run_libra_command(&["restore", "--ours", "tracked.txt"], repo.path());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "main change\n",
    );
}

#[test]
fn test_restore_theirs_writes_stage3_blob() {
    let repo = create_conflicted_repo();
    let out = run_libra_command(&["restore", "--theirs", "tracked.txt"], repo.path());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "feature change\n",
    );
}

// Missing-stage (modify/delete) restore: the requested side deleted the file,
// so restoring it means removing it from the worktree in the default
// (no-overlay) mode, exactly like `git restore` (lore.md 1.2 Git-fidelity fix).

#[test]
fn test_restore_theirs_modify_delete_removes_worktree_file() {
    // theirs (feature) deleted tracked.txt → stage 3 absent.
    let repo = create_modify_delete_conflict(true);
    let out = run_libra_command(&["restore", "--theirs", "tracked.txt"], repo.path());
    assert!(
        out.status.success(),
        "restore --theirs on a modify/delete should succeed (exit 0); stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !repo.path().join("tracked.txt").exists(),
        "restoring the deleted side must remove the worktree file"
    );
}

#[test]
fn test_restore_theirs_modify_delete_removes_empty_worktree_directory() {
    let repo = create_modify_delete_conflict(true);
    let path = repo.path().join("tracked.txt");
    std::fs::remove_file(&path).expect("remove conflicted worktree file");
    std::fs::create_dir(&path).expect("materialize gitlink-like directory");

    let out = run_libra_command(&["restore", "--theirs", "tracked.txt"], repo.path());
    assert_cli_success(&out, "restore deleted conflict side over empty directory");
    assert!(
        !path.exists(),
        "restoring a deletion must remove an empty materialized directory"
    );
}

#[test]
fn test_restore_theirs_modify_delete_refuses_nonempty_worktree_directory() {
    let repo = create_modify_delete_conflict(true);
    let path = repo.path().join("tracked.txt");
    std::fs::remove_file(&path).expect("remove conflicted worktree file");
    std::fs::create_dir(&path).expect("materialize gitlink-like directory");
    std::fs::write(path.join("nested.txt"), "user data\n").expect("write nested user data");

    let out = run_libra_command(&["restore", "--theirs", "tracked.txt"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'tracked.txt'"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("nested.txt")).expect("nested data survives"),
        "user data\n"
    );
}

#[test]
fn test_restore_ours_delete_modify_removes_worktree_file() {
    // ours (main) deleted tracked.txt → stage 2 absent.
    let repo = create_modify_delete_conflict(false);
    let out = run_libra_command(&["restore", "--ours", "tracked.txt"], repo.path());
    assert!(
        out.status.success(),
        "restore --ours on a delete/modify should succeed (exit 0); stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !repo.path().join("tracked.txt").exists(),
        "restoring the deleted side must remove the worktree file"
    );
}

#[test]
fn test_restore_theirs_modify_delete_json_reports_deleted() {
    // The deletion is agent-facing: it must appear in deleted_files, not restored_files.
    let repo = create_modify_delete_conflict(true);
    let out = run_libra_command(
        &["--json", "restore", "--theirs", "tracked.txt"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    let deleted = json["data"]["deleted_files"]
        .as_array()
        .expect("deleted_files array");
    assert!(
        deleted.iter().any(|v| v.as_str() == Some("tracked.txt")),
        "deleted_files should list the removed path, got {json}"
    );
    assert!(
        json["data"]["restored_files"]
            .as_array()
            .is_some_and(|a| a.is_empty()),
        "a pure deletion must not report restored_files"
    );
}

#[test]
fn test_restore_overlay_missing_stage_errors() {
    // Overlay mode never removes paths, so a missing stage is an error (exit 128),
    // matching Git's overlay-mode `does not have their version`.
    let repo = create_modify_delete_conflict(true); // stage 3 absent
    let out = run_libra_command(
        &["restore", "--overlay", "--theirs", "tracked.txt"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "overlay mode must error on a missing stage; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("does not have"),
        "overlay error should mention the missing side, got: {stderr}"
    );
}

#[test]
fn test_restore_short_aliases_2_3() {
    let repo = create_conflicted_repo();
    assert_cli_success(
        &run_libra_command(&["restore", "-2", "tracked.txt"], repo.path()),
        "-2 restores ours",
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "main change\n",
    );
    assert_cli_success(
        &run_libra_command(&["restore", "-3", "tracked.txt"], repo.path()),
        "-3 restores theirs",
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "feature change\n",
    );
}

#[test]
fn test_restore_unmerged_path_blocks_with_exit_128() {
    let repo = create_conflicted_repo();
    let out = run_libra_command(&["--json", "restore", "tracked.txt"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("expected stderr JSON in --json mode");
    assert_eq!(report["error_code"], "LBR-CONFLICT-001");
    assert!(
        report["message"]
            .as_str()
            .unwrap_or_default()
            .contains("is unmerged"),
        "unexpected message: {}",
        report["message"]
    );
}

#[test]
fn test_restore_ignore_unmerged_skips_block() {
    let repo = create_conflicted_repo();
    let before = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    // The only matched path is unmerged; --ignore-unmerged skips it and the
    // command succeeds, leaving the conflicted working tree untouched.
    let out = run_libra_command(
        &[
            "restore",
            "--ignore-unmerged",
            "--source",
            "HEAD",
            "tracked.txt",
        ],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let after = std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap();
    assert_eq!(before, after, "unmerged file must be left untouched");
}

#[test]
fn test_restore_ignore_unmerged_exact_deleted_path_is_noop() {
    // Regression: when the only matched pathspec is an unmerged path whose
    // worktree file has been deleted, `--ignore-unmerged` must skip it cleanly
    // (a no-op) rather than failing the `PathspecNotMatched` precheck.
    let repo = create_conflicted_repo();
    std::fs::remove_file(repo.path().join("tracked.txt")).expect("delete conflicted file");
    // Both the canonical and the `./`-prefixed spelling must skip cleanly; the
    // skip decision reuses the pathspec matcher, so it is spelling-robust.
    for spelling in ["tracked.txt", "./tracked.txt"] {
        let out = run_libra_command(
            &["restore", "--ignore-unmerged", "--source", "HEAD", spelling],
            repo.path(),
        );
        assert!(
            out.status.success(),
            "exact unmerged pathspec {spelling:?} must skip cleanly, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The unmerged path was skipped, so it is NOT resurrected from HEAD.
        assert!(
            !repo.path().join("tracked.txt").exists(),
            "skipped unmerged path must not be restored ({spelling:?})",
        );
    }
}

#[test]
fn test_restore_ours_keeps_index_unmerged() {
    let repo = create_conflicted_repo();
    assert_cli_success(
        &run_libra_command(&["restore", "--ours", "tracked.txt"], repo.path()),
        "restore --ours",
    );
    // The index is intentionally left unmerged, so a plain restore still blocks.
    let out = run_libra_command(&["restore", "tracked.txt"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn test_restore_ours_staged_rejected_by_clap() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["restore", "--ours", "--staged", "tracked.txt"],
        repo.path(),
    );
    // libra remaps clap conflict errors to CliInvalidArguments (exit 129).
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn test_restore_conflict_flags_mutually_exclusive() {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    // libra remaps clap conflict errors to CliInvalidArguments (exit 129).
    assert_eq!(
        run_libra_command(&["restore", "--ours", "--theirs", "tracked.txt"], path)
            .status
            .code(),
        Some(129),
        "--ours conflicts with --theirs",
    );
    assert_eq!(
        run_libra_command(
            &["restore", "--ours", "--source", "HEAD", "tracked.txt"],
            path
        )
        .status
        .code(),
        Some(129),
        "--ours conflicts with --source",
    );
    assert_eq!(
        run_libra_command(
            &["restore", "--ignore-unmerged", "--ours", "tracked.txt"],
            path
        )
        .status
        .code(),
        Some(129),
        "--ignore-unmerged conflicts with --ours",
    );
}

// ---------------------------------------------------------------------------
// Overlay mode: `--overlay` only creates/updates source paths and never removes
// tracked paths absent from the source; the default (`--no-overlay`) removes
// them. The two form a last-one-wins toggle.
// ---------------------------------------------------------------------------

/// A repo whose HEAD has `extra.txt` but whose parent commit (`HEAD~1`) does
/// not, so restoring from `HEAD~1` makes `extra.txt` a path absent from source.
fn repo_with_extra_over_parent() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    commit_file_cli(repo.path(), "extra.txt", "extra\n", "add extra");
    repo
}

#[test]
fn test_restore_overlay_keeps_files_absent_from_source() {
    let repo = repo_with_extra_over_parent();
    let p = repo.path();
    assert!(p.join("extra.txt").exists());
    let out = run_libra_command(&["restore", "--overlay", "--source", "HEAD~1", "."], p);
    assert_cli_success(&out, "restore --overlay");
    assert!(
        p.join("extra.txt").exists(),
        "overlay mode must not remove a file absent from the source",
    );
}

#[test]
fn test_restore_default_removes_files_absent_from_source() {
    let repo = repo_with_extra_over_parent();
    let p = repo.path();
    assert!(p.join("extra.txt").exists());
    // Default (no-overlay): files absent from the source are removed.
    let out = run_libra_command(&["restore", "--source", "HEAD~1", "."], p);
    assert_cli_success(&out, "restore default (no-overlay)");
    assert!(
        !p.join("extra.txt").exists(),
        "default no-overlay must remove a file absent from the source",
    );
}

const TEST_GITLINK_OID: &str = "1111111111111111111111111111111111111111";

fn commit_gitlink(repo: &Path) {
    let spec = format!("160000,{TEST_GITLINK_OID},vendor/sub");
    assert_cli_success(
        &run_libra_command(&["update-index", "--cacheinfo", &spec], repo),
        "stage gitlink",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "-m",
                "add gitlink",
            ],
            repo,
        ),
        "commit gitlink",
    );
}

fn restore_index_and_worktree(repo: &Path, source: &str) -> std::process::Output {
    run_libra_command(
        &["restore", "--source", source, "--staged", "--worktree", "."],
        repo,
    )
}

#[test]
fn test_restore_removes_empty_materialized_gitlink_directory() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_gitlink(p);
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "vendor/sub"], p),
        "remove gitlink from index",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "-m",
                "remove gitlink",
            ],
            p,
        ),
        "commit gitlink removal",
    );

    assert_cli_success(
        &restore_index_and_worktree(p, "HEAD~1"),
        "restore gitlink commit",
    );
    assert!(p.join("vendor/sub").is_dir());

    let removed = restore_index_and_worktree(p, "HEAD");
    assert_cli_success(&removed, "restore commit without gitlink");
    assert!(
        !p.join("vendor/sub").exists(),
        "an empty materialized gitlink directory must be removed"
    );
}

#[test]
fn test_restore_replaces_empty_materialized_gitlink_with_blob() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_gitlink(p);

    std::fs::write(p.join("replacement-source.txt"), "replacement\n")
        .expect("write replacement source");
    let hashed = run_libra_command(&["hash-object", "-w", "replacement-source.txt"], p);
    assert_cli_success(&hashed, "hash replacement blob");
    let oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
    let spec = format!("100644,{oid},vendor/sub");
    assert_cli_success(
        &run_libra_command(&["update-index", "--cacheinfo", &spec], p),
        "replace gitlink index entry with blob",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "-m",
                "replace gitlink",
            ],
            p,
        ),
        "commit gitlink replacement",
    );

    assert_cli_success(
        &restore_index_and_worktree(p, "HEAD~1"),
        "restore gitlink commit",
    );
    assert!(p.join("vendor/sub").is_dir());

    let replaced = restore_index_and_worktree(p, "HEAD");
    assert_cli_success(&replaced, "restore blob replacing gitlink");
    assert_eq!(
        std::fs::read_to_string(p.join("vendor/sub")).expect("read replacement blob"),
        "replacement\n"
    );
}

#[test]
fn test_restore_refuses_nonempty_gitlink_before_mutating_other_paths() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_gitlink(p);
    std::fs::write(p.join("tracked.txt"), "next\n").expect("update tracked file");
    assert_cli_success(
        &run_libra_command(&["update-index", "--add", "tracked.txt"], p),
        "stage tracked update",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--remove", "vendor/sub"], p),
        "remove gitlink from index",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--no-gpg-sign",
                "--no-verify",
                "-m",
                "remove gitlink and update tracked file",
            ],
            p,
        ),
        "commit transition away from gitlink",
    );

    assert_cli_success(
        &restore_index_and_worktree(p, "HEAD~1"),
        "restore gitlink commit",
    );
    std::fs::write(p.join("vendor/sub/local.txt"), "nested user data\n")
        .expect("write nested gitlink content");
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).expect("read old tracked content"),
        "tracked\n"
    );

    let rejected = restore_index_and_worktree(p, "HEAD");
    assert_eq!(rejected.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'vendor/sub'"),
        "{stderr}"
    );
    assert!(p.join("vendor/sub/local.txt").exists());
    assert_eq!(
        std::fs::read_to_string(p.join("tracked.txt")).expect("read untouched tracked content"),
        "tracked\n",
        "preflight must reject before restoring an earlier path"
    );
}

#[test]
fn test_restore_overlay_no_overlay_toggle_last_wins() {
    // `--no-overlay --overlay` → overlay wins → keep.
    let repo = repo_with_extra_over_parent();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--no-overlay",
                "--overlay",
                "--source",
                "HEAD~1",
                ".",
            ],
            p,
        ),
        "toggle: overlay last",
    );
    assert!(
        p.join("extra.txt").exists(),
        "last --overlay wins → file kept",
    );

    // `--overlay --no-overlay` → no-overlay wins → delete.
    let repo = repo_with_extra_over_parent();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "restore",
                "--overlay",
                "--no-overlay",
                "--source",
                "HEAD~1",
                ".",
            ],
            p,
        ),
        "toggle: no-overlay last",
    );
    assert!(
        !p.join("extra.txt").exists(),
        "last --no-overlay wins → file removed",
    );
}

#[test]
fn test_restore_staged_overlay_keeps_index_entry_absent_from_source() {
    // Index overlay: `--staged --overlay` must not unstage/remove an index entry
    // that is absent from the source.
    let repo = repo_with_extra_over_parent();
    let p = repo.path();
    let out = run_libra_command(
        &[
            "restore",
            "--staged",
            "--overlay",
            "--source",
            "HEAD~1",
            ".",
        ],
        p,
    );
    assert_cli_success(&out, "restore --staged --overlay");
    // extra.txt is still tracked in the index (its blob is unchanged on disk).
    let status = run_libra_command(&["status", "--short"], p);
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(
        !s.contains("D  extra.txt") && !s.contains("D extra.txt"),
        "overlay --staged must not stage a deletion of extra.txt; status: {s}"
    );
}

#[test]
fn test_restore_overlay_recreates_source_path_missing_from_worktree() {
    // Overlay must still CREATE a source path that is missing from the worktree;
    // it only suppresses removal of paths absent from the source.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::remove_file(p.join("tracked.txt")).expect("delete tracked.txt from worktree");
    assert!(!p.join("tracked.txt").exists());
    let out = run_libra_command(&["restore", "--overlay", "tracked.txt"], p);
    assert_cli_success(&out, "restore --overlay recreate");
    assert!(
        p.join("tracked.txt").exists(),
        "overlay must recreate a source path missing from the worktree",
    );
}

#[test]
fn test_restore_staged_overlay_adds_source_path_missing_from_index() {
    // Overlay --staged must still ADD a source path that is missing from the
    // index (it only suppresses removal of index entries absent from source).
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    commit_file_cli(p, "extra.txt", "extra\n", "add extra"); // HEAD has extra.txt
    // Drop extra.txt from the index (keeps the worktree file).
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "extra.txt"], p),
        "rm --cached extra.txt",
    );
    let listed = String::from_utf8_lossy(&run_libra_command(&["ls-files"], p).stdout).to_string();
    assert!(
        !listed.contains("extra.txt"),
        "precondition: extra.txt should be untracked after rm --cached; ls-files: {listed}"
    );
    // Overlay staged restore from HEAD must re-add extra.txt to the index.
    let out = run_libra_command(
        &[
            "restore",
            "--staged",
            "--overlay",
            "--source",
            "HEAD",
            "extra.txt",
        ],
        p,
    );
    assert_cli_success(&out, "restore --staged --overlay add");
    let listed = String::from_utf8_lossy(&run_libra_command(&["ls-files"], p).stdout).to_string();
    assert!(
        listed.contains("extra.txt"),
        "overlay --staged must add a source path missing from the index; ls-files: {listed}"
    );
}

#[test]
fn test_restore_overlay_recreates_deleted_tracked_directory() {
    // A directory pathspec whose tracked files were all deleted from the
    // worktree must be recreated (the pathspec expands to its source files via
    // the discovery set, not a bare directory entry). Covers both overlay and
    // default modes.
    for overlay in [true, false] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        std::fs::create_dir(p.join("dir")).unwrap();
        std::fs::write(p.join("dir/a.txt"), "a\n").unwrap();
        std::fs::write(p.join("dir/b.txt"), "b\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "dir"], p), "add dir");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "add dir", "--no-verify"], p),
            "commit dir",
        );
        // Delete the whole tracked directory from the worktree.
        std::fs::remove_dir_all(p.join("dir")).unwrap();
        assert!(!p.join("dir").exists());

        let mut argv = vec!["restore"];
        if overlay {
            argv.push("--overlay");
        }
        argv.push("dir");
        let out = run_libra_command(&argv, p);
        assert_cli_success(&out, "restore deleted directory");
        assert_eq!(
            std::fs::read_to_string(p.join("dir/a.txt")).unwrap_or_default(),
            "a\n",
            "dir/a.txt must be recreated (overlay={overlay})",
        );
        assert_eq!(
            std::fs::read_to_string(p.join("dir/b.txt")).unwrap_or_default(),
            "b\n",
            "dir/b.txt must be recreated (overlay={overlay})",
        );
    }
}

#[test]
fn test_restore_merge_rewrites_conflict_markers() {
    // `restore --merge` rebuilds the conflict markers in the working tree from
    // the index stages (ours = stage 2, theirs = stage 3), leaving the index
    // unmerged. `--conflict=diff3` also emits the base block; an unsupported
    // style is a usage error.
    let repo = create_conflicted_repo();
    let p = repo.path();

    // Overwrite the worktree so --merge has something to regenerate.
    std::fs::write(p.join("tracked.txt"), "hand-edited\n").unwrap();

    let out = run_libra_command(&["restore", "--merge", "tracked.txt"], p);
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let content = std::fs::read_to_string(p.join("tracked.txt")).unwrap();
    assert!(
        content.contains("<<<<<<< ours")
            && content.contains("=======")
            && content.contains(">>>>>>> theirs"),
        "merge markers must be present:\n{content}"
    );
    assert!(
        content.contains("main change") && content.contains("feature change"),
        "both conflict sides must be present:\n{content}"
    );
    assert!(
        !content.contains("||||||| base"),
        "default merge style omits the base block:\n{content}"
    );

    // --conflict=diff3 includes the base block (and implies --merge). The index
    // is still unmerged after --merge, so this regenerates from the same stages.
    let out3 = run_libra_command(&["restore", "--conflict=diff3", "tracked.txt"], p);
    assert!(
        out3.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let content3 = std::fs::read_to_string(p.join("tracked.txt")).unwrap();
    assert!(
        content3.contains("||||||| base"),
        "diff3 style must include the base block:\n{content3}"
    );

    // Unsupported style → usage error (exit 129) carrying the stable CLI code.
    let bad = run_libra_command(&["restore", "--conflict=zdiff3", "tracked.txt"], p);
    assert_eq!(bad.status.code(), Some(129), "zdiff3 is unsupported");
    let (human, report) = parse_cli_error_stderr(&bad.stderr);
    assert_eq!(
        report.error_code, "LBR-CLI-002",
        "unsupported conflict style should carry the CLI-arguments stable code"
    );
    assert!(
        human.contains("unsupported conflict style"),
        "stderr should name the unsupported style: {human}"
    );
}

#[test]
fn test_restore_merge_replaces_empty_worktree_directory() {
    let repo = create_conflicted_repo();
    let path = repo.path().join("tracked.txt");
    std::fs::remove_file(&path).expect("remove conflict marker file");
    std::fs::create_dir(&path).expect("create empty materialized directory");

    let output = run_libra_command(&["restore", "--merge", "tracked.txt"], repo.path());
    assert_cli_success(&output, "restore --merge over empty directory");
    let content = std::fs::read_to_string(path).expect("read rebuilt markers");
    assert!(content.contains("<<<<<<< ours"), "{content}");
    assert!(content.contains(">>>>>>> theirs"), "{content}");
}

#[test]
fn test_restore_diff3_rejects_nonempty_directory_before_mutating_any_path() {
    let repo = create_two_path_conflicted_repo();
    let first = repo.path().join("a-first.txt");
    let blocked = repo.path().join("z-blocked.txt");
    std::fs::write(&first, "must remain untouched\n").expect("write first sentinel");
    std::fs::remove_file(&blocked).expect("remove second conflict marker file");
    std::fs::create_dir(&blocked).expect("create blocked directory");
    std::fs::write(blocked.join("nested.txt"), "nested user data\n")
        .expect("write nested user data");

    let output = run_libra_command(
        &[
            "restore",
            "--conflict=diff3",
            "a-first.txt",
            "z-blocked.txt",
        ],
        repo.path(),
    );
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'z-blocked.txt'"),
        "{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(first).expect("read untouched first path"),
        "must remain untouched\n"
    );
    assert_eq!(
        std::fs::read_to_string(blocked.join("nested.txt")).expect("read nested data"),
        "nested user data\n"
    );
}

/// FM-01 (plan issues/470, M-MAT T3/T5/T6): restore materializes the entry
/// mode, and a mode-only difference on an existing file is repaired rather
/// than silently kept.
#[cfg(unix)]
#[test]
fn test_restore_applies_entry_mode_matrix() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("failed to create repository root");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    let script = repo_path.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    std::fs::write(repo_path.join("plain.txt"), "plain\n").expect("write plain file");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh", "plain.txt"], repo_path),
        "stage files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modes", "--no-verify"], repo_path),
        "commit files",
    );

    // Fresh restore: removed files come back with the entry permissions.
    std::fs::remove_file(&script).expect("remove script");
    std::fs::remove_file(repo_path.join("plain.txt")).expect("remove plain file");
    assert_cli_success(
        &run_libra_command(&["restore", "run.sh", "plain.txt"], repo_path),
        "restore deleted files",
    );
    let script_mode = std::fs::symlink_metadata(&script)
        .expect("script metadata")
        .permissions()
        .mode()
        & 0o777;
    let plain_mode = std::fs::symlink_metadata(repo_path.join("plain.txt"))
        .expect("plain metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        script_mode, 0o755,
        "restored 100755 entry must be executable"
    );
    assert_eq!(
        plain_mode, 0o644,
        "restored 100644 entry must not be executable"
    );

    // Mode-only difference on an existing file: the execute bit is cleared.
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert_cli_success(
        &run_libra_command(&["restore", "run.sh"], repo_path),
        "restore over existing file",
    );
    let repaired_mode = std::fs::symlink_metadata(&script)
        .expect("script metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        repaired_mode, 0o755,
        "restoring a 100755 entry must set the execute bit even when content is current"
    );
}

/// FM-01 (M-MAT T10): the permission bits are derived at creation time, so the
/// process umask applies — `umask 077` yields 700/600, not 755/644.
#[cfg(unix)]
#[test]
fn test_restore_honors_process_umask_for_entry_modes() {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let repo = tempdir().expect("failed to create repository root");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    let script = repo_path.join("run.sh");
    std::fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod script");
    std::fs::write(repo_path.join("plain.txt"), "plain\n").expect("write plain file");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh", "plain.txt"], repo_path),
        "stage files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modes", "--no-verify"], repo_path),
        "commit files",
    );
    std::fs::remove_file(&script).expect("remove script");
    std::fs::remove_file(repo_path.join("plain.txt")).expect("remove plain file");

    let home = repo_path.join(".libra-test-home");
    std::fs::create_dir_all(home.join(".config")).expect("create isolated home");
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "umask 077; exec {} restore run.sh plain.txt",
            env!("CARGO_BIN_EXE_libra")
        ))
        .current_dir(repo_path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LIBRA_CONFIG_GLOBAL_DB", home.join(".libra/config.db"))
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra/system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
        .output()
        .expect("run libra under umask 077");
    assert!(
        output.status.success(),
        "restore under umask 077 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "100755 entry under umask 077 must be 700"
    );
    assert_eq!(
        std::fs::symlink_metadata(repo_path.join("plain.txt"))
            .expect("plain metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "100644 entry under umask 077 must be 600"
    );
}

/// WT-01 (M-GUARD G7, issues/476): issue-verified restore `--staged` / `-S -W` / `--source=HEAD`.
#[test]
fn test_restore_issue476_verified_surface_guard() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    std::fs::write(root.join("tracked.txt"), "staged\n").expect("stage");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "G7 add");
    let staged = run_libra_command(&["restore", "--staged", "tracked.txt"], root);
    assert_cli_success(&staged, "G7 --staged");
    assert!(
        String::from_utf8_lossy(&staged.stdout).contains("Updated 1 path(s) from HEAD"),
        "G7 --staged: {}",
        String::from_utf8_lossy(&staged.stdout)
    );
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).expect("worktree"),
        "staged\n",
        "G7 --staged leaves the worktree"
    );
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status, "G7 status after --staged");
    assert!(
        String::from_utf8_lossy(&status.stdout).contains(" M tracked.txt"),
        "G7 --staged leaves an unstaged edit: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    std::fs::write(root.join("tracked.txt"), "both\n").expect("both");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "G7 add both",
    );
    let both = run_libra_command(&["restore", "-S", "-W", "tracked.txt"], root);
    assert_cli_success(&both, "G7 -S -W");
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).expect("both worktree"),
        "tracked\n",
        "G7 -S -W restores the worktree"
    );
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "G7 -S -W leaves a clean tree: {}",
        String::from_utf8_lossy(&status.stdout)
    );

    std::fs::write(root.join("tracked.txt"), "source\n").expect("source dirty");
    let source = run_libra_command(&["restore", "--source=HEAD", "tracked.txt"], root);
    assert_cli_success(&source, "G7 --source=HEAD");
    assert_eq!(
        std::fs::read_to_string(root.join("tracked.txt")).expect("source worktree"),
        "tracked\n",
        "G7 --source=HEAD restores HEAD content"
    );
}

/// WT-07 / issue #476 M-ITA-WRITE W5: `restore --staged <path>` removes an
/// intent-to-add entry, leaving the worktree file untracked.
#[test]
fn test_restore_staged_removes_intent_to_add_entry() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    fs::write(root.join("new.txt"), "new\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );

    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "new.txt"], root),
        "restore --staged",
    );
    let files = libra_stdout(&["ls-files"], root);
    assert!(
        !files.contains("new.txt"),
        "restore must drop the entry: {files}"
    );
    let status = libra_stdout(&["status", "-s"], root);
    assert!(
        status.contains("?? new.txt"),
        "file is untracked again: {status}"
    );
}

// ── SP-02 / issue #641: restore index size is the decoded blob length ──

/// Deterministic, poorly compressible text so a full (non-delta) pack entry is
/// far larger than a delta against a neighbouring version.
fn restore_delta_fixture_lines() -> Vec<String> {
    let mut state: u64 = 0x5eed_0641;
    (0..600)
        .map(|index| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            format!(
                "line {index:04} {state:016x} {:016x}",
                state.rotate_left(17)
            )
        })
        .collect()
}

struct RestoreDeltaFixture {
    repo: tempfile::TempDir,
    /// `(commit id, blob id, blob bytes)` for every committed version of `big.txt`.
    versions: Vec<(String, String, Vec<u8>)>,
}

/// Commit four versions of `big.txt`, each one line away from the previous,
/// then repack everything so the older versions are stored as packed deltas.
fn create_restore_delta_fixture() -> RestoreDeltaFixture {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let mut lines = restore_delta_fixture_lines();
    let mut versions = Vec::new();
    for version in 0..4 {
        if version > 0 {
            lines.insert(version * 120, format!("inserted in version {version}"));
        }
        let content = format!("{}\n", lines.join("\n")).into_bytes();
        fs::write(root.join("big.txt"), &content).expect("write big.txt version");
        assert_cli_success(
            &run_libra_command(&["add", "big.txt"], root),
            "add big.txt version",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "-m", &format!("big v{version}"), "--no-verify"],
                root,
            ),
            "commit big.txt version",
        );
        let commit = libra_stdout(&["rev-parse", "HEAD"], root)
            .trim()
            .to_string();
        let blob = libra_stdout(&["hash-object", "big.txt"], root)
            .trim()
            .to_string();
        versions.push((commit, blob, content));
    }
    assert_cli_success(
        &run_libra_command(&["repack", "-a", "-d"], root),
        "repack -a -d",
    );
    RestoreDeltaFixture { repo, versions }
}

/// Blob ids that `verify-pack -v` reports with an in-pack size far below their
/// decoded size, i.e. objects that can only be stored as deltas.
fn delta_stored_blobs(repo: &Path) -> Vec<String> {
    let pack_dir = repo.join(".libra/objects/pack");
    let mut delta_blobs = Vec::new();
    for entry in fs::read_dir(&pack_dir).expect("read pack directory") {
        let path = entry.expect("read pack entry").path();
        if path.extension().is_none_or(|extension| extension != "idx") {
            continue;
        }
        let listing = libra_stdout(
            &["verify-pack", "-v", path.to_str().expect("UTF-8 idx path")],
            repo,
        );
        for line in listing.lines() {
            let fields: Vec<&str> = line.split_whitespace().collect();
            if let [oid, "blob", size, in_pack, ..] = fields.as_slice()
                && let (Ok(size), Ok(in_pack)) = (size.parse::<u64>(), in_pack.parse::<u64>())
                && size >= 4_096
                && in_pack * 8 < size
            {
                delta_blobs.push((*oid).to_string());
            }
        }
    }
    delta_blobs
}

#[test]
fn restore_delta_index_size_matches_decoded_length_for_packed_deltas() {
    let fixture = create_restore_delta_fixture();
    let root = fixture.repo.path();
    let delta_blobs = delta_stored_blobs(root);
    let delta_versions = fixture
        .versions
        .iter()
        .filter(|(_, blob, _)| delta_blobs.contains(blob))
        .count();
    assert!(
        delta_versions >= 2,
        "fixture must store at least two big.txt versions as packed deltas: {delta_blobs:?}"
    );

    for (commit, blob, content) in &fixture.versions {
        assert_cli_success(
            &run_libra_command(&["rm", "-f", "--cached", "big.txt"], root),
            "unstage big.txt",
        );
        assert!(index_entry_snapshot(root, "big.txt").is_none());
        assert_cli_success(
            &run_libra_command(
                &["restore", "--staged", "--source", commit, "big.txt"],
                root,
            ),
            "restore --staged --source <version> from unstaged",
        );
        let (_, hash, size, _, _) =
            index_entry_snapshot(root, "big.txt").expect("restored index entry");
        assert_eq!(&hash, blob, "restored entry must point at the source blob");
        assert_eq!(
            u64::from(size),
            content.len() as u64,
            "index size for {blob} must be the decoded blob length, not its load cost"
        );
    }

    // Also verify overwriting an already-tracked index entry across versions.
    for (commit, blob, content) in &fixture.versions {
        assert_cli_success(
            &run_libra_command(
                &["restore", "--staged", "--source", commit, "big.txt"],
                root,
            ),
            "restore --staged --source <version> overwriting tracked entry",
        );
        let (_, hash, size, _, _) =
            index_entry_snapshot(root, "big.txt").expect("updated index entry");
        assert_eq!(&hash, blob, "updated entry must point at the source blob");
        assert_eq!(
            u64::from(size),
            content.len() as u64,
            "updated index size for {blob} must be the decoded blob length"
        );
    }
}

#[test]
fn restore_delta_index_size_staged_only_does_not_copy_worktree_stat() {
    let fixture = create_restore_delta_fixture();
    let root = fixture.repo.path();
    let (_, head_blob, head_content) = fixture.versions.last().expect("HEAD version");

    fs::write(root.join("big.txt"), "worktree edit\n").expect("edit worktree copy");
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "big.txt"], root),
        "unstage big.txt",
    );
    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "big.txt"], root),
        "restore --staged",
    );

    use git_internal::{hash::HashKind, internal::index::Index};
    let index =
        Index::load_with_hash_kind(HashKind::Sha1, root.join(".libra/index")).expect("load index");
    let entry = index.get("big.txt", 0).expect("restored index entry");
    assert_eq!(&entry.hash.to_string(), head_blob);
    assert_eq!(u64::from(entry.size), head_content.len() as u64);
    assert_eq!(
        (entry.ctime.to_string(), entry.mtime.to_string(), entry.ino),
        ("0:0".to_string(), "0:0".to_string(), 0),
        "a staged-only restore must not borrow worktree stat data"
    );
    assert_eq!(
        fs::read(root.join("big.txt")).expect("read worktree"),
        b"worktree edit\n",
        "restore --staged must not touch the worktree copy"
    );

    let status = libra_stdout(&["status", "--porcelain"], root);
    assert!(
        status.lines().any(|line| line == " M big.txt"),
        "the worktree edit must stay visible as unstaged, not clean: {status:?}"
    );
}

#[test]
fn restore_delta_index_size_unreadable_object_keeps_read_error() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("fresh.txt"), "fresh content\n").expect("write fresh file");
    assert_cli_success(&run_libra_command(&["add", "fresh.txt"], root), "add fresh");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fresh", "--no-verify"], root),
        "commit fresh",
    );
    let blob = libra_stdout(&["hash-object", "fresh.txt"], root)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "fresh.txt"], root),
        "unstage fresh.txt",
    );
    let loose = loose_object_path(root, &blob);
    let bytes = fs::read(&loose).expect("read loose blob");
    fs::write(&loose, &bytes[..bytes.len() / 2]).expect("truncate loose blob");
    let output = run_libra_command(&["restore", "--staged", "fresh.txt"], root);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        index_entry_snapshot(root, "fresh.txt").is_none(),
        "a failed size lookup must not author a partial index entry"
    );
}

#[test]
fn restore_stat_snapshot_unreadable_source_keeps_read_error() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("fresh.txt"), "fresh content\n").expect("write fresh file");
    assert_cli_success(&run_libra_command(&["add", "fresh.txt"], root), "add fresh");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fresh", "--no-verify"], root),
        "commit fresh",
    );
    let blob = libra_stdout(&["hash-object", "fresh.txt"], root)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "fresh.txt"], root),
        "unstage fresh.txt",
    );
    assert_eq!(
        fs::read(root.join("fresh.txt")).expect("matching worktree file survives cached removal"),
        b"fresh content\n",
    );
    let loose = loose_object_path(root, &blob);
    let bytes = fs::read(&loose).expect("read loose blob");
    fs::write(&loose, &bytes[..bytes.len() / 2]).expect("truncate loose blob");
    let output = run_libra_command(&["restore", "--staged", "--worktree", "fresh.txt"], root);
    assert_eq!(output.status.code(), Some(128), "{output:?}");
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        index_entry_snapshot(root, "fresh.txt").is_none(),
        "a failed restore must not author a partial index entry"
    );
}

#[test]
fn restore_delta_index_size_matches_decoded_length_for_ofs_delta_pack() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let pack_dir = root.join(".libra/objects/pack");
    fs::create_dir_all(&pack_dir).expect("create pack directory");
    let pack = pack_dir.join("ofs-delta-sha1.pack");
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/packs/ofs-delta-sha1.pack");
    fs::copy(&fixture, &pack).expect("copy OFS_DELTA pack fixture");
    assert_cli_success(
        &run_libra_command(
            &["index-pack", pack.to_str().expect("UTF-8 pack path")],
            root,
        ),
        "index OFS_DELTA pack fixture",
    );

    // Commit bc41b62e… in `ofs-delta-sha1.pack` stores `f.txt` as OFS_DELTA
    // blob `1b59abc0…` (decoded length 10_400; reconstruction load cost > 20_800).
    let ofs_commit = "bc41b62edad92301f84fe19ec18a3ccc5f1eb147";
    let ofs_blob = "1b59abc09609574e73330d56815f04ebb4d9bd72";
    assert_cli_success(
        &run_libra_command(
            &["restore", "--staged", "--source", ofs_commit, "f.txt"],
            root,
        ),
        "restore --staged from OFS_DELTA commit",
    );
    let (_, hash, size, _, _) =
        index_entry_snapshot(root, "f.txt").expect("restored OFS_DELTA index entry");
    assert_eq!(hash, ofs_blob);
    assert_eq!(
        size, 10_400,
        "OFS_DELTA index size must be the decoded blob length, not peak_bytes"
    );
}

#[test]
fn restore_source_main_succeeds() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "modified\n").unwrap();
    let output = run_libra_command(&["restore", "--source", "main", "tracked.txt"], repo.path());
    assert_cli_success(&output, "restore --source main");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

fn setup_restore_patch_f01() -> (tempfile::TempDir, String, String, String) {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    configure_identity_via_cli(repo.path());

    let base_lines: Vec<String> = (1..=20).map(|i| format!("{i}\n")).collect();
    let base = base_lines.concat();
    std::fs::write(repo.path().join("a.txt"), &base).expect("write base a.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], repo.path()),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit base",
    );

    let mut modified_lines = base_lines.clone();
    modified_lines[2] = "X3\n".to_string();
    modified_lines[16] = "X17\n".to_string();
    let modified = modified_lines.concat();

    let mut partial_lines = base_lines;
    partial_lines[16] = "X17\n".to_string();
    let partial = partial_lines.concat();

    std::fs::write(repo.path().join("a.txt"), &modified).expect("write modified a.txt");
    (repo, base, modified, partial)
}

#[test]
fn restore_patch_mode() {
    // AC2, AC3, AC5: y on hunk 1, n on hunk 2 -> discards hunk 1, keeps hunk 2, prompt matches.
    let (repo, _base, _modified, partial) = setup_restore_patch_f01();
    let out =
        run_libra_command_with_stdin(&["restore", "-p", "--", "a.txt"], repo.path(), "y\nn\n");
    assert_cli_success(&out, "restore -p y/n");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let prompt_line = stdout
        .lines()
        .find(|line| line.contains("Discard this hunk from worktree"))
        .unwrap_or_else(|| panic!("expected Discard prompt in stdout:\n{stdout}"));
    assert!(
        prompt_line.contains("(1/2) Discard this hunk from worktree ["),
        "unexpected prompt line: {prompt_line}"
    );
    let after = std::fs::read_to_string(repo.path().join("a.txt")).expect("read a.txt");
    assert_eq!(
        after, partial,
        "hunk 1 discarded (line 3 = 3), hunk 2 kept (line 17 = X17)"
    );

    // AC4: q on hunk 1 leaves worktree and index completely untouched.
    let (repo_q, _base_q, modified_q, _partial_q) = setup_restore_patch_f01();
    let index_before = std::fs::read(repo_q.path().join(".libra/index")).expect("index before");
    let out_q =
        run_libra_command_with_stdin(&["restore", "-p", "--", "a.txt"], repo_q.path(), "q\n");
    assert_cli_success(&out_q, "restore -p q");
    assert_eq!(
        std::fs::read_to_string(repo_q.path().join("a.txt")).expect("read a.txt after q"),
        modified_q
    );
    assert_eq!(
        std::fs::read(repo_q.path().join(".libra/index")).expect("index after q"),
        index_before
    );

    // AC6: --staged updates index per hunk decisions (y, n).
    let (repo_s, _base_s, modified_s, partial_s) = setup_restore_patch_f01();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], repo_s.path()),
        "stage both hunks",
    );
    let out_s = run_libra_command_with_stdin(
        &["restore", "-p", "--staged", "--", "a.txt"],
        repo_s.path(),
        "y\nn\n",
    );
    assert_cli_success(&out_s, "restore -p --staged y/n");
    let expected_oid =
        git_internal::internal::object::blob::Blob::from_content_bytes(partial_s.into_bytes())
            .id
            .to_string();
    let ls = run_libra_command(&["ls-files", "--stage", "--", "a.txt"], repo_s.path());
    assert_cli_success(&ls, "ls-files --stage");
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    let actual_oid = ls_out
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("missing oid in ls-files output: {ls_out}"));
    assert_eq!(
        actual_oid, expected_oid,
        "index blob oid must match partial unstage"
    );
    assert_eq!(
        std::fs::read_to_string(repo_s.path().join("a.txt")).expect("worktree untouched"),
        modified_s,
        "--staged must not touch worktree"
    );
}

#[test]
fn restore_patch_rejects_pathspec_from_file() {
    let (repo, _base, modified, _partial) = setup_restore_patch_f01();
    let outside = tempdir().expect("outside tempdir");
    let list_file = outside.path().join("paths.txt");
    std::fs::write(&list_file, "a.txt\n").expect("write paths.txt");
    let index_before = std::fs::read(repo.path().join(".libra/index")).expect("index before");

    let flag = format!("--pathspec-from-file={}", list_file.display());
    let out = run_libra_command(&["restore", "-p", &flag], repo.path());
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-CLI-002"),
        "expected LBR-CLI-002 in stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("options '--pathspec-from-file' and '--patch' cannot be used together"),
        "expected Git conflict diagnostic in stderr:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("a.txt")).expect("worktree unchanged"),
        modified
    );
    assert_eq!(
        std::fs::read(repo.path().join(".libra/index")).expect("index unchanged"),
        index_before
    );
}

fn run_git_command_with_stdin_and_env(
    args: &[&str],
    cwd: &Path,
    stdin_data: &str,
    extra_env: &[(&str, &str)],
) -> std::process::Output {
    let mut cmd = std::process::Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd.env("GIT_CONFIG_NOSYSTEM", "1").env(
        "GIT_CONFIG_GLOBAL",
        if cfg!(windows) { "NUL" } else { "/dev/null" },
    );
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().expect("spawn git");
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(stdin_data.as_bytes())
            .expect("write git stdin");
    }
    child.wait_with_output().expect("wait git")
}

fn setup_restore_patch_f23_controls(use_git: bool) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    if use_git {
        let init =
            run_git_command_with_stdin_and_env(&["init", "-b", "main"], repo.path(), "", &[]);
        assert!(init.status.success(), "git init failed: {init:?}");
        for (k, v) in [
            ("user.name", "Test User"),
            ("user.email", "test@example.com"),
        ] {
            let cfg = run_git_command_with_stdin_and_env(&["config", k, v], repo.path(), "", &[]);
            assert!(cfg.status.success(), "git config {k} failed");
        }
    } else {
        init_repo_via_cli(repo.path());
        configure_identity_via_cli(repo.path());
    }

    let base_a: String = (1..=20).map(|i| format!("{i}\n")).collect();
    let base_s: String = (1..=10).map(|i| format!("{i}\n")).collect();
    std::fs::write(repo.path().join("a.txt"), &base_a).expect("write a.txt");
    std::fs::write(repo.path().join("b.txt"), "b\n").expect("write b.txt");
    std::fs::write(repo.path().join("s.txt"), &base_s).expect("write s.txt");

    if use_git {
        assert!(
            run_git_command_with_stdin_and_env(
                &["add", "a.txt", "b.txt", "s.txt"],
                repo.path(),
                "",
                &[]
            )
            .status
            .success()
        );
        assert!(
            run_git_command_with_stdin_and_env(&["commit", "-m", "base"], repo.path(), "", &[])
                .status
                .success()
        );
    } else {
        assert_cli_success(
            &run_libra_command(&["add", "a.txt", "b.txt", "s.txt"], repo.path()),
            "add f23 base",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
            "commit f23 base",
        );
    }

    let mut mod_a: Vec<String> = (1..=20).map(|i| format!("{i}\n")).collect();
    mod_a[2] = "X3\n".to_string();
    mod_a[16] = "X17\n".to_string();
    std::fs::write(repo.path().join("a.txt"), mod_a.concat()).expect("modify a.txt");
    std::fs::write(repo.path().join("b.txt"), "B\n").expect("modify b.txt");

    let mut mod_s: Vec<String> = (1..=10).map(|i| format!("{i}\n")).collect();
    mod_s[2] = "S3\n".to_string();
    mod_s[4] = "S5\n".to_string();
    std::fs::write(repo.path().join("s.txt"), mod_s.concat()).expect("modify s.txt");

    repo
}

#[test]
fn restore_patch_controls() {
    // AC1: answer `a` on a.txt hunk 1, then `n` on b.txt -> discards all hunks of a.txt, keeps b.txt.
    {
        let libra_repo = setup_restore_patch_f23_controls(false);
        let git_repo = setup_restore_patch_f23_controls(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--", "a.txt", "b.txt"],
            libra_repo.path(),
            "a\nn\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "a.txt", "b.txt"],
            git_repo.path(),
            "a\nn\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p a/n");
        assert!(g_out.status.success(), "git restore -p a/n: {g_out:?}");
        assert_eq!(
            std::fs::read(libra_repo.path().join("a.txt")).unwrap(),
            std::fs::read(git_repo.path().join("a.txt")).unwrap(),
            "AC1 a.txt must match Git"
        );
        assert_eq!(
            std::fs::read(libra_repo.path().join("b.txt")).unwrap(),
            std::fs::read(git_repo.path().join("b.txt")).unwrap(),
            "AC1 b.txt must match Git"
        );
        assert_eq!(
            std::fs::read_to_string(libra_repo.path().join("b.txt")).unwrap(),
            "B\n"
        );
    }

    // AC2: answer `d` on a.txt hunk 1, then `y` on b.txt -> keeps all hunks of a.txt, restores b.txt.
    {
        let libra_repo = setup_restore_patch_f23_controls(false);
        let git_repo = setup_restore_patch_f23_controls(true);
        let a_before = std::fs::read(libra_repo.path().join("a.txt")).unwrap();
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--", "a.txt", "b.txt"],
            libra_repo.path(),
            "d\ny\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "a.txt", "b.txt"],
            git_repo.path(),
            "d\ny\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p d/y");
        assert!(g_out.status.success(), "git restore -p d/y: {g_out:?}");
        assert_eq!(
            std::fs::read(libra_repo.path().join("a.txt")).unwrap(),
            a_before,
            "AC2 a.txt must remain unchanged"
        );
        assert_eq!(
            std::fs::read(libra_repo.path().join("a.txt")).unwrap(),
            std::fs::read(git_repo.path().join("a.txt")).unwrap(),
            "AC2 a.txt must match Git"
        );
        assert_eq!(
            std::fs::read(libra_repo.path().join("b.txt")).unwrap(),
            std::fs::read(git_repo.path().join("b.txt")).unwrap(),
            "AC2 b.txt must match Git"
        );
        assert_eq!(
            std::fs::read_to_string(libra_repo.path().join("b.txt")).unwrap(),
            "b\n"
        );
    }

    // AC3: `s` splits hunk on s.txt; `s\ny\nn\n` restores line 3 and keeps line 5.
    {
        let libra_repo = setup_restore_patch_f23_controls(false);
        let git_repo = setup_restore_patch_f23_controls(true);
        let git_control = setup_restore_patch_f23_controls(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--", "s.txt"],
            libra_repo.path(),
            "s\ny\nn\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "s.txt"],
            git_repo.path(),
            "s\ny\nn\n",
            &[],
        );
        let g_ctrl = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "s.txt"],
            git_control.path(),
            "y\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p s/y/n");
        assert!(g_out.status.success(), "git restore -p s/y/n: {g_out:?}");
        assert!(g_ctrl.status.success());
        let libra_s = std::fs::read(libra_repo.path().join("s.txt")).unwrap();
        let git_s = std::fs::read(git_repo.path().join("s.txt")).unwrap();
        let ctrl_s = std::fs::read(git_control.path().join("s.txt")).unwrap();
        assert_eq!(libra_s, git_s, "AC3 split result must match Git");
        assert_ne!(git_s, ctrl_s, "AC3 control: full y must differ from s/y/n");
    }

    // AC4: `e` opens GIT_EDITOR and applies edited hunk.
    {
        let ed_dir = tempdir().expect("editor tempdir");
        #[cfg(not(windows))]
        let editor = {
            let ed_script = ed_dir.path().join("ed.sh");
            std::fs::write(
            &ed_script,
            "#!/bin/sh\nawk '{ if ($0==\"+X3\") print \" X3\"; else print }' \"$1\" > \"$1.t\" && mv \"$1.t\" \"$1\"\n",
        )
        .expect("write ed.sh");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&ed_script).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&ed_script, perms).unwrap();
            }
            ed_script.to_str().expect("utf8 ed path").to_owned()
        };
        #[cfg(windows)]
        let editor = {
            let script = ed_dir.path().join("edit.ps1");
            std::fs::write(
                &script,
                r#"$path = $args[0]
$patch = [IO.File]::ReadAllText($path)
$edited = $patch -creplace '(?m)^\+X3(?=\r?$)', ' X3'
if ($patch -ceq $edited) { exit 1 }
[IO.File]::WriteAllText($path, $edited)"#,
            )
            .expect("write patch editor");
            format!(
                r#"pwsh -NoProfile -NonInteractive -File "{}""#,
                script.to_string_lossy().replace('\\', "/")
            )
        };
        let ed_str = editor.as_str();

        let libra_repo = setup_restore_patch_f23_controls(false);
        let git_repo = setup_restore_patch_f23_controls(true);
        let git_control = setup_restore_patch_f23_controls(true);

        let l_out = run_libra_command_with_stdin_and_env(
            &["restore", "-p", "--", "a.txt"],
            libra_repo.path(),
            "e\nn\n",
            &[("GIT_EDITOR", ed_str)],
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "a.txt"],
            git_repo.path(),
            "e\nn\n",
            &[("GIT_EDITOR", ed_str)],
        );
        let g_ctrl = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--", "a.txt"],
            git_control.path(),
            "y\nn\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p e/n");
        assert!(g_out.status.success(), "git restore -p e/n: {g_out:?}");
        assert!(g_ctrl.status.success());
        let libra_a = std::fs::read(libra_repo.path().join("a.txt")).unwrap();
        let git_a = std::fs::read(git_repo.path().join("a.txt")).unwrap();
        let ctrl_a = std::fs::read(git_control.path().join("a.txt")).unwrap();
        assert_eq!(libra_a, git_a, "AC4 edited hunk result must match Git");
        assert_ne!(git_a, ctrl_a, "AC4 control: y/n must differ from e/n");
    }
}

fn setup_restore_patch_f23_source(use_git: bool) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    if use_git {
        let init =
            run_git_command_with_stdin_and_env(&["init", "-b", "main"], repo.path(), "", &[]);
        assert!(init.status.success(), "git init failed: {init:?}");
        for (k, v) in [
            ("user.name", "Test User"),
            ("user.email", "test@example.com"),
        ] {
            let cfg = run_git_command_with_stdin_and_env(&["config", k, v], repo.path(), "", &[]);
            assert!(cfg.status.success());
        }
    } else {
        init_repo_via_cli(repo.path());
        configure_identity_via_cli(repo.path());
    }

    std::fs::create_dir_all(repo.path().join("dir")).expect("mkdir dir");
    std::fs::write(repo.path().join("c.txt"), "v1\n").expect("c1 c.txt");
    std::fs::write(repo.path().join("dir/x.txt"), "x1\n").expect("c1 dir/x.txt");
    std::fs::write(repo.path().join("top.txt"), "t1\n").expect("c1 top.txt");
    if use_git {
        assert!(
            run_git_command_with_stdin_and_env(&["add", "."], repo.path(), "", &[])
                .status
                .success()
        );
        assert!(
            run_git_command_with_stdin_and_env(&["commit", "-m", "c1"], repo.path(), "", &[])
                .status
                .success()
        );
        // Branch `side` from C1 with C3 modifying c.txt to s3\n
        assert!(
            run_git_command_with_stdin_and_env(&["checkout", "-b", "side"], repo.path(), "", &[])
                .status
                .success()
        );
        std::fs::write(repo.path().join("c.txt"), "s3\n").expect("c3 c.txt");
        assert!(
            run_git_command_with_stdin_and_env(&["add", "c.txt"], repo.path(), "", &[])
                .status
                .success()
        );
        assert!(
            run_git_command_with_stdin_and_env(&["commit", "-m", "c3"], repo.path(), "", &[])
                .status
                .success()
        );
        assert!(
            run_git_command_with_stdin_and_env(&["checkout", "main"], repo.path(), "", &[])
                .status
                .success()
        );
        // Commit C2 on main
        std::fs::write(repo.path().join("c.txt"), "v2\n").expect("c2 c.txt");
        std::fs::write(repo.path().join("dir/x.txt"), "x2\n").expect("c2 dir/x.txt");
        std::fs::write(repo.path().join("top.txt"), "t2\n").expect("c2 top.txt");
        assert!(
            run_git_command_with_stdin_and_env(&["add", "."], repo.path(), "", &[])
                .status
                .success()
        );
        assert!(
            run_git_command_with_stdin_and_env(&["commit", "-m", "c2"], repo.path(), "", &[])
                .status
                .success()
        );
    } else {
        assert_cli_success(&run_libra_command(&["add", "."], repo.path()), "add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], repo.path()),
            "commit c1",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "side"], repo.path()),
            "switch -c side",
        );
        std::fs::write(repo.path().join("c.txt"), "s3\n").expect("c3 c.txt");
        assert_cli_success(&run_libra_command(&["add", "c.txt"], repo.path()), "add c3");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c3", "--no-verify"], repo.path()),
            "commit c3",
        );
        assert_cli_success(
            &run_libra_command(&["switch", "main"], repo.path()),
            "switch main",
        );
        std::fs::write(repo.path().join("c.txt"), "v2\n").expect("c2 c.txt");
        std::fs::write(repo.path().join("dir/x.txt"), "x2\n").expect("c2 dir/x.txt");
        std::fs::write(repo.path().join("top.txt"), "t2\n").expect("c2 top.txt");
        assert_cli_success(&run_libra_command(&["add", "."], repo.path()), "add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], repo.path()),
            "commit c2",
        );
    }

    // Worktree changes
    std::fs::write(repo.path().join("c.txt"), "v3\n").expect("wt c.txt");
    std::fs::write(repo.path().join("dir/x.txt"), "x3\n").expect("wt dir/x.txt");
    std::fs::write(repo.path().join("top.txt"), "t3\n").expect("wt top.txt");
    repo
}

#[test]
fn restore_patch_source() {
    // AC5: --source=HEAD
    let git_head_bytes = {
        let libra_repo = setup_restore_patch_f23_source(false);
        let git_repo = setup_restore_patch_f23_source(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--source=HEAD", "--", "c.txt"],
            libra_repo.path(),
            "y\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--source=HEAD", "--", "c.txt"],
            git_repo.path(),
            "y\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p --source=HEAD");
        assert!(g_out.status.success(), "git restore -p --source=HEAD");
        let l_c = std::fs::read(libra_repo.path().join("c.txt")).unwrap();
        let g_c = std::fs::read(git_repo.path().join("c.txt")).unwrap();
        assert_eq!(l_c, g_c, "AC5 c.txt must match Git");
        assert_eq!(l_c, b"v2\n");
        g_c
    };

    // AC6: --source=HEAD^
    {
        let libra_repo = setup_restore_patch_f23_source(false);
        let git_repo = setup_restore_patch_f23_source(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--source=HEAD^", "--", "c.txt"],
            libra_repo.path(),
            "y\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--source=HEAD^", "--", "c.txt"],
            git_repo.path(),
            "y\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p --source=HEAD^");
        assert!(g_out.status.success(), "git restore -p --source=HEAD^");
        let l_c = std::fs::read(libra_repo.path().join("c.txt")).unwrap();
        let g_c = std::fs::read(git_repo.path().join("c.txt")).unwrap();
        assert_eq!(l_c, g_c, "AC6 c.txt must match Git");
        assert_eq!(l_c, b"v1\n");
        assert_ne!(
            g_c, git_head_bytes,
            "AC6 control: HEAD^ must differ from HEAD"
        );
    }

    // AC7: --source=side... (merge-base of side and HEAD = C1 -> v1\n)
    {
        let libra_repo = setup_restore_patch_f23_source(false);
        let git_repo = setup_restore_patch_f23_source(true);
        let git_side = setup_restore_patch_f23_source(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--source=side...", "--", "c.txt"],
            libra_repo.path(),
            "y\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--source=side...", "--", "c.txt"],
            git_repo.path(),
            "y\n",
            &[],
        );
        let g_side_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--source=side", "--", "c.txt"],
            git_side.path(),
            "y\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p --source=side...");
        assert!(g_out.status.success(), "git restore -p --source=side...");
        assert!(g_side_out.status.success());
        let l_c = std::fs::read(libra_repo.path().join("c.txt")).unwrap();
        let g_c = std::fs::read(git_repo.path().join("c.txt")).unwrap();
        let g_side_c = std::fs::read(git_side.path().join("c.txt")).unwrap();
        assert_eq!(l_c, g_c, "AC7 c.txt must match Git merge-base");
        assert_eq!(l_c, b"v1\n");
        assert_eq!(g_side_c, b"s3\n", "AC7 control: --source=side yields s3");
    }

    // AC8: --source=HEAD^ -- dir only prompts for dir/x.txt and leaves top.txt untouched.
    {
        let libra_repo = setup_restore_patch_f23_source(false);
        let git_repo = setup_restore_patch_f23_source(true);
        let l_out = run_libra_command_with_stdin(
            &["restore", "-p", "--source=HEAD^", "--", "dir"],
            libra_repo.path(),
            "y\n",
        );
        let g_out = run_git_command_with_stdin_and_env(
            &["restore", "-p", "--source=HEAD^", "--", "dir"],
            git_repo.path(),
            "y\n",
            &[],
        );
        assert_cli_success(&l_out, "libra restore -p --source=HEAD^ -- dir");
        assert!(
            g_out.status.success(),
            "git restore -p --source=HEAD^ -- dir"
        );
        let stdout = String::from_utf8_lossy(&l_out.stdout);
        assert!(
            stdout.contains("dir/x.txt"),
            "AC8 stdout must mention dir/x.txt:\n{stdout}"
        );
        assert!(
            !stdout.contains("top.txt"),
            "AC8 stdout must not mention top.txt:\n{stdout}"
        );
        assert_eq!(
            std::fs::read(libra_repo.path().join("dir/x.txt")).unwrap(),
            std::fs::read(git_repo.path().join("dir/x.txt")).unwrap(),
            "AC8 dir/x.txt must match Git"
        );
        assert_eq!(
            std::fs::read(libra_repo.path().join("top.txt")).unwrap(),
            std::fs::read(git_repo.path().join("top.txt")).unwrap(),
            "AC8 top.txt must match Git"
        );
        assert_eq!(
            std::fs::read_to_string(libra_repo.path().join("top.txt")).unwrap(),
            "t3\n"
        );
    }
}

// ---------------------------------------------------------------------------
// I1041-01 (#1041 / TC-2621): `--pathspec-from-file` C-style quote decoding
// ---------------------------------------------------------------------------

fn setup_issue1041_restore_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], repo.path()),
        "libra init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "config user.email",
    );
    std::fs::write(repo.path().join("fileA.t"), "v1-A\n").expect("write fileA.t");
    std::fs::write(repo.path().join("plain.t"), "v1-plain\n").expect("write plain.t");
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "plain.t"], repo.path()),
        "add v1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], repo.path()),
        "commit v1",
    );

    std::fs::write(repo.path().join("fileA.t"), "v2-A\n").expect("write fileA.t v2");
    std::fs::write(repo.path().join("plain.t"), "v2-plain\n").expect("write plain.t v2");
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "plain.t"], repo.path()),
        "add v2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], repo.path()),
        "commit v2",
    );
    repo
}

#[test]
fn restore_issue1041_quoted_octal() {
    let repo = setup_issue1041_restore_repo();
    let list_file = repo.path().join("paths.txt");
    std::fs::write(&list_file, "\"file\\101.t\"\n").expect("write paths.txt");

    let out = run_libra_command(
        &[
            "restore",
            "--source=HEAD~1",
            "--pathspec-from-file=paths.txt",
        ],
        repo.path(),
    );
    assert_cli_success(
        &out,
        "restore --source=HEAD~1 --pathspec-from-file=paths.txt",
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("fileA.t")).expect("read fileA.t"),
        "v1-A\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("plain.t")).expect("read plain.t"),
        "v2-plain\n"
    );

    // Also verify stdin (`-`) with CRLF line ending decodes C-style quotes.
    std::fs::write(repo.path().join("fileA.t"), "dirty-A\n").expect("dirty fileA.t");
    let stdin_out = run_libra_command_with_stdin(
        &["restore", "--source=HEAD~1", "--pathspec-from-file=-"],
        repo.path(),
        "\"file\\101.t\"\r\n",
    );
    assert_cli_success(&stdin_out, "restore --source=HEAD~1 --pathspec-from-file=-");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("fileA.t")).expect("read fileA.t after stdin"),
        "v1-A\n"
    );
}

#[test]
fn restore_issue1041_unquoted_line() {
    let repo = setup_issue1041_restore_repo();
    let list_file = repo.path().join("paths.txt");
    std::fs::write(&list_file, "plain.t\n").expect("write paths.txt");

    let out = run_libra_command(
        &[
            "restore",
            "--source=HEAD~1",
            "--pathspec-from-file=paths.txt",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "restore unquoted pathspec-from-file");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("plain.t")).expect("read plain.t"),
        "v1-plain\n"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("fileA.t")).expect("read fileA.t"),
        "v2-A\n"
    );
}

#[test]
fn restore_issue1041_nul_does_not_unquote() {
    let repo = setup_issue1041_restore_repo();
    let list_file = repo.path().join("paths.nul");
    std::fs::write(&list_file, b"\"file\\101.t\"\0").expect("write paths.nul");

    let out = run_libra_command(
        &[
            "restore",
            "--source=HEAD~1",
            "--pathspec-from-file=paths.nul",
            "--pathspec-file-nul",
        ],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "NUL mode must treat quoted entry literally and fail to match fileA.t"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("fileA.t")).expect("read fileA.t"),
        "v2-A\n",
        "fileA.t must remain untouched when NUL mode does not unquote"
    );

    // Positive NUL check: a file literally named with double quotes is matched verbatim.
    #[cfg(unix)]
    {
        let literal_name = "\"lit.t\"";
        std::fs::write(repo.path().join(literal_name), "lit-v1\n").expect("write literal file");
        assert_cli_success(
            &run_libra_command(&["add", literal_name], repo.path()),
            "add literal quoted file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "add literal", "--no-verify"], repo.path()),
            "commit literal quoted file",
        );
        std::fs::write(repo.path().join(literal_name), "lit-dirty\n").expect("modify literal file");
        let lit_list = repo.path().join("lit.nul");
        std::fs::write(&lit_list, format!("{literal_name}\0").as_bytes()).expect("write lit.nul");
        let lit_out = run_libra_command(
            &[
                "restore",
                "--pathspec-from-file=lit.nul",
                "--pathspec-file-nul",
            ],
            repo.path(),
        );
        assert_cli_success(&lit_out, "restore literal quoted filename under NUL mode");
        assert_eq!(
            std::fs::read_to_string(repo.path().join(literal_name)).expect("read literal file"),
            "lit-v1\n"
        );
    }
}

#[test]
fn restore_issue1041_bad_quote_restores_nothing() {
    let repo = setup_issue1041_restore_repo();
    std::fs::write(repo.path().join("plain.t"), "dirty-plain\n").expect("dirty plain.t");
    std::fs::write(repo.path().join("fileA.t"), "dirty-A\n").expect("dirty fileA.t");
    let list_file = repo.path().join("bad.txt");
    std::fs::write(&list_file, "plain.t\n\"unterminated\n").expect("write bad.txt");

    let out = run_libra_command(
        &["restore", "--source=HEAD~1", "--pathspec-from-file=bad.txt"],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "badly quoted line in --pathspec-from-file must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("badly quoted"),
        "expected quoting diagnostic on stderr, got:\n{stderr}"
    );
    // Neither the valid earlier path nor any other path may be restored.
    assert_eq!(
        std::fs::read_to_string(repo.path().join("plain.t")).expect("read plain.t"),
        "dirty-plain\n",
        "valid entry before malformed quote must not be restored"
    );
    assert_eq!(
        std::fs::read_to_string(repo.path().join("fileA.t")).expect("read fileA.t"),
        "dirty-A\n"
    );
}

// ---------------------------------------------------------------------------
// issues/1041 I1041-02: `restore --staged` from HEAD clears intent-to-add bit
// ---------------------------------------------------------------------------

fn setup_issue1041_ita_repo() -> tempfile::TempDir {
    let repo = tempfile::TempDir::new().expect("create tempdir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], repo.path()),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "user.email",
    );
    std::fs::write(repo.path().join("nonempty"), "hello\n").expect("write nonempty");
    std::fs::write(repo.path().join("empty"), "").expect("write empty");
    assert_cli_success(
        &run_libra_command(&["add", "nonempty", "empty"], repo.path()),
        "add initial files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], repo.path()),
        "commit initial",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "nonempty", "empty"], repo.path()),
        "rm --cached nonempty empty",
    );
    assert_cli_success(
        &run_libra_command(&["add", "-N", "nonempty", "empty"], repo.path()),
        "add -N nonempty empty",
    );
    repo
}

#[test]
fn restore_issue1041_staged_ita_cached_diff_clean() {
    let repo = setup_issue1041_ita_repo();
    let restore = run_libra_command(&["restore", "--staged", "nonempty", "empty"], repo.path());
    assert_cli_success(&restore, "restore --staged nonempty empty");

    let diff = run_libra_command(&["diff", "--cached", "--exit-code"], repo.path());
    assert_eq!(
        diff.status.code(),
        Some(0),
        "diff --cached --exit-code must exit 0 after restoring intent-to-add entries from HEAD; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr),
    );
}

#[test]
fn restore_issue1041_staged_ita_empty_blob_cleared() {
    let repo = setup_issue1041_ita_repo();
    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "nonempty", "empty"], repo.path()),
        "restore --staged nonempty empty",
    );
    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        !stdout
            .lines()
            .any(|line| line.ends_with(" empty") || line.contains("empty")),
        "status --porcelain must emit no line for `empty`, got:\n{stdout}"
    );
}

#[test]
fn restore_issue1041_staged_ita_nonempty_cleared() {
    let repo = setup_issue1041_ita_repo();
    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "nonempty", "empty"], repo.path()),
        "restore --staged nonempty empty",
    );
    let status = run_libra_command(&["status", "--porcelain"], repo.path());
    assert_cli_success(&status, "status --porcelain");
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        !stdout.lines().any(|line| line.contains("nonempty")),
        "status --porcelain must emit no line for `nonempty`, got:\n{stdout}"
    );
}

#[test]
fn restore_issue1041_staged_ita_reports_two_paths() {
    let repo = setup_issue1041_ita_repo();
    let restore = run_libra_command(&["restore", "--staged", "nonempty", "empty"], repo.path());
    assert_cli_success(&restore, "restore --staged nonempty empty");
    let stdout = String::from_utf8_lossy(&restore.stdout);
    assert!(
        stdout.contains("Updated 2 path(s)"),
        "stdout must report 2 updated paths, got:\n{stdout}"
    );
}

#[test]
fn restore_issue1041_staged_absent_from_head() {
    let repo = setup_issue1041_ita_repo();
    std::fs::write(repo.path().join("only-worktree.txt"), "untracked\n").expect("write");

    let out = run_libra_command(&["restore", "--staged", "only-worktree.txt"], repo.path());
    assert!(
        !out.status.success(),
        "restoring a path absent from both HEAD and index must fail"
    );

    let index = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index");
    assert!(
        !index.tracked("only-worktree.txt", 0),
        "path absent from HEAD must never be created in index"
    );
}

#[test]
fn restore_issue1041_worktree_does_not_touch_index() {
    let repo = setup_issue1041_ita_repo();
    // Worktree-only restore from HEAD must not clear the index intent-to-add bit.
    std::fs::write(repo.path().join("nonempty"), "modified\n").expect("modify nonempty");
    let out = run_libra_command(
        &[
            "restore",
            "--source=HEAD",
            "--worktree",
            "nonempty",
            "empty",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "restore --source=HEAD --worktree");

    let index = git_internal::internal::index::Index::load(repo.path().join(".libra/index"))
        .expect("load index");
    assert!(
        index
            .get("nonempty", 0)
            .is_some_and(|entry| entry.flags.intent_to_add),
        "worktree-only restore must preserve intent-to-add bit on nonempty"
    );
    assert!(
        index
            .get("empty", 0)
            .is_some_and(|entry| entry.flags.intent_to_add),
        "worktree-only restore must preserve intent-to-add bit on empty"
    );
}

// ---------------------------------------------------------------------------
// Issue #1041 I1041-03: conflict marker newline handling
// ---------------------------------------------------------------------------

fn setup_issue1041_marker_repo(
    base: Option<&str>,
    ours: Option<&str>,
    theirs: Option<&str>,
) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "--vault", "false"], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tester"], p),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], p),
        "user.email",
    );

    let hash_blob = |content: &str| -> git_internal::hash::ObjectHash {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, content);
        assert_cli_success(&out, "hash-object -w");
        let hex = String::from_utf8_lossy(&out.stdout).trim().to_string();
        hex.parse().expect("parse blob hash")
    };

    let mut index = git_internal::internal::index::Index::new();
    for (stage, payload) in [(1u8, base), (2u8, ours), (3u8, theirs)] {
        if let Some(text) = payload {
            let oid = hash_blob(text);
            let mut entry = git_internal::internal::index::IndexEntry::new_from_blob(
                "conflict.txt".to_string(),
                oid,
                u32::try_from(text.len()).expect("len fits u32"),
            );
            entry.flags.stage = stage;
            index.add(entry);
        }
    }
    index.save(p.join(".libra/index")).expect("save index");
    std::fs::write(p.join("conflict.txt"), "placeholder\n").expect("write placeholder");
    repo
}

#[test]
fn restore_issue1041_markers_no_extra_blank() {
    let repo = setup_issue1041_marker_repo(Some("base\n"), Some("ours\n"), Some("theirs\n"));
    let out = run_libra_command(&["restore", "--merge", "conflict.txt"], repo.path());
    assert_cli_success(&out, "restore --merge");
    let content = std::fs::read_to_string(repo.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content, "<<<<<<< ours\nours\n=======\ntheirs\n>>>>>>> theirs\n",
        "trailing newlines must not produce an extra blank line"
    );
}

#[test]
fn restore_issue1041_markers_missing_final_newline() {
    // Non-empty bodies without trailing newline get one separator newline before markers.
    let repo = setup_issue1041_marker_repo(None, Some("ours_no_nl"), Some("theirs_no_nl"));
    let out = run_libra_command(&["restore", "--merge", "conflict.txt"], repo.path());
    assert_cli_success(&out, "restore --merge without trailing newline");
    let content = std::fs::read_to_string(repo.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content, "<<<<<<< ours\nours_no_nl\n=======\ntheirs_no_nl\n>>>>>>> theirs\n",
        "non-empty body without trailing newline must still terminate before markers"
    );

    // Empty bodies must not emit an extra blank line.
    let empty_repo = setup_issue1041_marker_repo(None, Some(""), Some(""));
    let empty_out = run_libra_command(&["restore", "--merge", "conflict.txt"], empty_repo.path());
    assert_cli_success(&empty_out, "restore --merge with empty bodies");
    let empty_content =
        std::fs::read_to_string(empty_repo.path().join("conflict.txt")).expect("read empty file");
    assert_eq!(
        empty_content, "<<<<<<< ours\n=======\n>>>>>>> theirs\n",
        "empty conflict body must not emit an extra blank line"
    );
}

#[test]
fn restore_issue1041_markers_deleted_side() {
    let ours_deleted = setup_issue1041_marker_repo(Some("base\n"), None, Some("theirs\n"));
    let out = run_libra_command(&["restore", "--merge", "conflict.txt"], ours_deleted.path());
    assert_cli_success(&out, "restore --merge ours deleted");
    let content =
        std::fs::read_to_string(ours_deleted.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content, "<<<<<<< ours (deleted)\n=======\ntheirs\n>>>>>>> theirs\n",
        "deleted ours side must keep (deleted) without an extra blank line"
    );

    let theirs_deleted = setup_issue1041_marker_repo(Some("base\n"), Some("ours\n"), None);
    let out2 = run_libra_command(
        &["restore", "--merge", "conflict.txt"],
        theirs_deleted.path(),
    );
    assert_cli_success(&out2, "restore --merge theirs deleted");
    let content2 =
        std::fs::read_to_string(theirs_deleted.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content2, "<<<<<<< ours\nours\n=======\n>>>>>>> theirs (deleted)\n",
        "deleted theirs side must keep (deleted) without an extra blank line"
    );
}

#[test]
fn restore_issue1041_markers_diff3() {
    let repo = setup_issue1041_marker_repo(Some("base\n"), Some("ours\n"), Some("theirs\n"));
    let out = run_libra_command(
        &["restore", "--conflict=diff3", "conflict.txt"],
        repo.path(),
    );
    assert_cli_success(&out, "restore --conflict=diff3");
    let content = std::fs::read_to_string(repo.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content, "<<<<<<< ours\nours\n||||||| base\nbase\n=======\ntheirs\n>>>>>>> theirs\n",
        "diff3 base block must use the same trailing-newline rule without extra blank lines"
    );

    let empty_base = setup_issue1041_marker_repo(Some(""), Some("ours"), Some("theirs"));
    let out2 = run_libra_command(
        &["restore", "--conflict=diff3", "conflict.txt"],
        empty_base.path(),
    );
    assert_cli_success(&out2, "restore --conflict=diff3 empty base");
    let content2 =
        std::fs::read_to_string(empty_base.path().join("conflict.txt")).expect("read file");
    assert_eq!(
        content2, "<<<<<<< ours\nours\n||||||| base\n=======\ntheirs\n>>>>>>> theirs\n",
        "diff3 empty base must not emit an extra blank line"
    );
}

/// I1041-08: `src/command/restore.rs` routes production index publishing
/// through `index_tx::publish` (updating the per-index epoch file).
#[test]
fn restore_routes_index_publish() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::write(root.join("r.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.txt"], root), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    std::fs::write(root.join("r.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.txt"], root), "stage v2");

    let index_path = root.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        std::fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };

    let before = read_epoch();
    assert_cli_success(
        &run_libra_command(&["restore", "--staged", "r.txt"], root),
        "restore --staged r.txt",
    );
    let after = read_epoch();
    assert!(
        after > before,
        "restore --staged must publish through index_tx::publish (before={before}, after={after})"
    );
}

/// I1041-08 census guard: verifies that production code in `src/` outside
/// `src/utils/index_tx.rs` and `#[cfg(test)]` does not directly save or delete
/// the repository index across all I1041-04/06/07/08 routed command publishers
/// (nor introduce any new unrouted production index writers in `src/`).
#[test]
fn production_index_publish_census() {
    let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let scan_roots = [
        manifest_dir.join("src"),
        manifest_dir.join("crates/libra-cloud/src"),
    ];

    // Pre-existing out-of-scope files tracked for follow-up routing (outside
    // the I1041-04/06/07/08 publisher list in docs/development/plan/issues/1041.md).
    let tracked_followups = [
        "src/command/checkout.rs",
        "src/command/clone.rs",
        "src/command/switch.rs",
        "crates/libra-cloud/src/restore.rs",
    ];

    let mut violations = Vec::new();
    for src_root in &scan_roots {
        for entry in walkdir::WalkDir::new(src_root) {
            let entry = entry.expect("walk source root");
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path
                .strip_prefix(manifest_dir)
                .expect("strip manifest_dir")
                .to_string_lossy()
                .replace('\\', "/");
            if rel == "src/utils/index_tx.rs" || tracked_followups.contains(&rel.as_str()) {
                continue;
            }

            let content = std::fs::read_to_string(path).expect("read rs file");
            let lines: Vec<&str> = content.lines().collect();

            // Find the start of a trailing `#[cfg(test)]` module so test fixtures
            // are excluded while all production code above it is scanned.
            let mut prod_end = lines.len();
            for i in 0..lines.len() {
                if lines[i].trim() == "#[cfg(test)]"
                    && let Some(next) = lines.get(i + 1)
                    && next.trim_start().starts_with("mod ")
                {
                    prod_end = i;
                    break;
                }
            }

            for (idx, line) in lines[..prod_end].iter().enumerate() {
                let trimmed = line.trim();
                if trimmed.starts_with("//") {
                    continue;
                }
                let ctx_start = idx.saturating_sub(2);
                let ctx = lines[ctx_start..=idx].join(" ");
                let ctx_lower = ctx.to_ascii_lowercase();

                // 1. Direct `Index::save` calls (e.g. `index.save(&index_path)` or `empty.save(&tmp)`).
                if trimmed.contains(".save(")
                    && !trimmed.contains(".save()")
                    && (ctx_lower.contains("index")
                        || ctx_lower.contains("idx_file")
                        || trimmed.contains("empty.save("))
                {
                    violations.push(format!(
                        "{rel}:{}: direct index .save(): {trimmed}",
                        idx + 1
                    ));
                }

                // 2. Direct `remove_file` on the repository index (excluding preview
                //    lock/epoch/journal cleanup and temporary bundle indexes).
                if trimmed.contains("remove_file(")
                    && (trimmed.contains("index_path")
                        || trimmed.contains("index_file")
                        || trimmed.contains("idx_file")
                        || trimmed.contains("path::index()"))
                    && !trimmed.contains("index_tx::")
                    && !trimmed.contains("temp_index")
                {
                    violations.push(format!(
                        "{rel}:{}: direct index remove_file(): {trimmed}",
                        idx + 1
                    ));
                }

                // 3. Direct `write_atomic` to the repository index.
                if trimmed.contains("write_atomic(")
                    && (trimmed.contains("index_path")
                        || trimmed.contains("index_file")
                        || trimmed.contains("idx_file")
                        || trimmed.contains("path::index()"))
                {
                    violations.push(format!(
                        "{rel}:{}: direct index write_atomic(): {trimmed}",
                        idx + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "production index publish/remove census found unrouted sites outside src/utils/index_tx.rs:\n{}",
        violations.join("\n")
    );
}

// ===========================================================================
// Issue #1041 I1041-05 & I1041-10: `restore --merge` resolve-undo consumption
// ===========================================================================

/// Create a repo with an initial commit (`file` = `head_content`), replace
/// stage 0 with three conflict stages via `update-index --index-info`, write
/// `resolved_content` to `file`, and run `libra add file` so the per-index
/// resolve-undo journal records the pre-resolution stages.
fn setup_issue1041_resolved_conflict_repo(
    head_content: &str,
    resolved_content: &str,
) -> tempfile::TempDir {
    let repo = tempdir().expect("create issue1041 resolve-undo tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::write(root.join("file"), head_content).expect("write initial file");
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add initial");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    let hash_blob = |content: &str| -> String {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], root, content);
        assert_cli_success(&out, "hash-object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let base_oid = hash_blob("base\n");
    let ours_oid = hash_blob("ours\n");
    let theirs_oid = hash_blob("theirs\n");
    let zero_oid = "0".repeat(base_oid.len());

    let index_info = format!(
        "0 {zero_oid} 0\tfile\n\
         100644 {base_oid} 1\tfile\n\
         100644 {ours_oid} 2\tfile\n\
         100644 {theirs_oid} 3\tfile\n"
    );
    let update = run_libra_command_with_stdin(&["update-index", "--index-info"], root, &index_info);
    assert_cli_success(&update, "update-index --index-info 3 stages");

    std::fs::write(root.join("file"), resolved_content).expect("write resolved file");
    assert_cli_success(
        &run_libra_command(&["add", "file"], root),
        "add resolved file",
    );
    repo
}

#[test]
fn restore_issue1041_merge_after_add_exit_0() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let out = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(0),
        "restore --worktree --merge after add must exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn restore_issue1041_merge_removes_stage_zero() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let out = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    assert_cli_success(&out, "restore --worktree --merge file");

    let ls = run_libra_command(&["ls-files", "-s", "file"], repo.path());
    assert_cli_success(&ls, "ls-files -s file");
    let stdout = String::from_utf8_lossy(&ls.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        3,
        "expected stages 1, 2, 3 in ls-files -s, got:\n{stdout}"
    );
    for line in &lines {
        let stage = line
            .split_whitespace()
            .nth(2)
            .expect("ls-files -s stage column");
        assert_ne!(
            stage, "0",
            "ls-files -s file must not contain a stage 0 entry:\n{stdout}"
        );
    }
}

#[test]
fn restore_issue1041_merge_writes_markers() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let out = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    assert_cli_success(&out, "restore --worktree --merge file");

    let content = std::fs::read_to_string(repo.path().join("file")).expect("read worktree file");
    assert!(
        content.contains("<<<<<<<"),
        "worktree file must contain conflict markers, got:\n{content}"
    );
    assert!(
        content.contains("ours\n") && content.contains("theirs\n"),
        "worktree file must contain both conflict sides, got:\n{content}"
    );
}

#[test]
fn restore_issue1041_merge_consumes_record() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let journal_path = libra::utils::index_tx::journal_path(&repo.path().join(".libra/index"));
    let before = std::fs::read(&journal_path).expect("journal must exist after add");
    let parsed_before: libra::utils::index_tx::ResolveUndoJournal =
        serde_json::from_slice(&before).expect("parse journal before");
    assert!(
        parsed_before.records.contains_key("file"),
        "journal must record 'file' before restore --merge"
    );

    let out = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    assert_cli_success(&out, "restore --worktree --merge file");

    if journal_path.exists() {
        let after = std::fs::read(&journal_path).expect("read journal after");
        let parsed_after: libra::utils::index_tx::ResolveUndoJournal =
            serde_json::from_slice(&after).expect("parse journal after");
        assert!(
            !parsed_after.records.contains_key("file"),
            "consumed path 'file' must be absent from .resolve-undo, got: {parsed_after:?}"
        );
    }
}

#[test]
fn restore_issue1041_merge_after_commit_does_not_revive() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "resolved", "--no-verify"], repo.path()),
        "commit resolved conflict",
    );

    let _ = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    let ls_u = run_libra_command(&["ls-files", "-u", "file"], repo.path());
    assert_cli_success(&ls_u, "ls-files -u file");
    assert!(
        ls_u.stdout.is_empty(),
        "ls-files -u file must be empty after commit + restore --merge, got:\n{}",
        String::from_utf8_lossy(&ls_u.stdout)
    );
}

#[test]
fn restore_issue1041_merge_second_add_does_not_revive() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved-1\n");
    std::fs::write(repo.path().join("file"), "resolved-2\n").expect("modify file");
    assert_cli_success(
        &run_libra_command(&["add", "file"], repo.path()),
        "second add changing stage 0",
    );

    let _ = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    let ls_u = run_libra_command(&["ls-files", "-u", "file"], repo.path());
    assert_cli_success(&ls_u, "ls-files -u file");
    assert!(
        ls_u.stdout.is_empty(),
        "ls-files -u file must be empty after second add + restore --merge, got:\n{}",
        String::from_utf8_lossy(&ls_u.stdout)
    );
}

#[test]
fn restore_issue1041_merge_active_stages_keep_journal() {
    let repo = setup_issue1041_marker_repo(Some("base\n"), Some("ours\n"), Some("theirs\n"));
    let journal_path = libra::utils::index_tx::journal_path(&repo.path().join(".libra/index"));
    let sentinel = br#"{"epoch":999,"records":{}}"#.to_vec();
    std::fs::write(&journal_path, &sentinel).expect("write sentinel journal");

    let out = run_libra_command(
        &["restore", "--worktree", "--merge", "conflict.txt"],
        repo.path(),
    );
    assert_cli_success(&out, "restore --worktree --merge with active stages");

    let after = std::fs::read(&journal_path).expect("journal must still exist");
    assert_eq!(
        after, sentinel,
        "restore --merge with active conflict stages must not alter journal bytes"
    );
}

#[test]
fn restore_issue1041_merge_reset_hard_does_not_revive() {
    // Resolved content equals HEAD blob ("base\n") to prove epoch invalidation
    // (not index byte hashing) blocks revival after `reset --hard`.
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "base\n");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], repo.path()),
        "reset --hard",
    );

    let _ = run_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path());
    let ls_u = run_libra_command(&["ls-files", "-u", "file"], repo.path());
    assert_cli_success(&ls_u, "ls-files -u file");
    assert!(
        ls_u.stdout.is_empty(),
        "ls-files -u file must be empty after reset --hard + restore --merge, got:\n{}",
        String::from_utf8_lossy(&ls_u.stdout)
    );
}

#[test]
fn restore_issue1041_merge_abort_does_not_revive() {
    let repo = tempdir().expect("create merge-abort tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::write(root.join("file"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch -c side",
    );
    std::fs::write(root.join("file"), "theirs\n").expect("write theirs");
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add theirs");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], root),
        "commit theirs",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    std::fs::write(root.join("file"), "ours\n").expect("write ours");
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add ours");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], root),
        "commit ours",
    );

    let merge_out = run_libra_command(&["merge", "side"], root);
    assert!(!merge_out.status.success(), "merge side must conflict");

    // Resolve `file` to match HEAD blob ("ours\n"), stage via `add` (recording
    // resolve-undo), then abort the merge (`merge --abort`).
    std::fs::write(root.join("file"), "ours\n").expect("resolve to HEAD blob");
    assert_cli_success(&run_libra_command(&["add", "file"], root), "add resolved");
    assert_cli_success(
        &run_libra_command(&["merge", "--abort"], root),
        "merge --abort",
    );

    let _ = run_libra_command(&["restore", "--worktree", "--merge", "file"], root);
    let ls_u = run_libra_command(&["ls-files", "-u", "file"], root);
    assert_cli_success(&ls_u, "ls-files -u file");
    assert!(
        ls_u.stdout.is_empty(),
        "ls-files -u file must be empty after merge --abort + restore --merge, got:\n{}",
        String::from_utf8_lossy(&ls_u.stdout)
    );
}

#[cfg(unix)]
#[test]
fn restore_issue1041_merge_and_resolve_undo_reject_symlink_parent_outside_worktree() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().expect("create symlink-parent test repo");
    let root = repo.path();
    let outside = tempdir().expect("create outside dir");
    let outside_target = outside.path().join("file");
    std::fs::write(&outside_target, "outside-untouched\n").expect("write outside target");

    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::create_dir_all(root.join("sub/nested")).expect("create sub/nested");
    std::fs::write(root.join("sub/file"), "base\n").expect("write base");
    std::fs::write(root.join("sub/nested/deep"), "deep-base\n").expect("write deep base");
    assert_cli_success(
        &run_libra_command(&["add", "sub/file", "sub/nested/deep"], root),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch -c side",
    );
    std::fs::write(root.join("sub/file"), "theirs\n").expect("write theirs");
    std::fs::write(root.join("sub/nested/deep"), "deep-theirs\n").expect("write deep theirs");
    assert_cli_success(
        &run_libra_command(&["add", "sub/file", "sub/nested/deep"], root),
        "add theirs",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], root),
        "commit theirs",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    std::fs::write(root.join("sub/file"), "ours\n").expect("write ours");
    std::fs::write(root.join("sub/nested/deep"), "deep-ours\n").expect("write deep ours");
    assert_cli_success(
        &run_libra_command(&["add", "sub/file", "sub/nested/deep"], root),
        "add ours",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], root),
        "commit ours",
    );

    let merge_out = run_libra_command(&["merge", "side"], root);
    assert!(!merge_out.status.success(), "merge side must conflict");

    // 1. Active conflict path: replace `sub` with a symlink pointing outside the worktree.
    std::fs::remove_dir_all(root.join("sub")).expect("remove sub dir");
    symlink(outside.path(), root.join("sub")).expect("symlink sub -> outside");

    let active_out = run_libra_command(&["restore", "--worktree", "--merge", "sub/file"], root);
    assert!(
        !active_out.status.success(),
        "restore --merge must fail closed when parent directory is a symlink outside worktree"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_target).expect("read outside target"),
        "outside-untouched\n",
        "active-conflict restore --merge must not modify file outside worktree"
    );
    let active_nested = run_libra_command(
        &["restore", "--worktree", "--merge", "sub/nested/deep"],
        root,
    );
    assert!(
        !active_nested.status.success(),
        "nested restore --merge must fail closed through symlinked parent"
    );
    assert!(
        !outside.path().join("nested").exists(),
        "active-conflict restore --merge must not create directories outside worktree"
    );

    // 2. Resolve-undo path: restore real `sub`, resolve & stage `sub/file` and
    //    `sub/nested/deep` so both enter the resolve-undo journal, then swap
    //    `sub` back to a symlink pointing outside the worktree.
    std::fs::remove_file(root.join("sub")).expect("remove symlink sub");
    std::fs::create_dir_all(root.join("sub/nested")).expect("recreate sub/nested");
    std::fs::write(root.join("sub/file"), "resolved\n").expect("write resolved");
    std::fs::write(root.join("sub/nested/deep"), "deep-resolved\n").expect("write deep resolved");
    assert_cli_success(
        &run_libra_command(&["add", "sub/file", "sub/nested/deep"], root),
        "add resolved conflict files",
    );
    let journal_path = libra::utils::index_tx::journal_path(&root.join(".libra/index"));
    let journal_before = std::fs::read(&journal_path).expect("read resolve-undo journal");
    let parsed_before: libra::utils::index_tx::ResolveUndoJournal =
        serde_json::from_slice(&journal_before).expect("parse resolve-undo journal");
    assert!(
        parsed_before.records.contains_key("sub/file"),
        "resolve-undo journal must record sub/file"
    );

    std::fs::remove_dir_all(root.join("sub")).expect("remove sub before resolve-undo attack");
    symlink(outside.path(), root.join("sub")).expect("symlink sub -> outside for resolve-undo");

    let undo_out = run_libra_command(&["restore", "--worktree", "--merge", "sub/file"], root);
    assert!(
        !undo_out.status.success(),
        "resolve-undo restore --merge must fail closed when parent is a symlink outside worktree"
    );
    assert_eq!(
        std::fs::read_to_string(&outside_target).expect("read outside target after resolve-undo"),
        "outside-untouched\n",
        "resolve-undo restore --merge must not modify file outside worktree"
    );

    let undo_nested = run_libra_command(
        &["restore", "--worktree", "--merge", "sub/nested/deep"],
        root,
    );
    assert!(
        !undo_nested.status.success(),
        "resolve-undo nested restore --merge must fail closed through symlinked parent"
    );
    assert!(
        !outside.path().join("nested").exists(),
        "resolve-undo restore --merge must not create directories outside worktree"
    );

    // Preflight must have rejected before mutating the index or consuming the journal.
    let ls_u = run_libra_command(&["ls-files", "-u"], root);
    assert_cli_success(&ls_u, "ls-files -u after failed resolve-undo");
    assert!(
        ls_u.stdout.is_empty(),
        "failed resolve-undo restore --merge must not revive conflict stages: {}",
        String::from_utf8_lossy(&ls_u.stdout)
    );
    let journal_after = std::fs::read(&journal_path).expect("read resolve-undo journal after");
    assert_eq!(
        journal_after, journal_before,
        "failed resolve-undo restore --merge must preserve resolve-undo journal"
    );
}

// ===========================================================================
// Issue #1041 I1041-11: `restore --merge` preflight before writes
// ===========================================================================

/// Create a repo with two resolved-conflict paths (`a.txt` and `b.txt`) in the
/// valid per-index resolve-undo journal so a single `restore --worktree --merge`
/// invocation matches both a recoverable path and a second path whose preflight
/// can be failed (non-empty directory or gitlink).
fn setup_issue1041_two_resolved_conflicts_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create I1041-11 two-path tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    std::fs::write(root.join("a.txt"), "base-a\n").expect("write a.txt");
    std::fs::write(root.join("b.txt"), "base-b\n").expect("write b.txt");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], root),
        "add initial",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    let hash_blob = |content: &str| -> String {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], root, content);
        assert_cli_success(&out, "hash-object");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let a_base = hash_blob("base-a\n");
    let a_ours = hash_blob("ours-a\n");
    let a_theirs = hash_blob("theirs-a\n");
    let b_base = hash_blob("base-b\n");
    let b_ours = hash_blob("ours-b\n");
    let b_theirs = hash_blob("theirs-b\n");
    let zero_oid = "0".repeat(a_base.len());

    let index_info = format!(
        "0 {zero_oid} 0\ta.txt\n\
         100644 {a_base} 1\ta.txt\n\
         100644 {a_ours} 2\ta.txt\n\
         100644 {a_theirs} 3\ta.txt\n\
         0 {zero_oid} 0\tb.txt\n\
         100644 {b_base} 1\tb.txt\n\
         100644 {b_ours} 2\tb.txt\n\
         100644 {b_theirs} 3\tb.txt\n"
    );
    assert_cli_success(
        &run_libra_command_with_stdin(&["update-index", "--index-info"], root, &index_info),
        "update-index 3 stages for a.txt and b.txt",
    );

    std::fs::write(root.join("a.txt"), "resolved-a\n").expect("write resolved a");
    std::fs::write(root.join("b.txt"), "resolved-b\n").expect("write resolved b");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], root),
        "add resolved a.txt b.txt",
    );
    repo
}

/// Replace `b.txt` in the worktree with a non-empty directory `b.txt/nested.txt`.
fn replace_b_with_non_empty_dir(root: &Path) {
    std::fs::remove_file(root.join("b.txt")).expect("remove file b.txt");
    std::fs::create_dir_all(root.join("b.txt")).expect("create dir b.txt");
    std::fs::write(root.join("b.txt/nested.txt"), "keep\n").expect("write nested file");
}

/// Mark `b.txt`'s stage 2 in the valid resolve-undo journal as a gitlink
/// (`0o160000`) without touching `.libra/index` so epoch and `(len, mtime)` stay valid.
fn mark_b_resolve_undo_as_gitlink(root: &Path) {
    let journal_path = libra::utils::index_tx::journal_path(&root.join(".libra/index"));
    let raw = std::fs::read(&journal_path).expect("read resolve-undo journal");
    let mut journal: libra::utils::index_tx::ResolveUndoJournal =
        serde_json::from_slice(&raw).expect("parse resolve-undo journal");
    let record = journal
        .records
        .get_mut("b.txt")
        .expect("b.txt record in journal");
    if let Some(stage2) = record.stage2.as_mut() {
        stage2.mode = 0o160000;
    }
    let updated = serde_json::to_vec(&journal).expect("serialize journal");
    std::fs::write(&journal_path, updated).expect("write updated journal");
}

#[test]
fn restore_issue1041_preflight_directory_index_unchanged() {
    let repo = setup_issue1041_two_resolved_conflicts_repo();
    let root = repo.path();
    replace_b_with_non_empty_dir(root);

    let index_before = std::fs::read(root.join(".libra/index")).expect("read index before");
    let out = run_libra_command(
        &["restore", "--worktree", "--merge", "a.txt", "b.txt"],
        root,
    );
    assert!(
        !out.status.success(),
        "preflight must fail when a matched path is a non-empty directory"
    );
    let index_after = std::fs::read(root.join(".libra/index")).expect("read index after");
    assert_eq!(
        index_after, index_before,
        "index bytes must remain unchanged when directory preflight fails"
    );
}

#[test]
fn restore_issue1041_preflight_directory_worktree_unchanged() {
    let repo = setup_issue1041_two_resolved_conflicts_repo();
    let root = repo.path();
    replace_b_with_non_empty_dir(root);

    let a_before = std::fs::read(root.join("a.txt")).expect("read a.txt before");
    let out = run_libra_command(
        &["restore", "--worktree", "--merge", "a.txt", "b.txt"],
        root,
    );
    assert!(
        !out.status.success(),
        "preflight must fail when a matched path is a non-empty directory"
    );
    let a_after = std::fs::read(root.join("a.txt")).expect("read a.txt after");
    assert_eq!(
        a_after, a_before,
        "recoverable path a.txt worktree bytes must remain unchanged when directory preflight fails"
    );
}

#[test]
fn restore_issue1041_preflight_gitlink_index_unchanged() {
    let repo = setup_issue1041_two_resolved_conflicts_repo();
    let root = repo.path();
    mark_b_resolve_undo_as_gitlink(root);

    let index_before = std::fs::read(root.join(".libra/index")).expect("read index before");
    let out = run_libra_command(
        &["restore", "--worktree", "--merge", "a.txt", "b.txt"],
        root,
    );
    assert!(
        !out.status.success(),
        "preflight must fail when a matched resolve-undo record contains a gitlink"
    );
    let index_after = std::fs::read(root.join(".libra/index")).expect("read index after");
    assert_eq!(
        index_after, index_before,
        "index bytes must remain unchanged when gitlink preflight fails"
    );
}

#[test]
fn restore_issue1041_preflight_gitlink_worktree_unchanged() {
    let repo = setup_issue1041_two_resolved_conflicts_repo();
    let root = repo.path();
    mark_b_resolve_undo_as_gitlink(root);

    let a_before = std::fs::read(root.join("a.txt")).expect("read a.txt before");
    let b_before = std::fs::read(root.join("b.txt")).expect("read b.txt before");
    let out = run_libra_command(
        &["restore", "--worktree", "--merge", "a.txt", "b.txt"],
        root,
    );
    assert!(
        !out.status.success(),
        "preflight must fail when a matched resolve-undo record contains a gitlink"
    );
    assert_eq!(
        std::fs::read(root.join("a.txt")).expect("read a.txt after"),
        a_before,
        "a.txt worktree bytes must remain unchanged when gitlink preflight fails"
    );
    assert_eq!(
        std::fs::read(root.join("b.txt")).expect("read b.txt after"),
        b_before,
        "b.txt worktree bytes must remain unchanged when gitlink preflight fails"
    );
}

#[test]
fn restore_issue1041_journal_unlink_failure_exits_0() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let out = base_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path())
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
        .env("LIBRA_TEST_RESTORE_JOURNAL_UNLINK_FAIL", "1")
        .output()
        .expect("run restore --worktree --merge with journal unlink failpoint");
    assert_eq!(
        out.status.code(),
        Some(0),
        "journal unlink failure must still exit 0; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let content = std::fs::read_to_string(repo.path().join("file")).expect("read restored file");
    assert!(
        content.contains("<<<<<<<"),
        "conflict markers must still be written on journal unlink failure:\n{content}"
    );
}

#[test]
fn restore_issue1041_journal_unlink_failure_warns() {
    let repo = setup_issue1041_resolved_conflict_repo("base\n", "resolved\n");
    let out = base_libra_command(&["restore", "--worktree", "--merge", "file"], repo.path())
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
        .env("LIBRA_TEST_RESTORE_JOURNAL_UNLINK_FAIL", "1")
        .output()
        .expect("run restore --worktree --merge with journal unlink failpoint");
    assert_eq!(out.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("resolve-undo journal was not removed"),
        "stderr must contain warning 'resolve-undo journal was not removed', got:\n{stderr}"
    );
}

#[test]
fn lf08_icase_restore_regression() {
    let repo = super::case_sensitive_tempdir();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo")).expect("mkdir fOo");
    fs::create_dir_all(root.join("foo")).expect("mkdir foo");
    fs::write(root.join("fOo/BAR.txt"), "orig-mixed\n").expect("write fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "orig-lower\n").expect("write foo/BAR.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    fs::write(root.join("fOo/BAR.txt"), "dirty-mixed\n").expect("dirty fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "dirty-lower\n").expect("dirty foo/BAR.txt");

    let out = run_libra_command(&["restore", ":(icase)bar.txt"], &root.join("fOo"));
    assert_cli_success(&out, "restore :(icase)bar.txt from fOo");

    assert_eq!(
        fs::read_to_string(root.join("fOo/BAR.txt")).expect("read fOo/BAR.txt"),
        "orig-mixed\n",
        "fOo/BAR.txt under literal cwd must be restored"
    );
    assert_eq!(
        fs::read_to_string(root.join("foo/BAR.txt")).expect("read foo/BAR.txt"),
        "dirty-lower\n",
        "foo/BAR.txt outside literal cwd must remain untouched"
    );
}

#[cfg(unix)]
#[test]
fn restore_pinned_descriptor_publication_handles_all_modes_and_refuses_symlink_ancestors() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let repo = tempdir().expect("create restore pinned tempdir");
    let root = repo.path();
    let outside = tempdir().expect("create outside tempdir");
    let outside_secret = outside.path().join("plain.txt");
    fs::write(&outside_secret, "outside-untouched\n").expect("write outside secret");

    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("sub")).expect("mkdir sub");
    fs::write(root.join("sub/plain.txt"), "plain v1\n").expect("write plain");
    let script = root.join("sub/run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod +x");
    symlink("plain.txt", root.join("sub/link.txt")).expect("create tracked symlink");
    assert_cli_success(
        &run_libra_command(
            &["add", "sub/plain.txt", "sub/run.sh", "sub/link.txt"],
            root,
        ),
        "add regular, exec, symlink",
    );
    let gitlink_oid = "0123456789abcdef0123456789abcdef01234567";
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--cacheinfo",
                &format!("160000,{gitlink_oid},sub/submod"),
            ],
            root,
        ),
        "add gitlink sub/submod",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "all modes", "--no-verify"], root),
        "commit all modes",
    );

    // 1. Delete `sub` and restore all entry kinds (regular, executable, symlink, gitlink).
    fs::remove_dir_all(root.join("sub")).expect("remove sub");
    let restore_ok = run_libra_command(
        &[
            "restore",
            "--worktree",
            "--source",
            "HEAD",
            "sub/plain.txt",
            "sub/run.sh",
            "sub/link.txt",
            "sub/submod",
        ],
        root,
    );
    assert_cli_success(&restore_ok, "restore all modes via pinned dirfd");
    assert_eq!(
        fs::read_to_string(root.join("sub/plain.txt")).expect("read restored plain"),
        "plain v1\n"
    );
    assert_ne!(
        fs::symlink_metadata(root.join("sub/run.sh"))
            .expect("stat restored script")
            .permissions()
            .mode()
            & 0o111,
        0,
        "restored script must retain executable mode"
    );
    assert!(
        fs::symlink_metadata(root.join("sub/link.txt"))
            .expect("stat restored symlink")
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(root.join("sub/link.txt")).expect("readlink"),
        PathBuf::from("plain.txt")
    );
    let submod_meta = fs::symlink_metadata(root.join("sub/submod")).expect("stat gitlink");
    assert!(submod_meta.is_dir() && !submod_meta.file_type().is_symlink());

    // 2. Replace `sub` with a symlink pointing outside the worktree and verify
    //    `restore` refuses without touching `outside/plain.txt`.
    fs::remove_dir_all(root.join("sub")).expect("remove sub for symlink attack");
    symlink(outside.path(), root.join("sub")).expect("symlink sub -> outside");
    let restore_err = run_libra_command(
        &["restore", "--worktree", "--source", "HEAD", "sub/plain.txt"],
        root,
    );
    assert!(
        !restore_err.status.success(),
        "restore through symlink ancestor must fail closed"
    );
    assert_eq!(
        fs::read_to_string(&outside_secret).expect("read outside secret"),
        "outside-untouched\n",
        "restore must never write through symlink ancestor into outside directory"
    );
}

/// CSR2-15 (#1037 / TC-2624 / `t/t2072-restore-pathspec-file.sh#11`): verify
/// every `--pathspec-from-file` error condition directly against Git 2.56.0:
/// - `--pathspec-from-file=<f> <arg>` and `--pathspec-from-file=<f> -- <arg>`
/// - `--pathspec-file-nul` alone and with positional `<arg>` (no `--pathspec-from-file`)
/// - `--pathspec-from-file=<f> --patch`
/// - 0-byte empty file and 0-byte stdin `-`
/// - empty line (`\n`), empty NUL entry (`\0`), quoted empty (`""\n`),
///   and mid-file empty newline/NUL entries
#[test]
fn restore_pathspec_from_file_error_conditions_tc2624() {
    let root = tempdir().expect("csr2-15 root tempdir");
    let lp = root.path().join("libra");
    let gp = root.path().join("git");
    let aux = root.path().join("aux");
    for d in [&lp, &gp, &aux] {
        std::fs::create_dir_all(d).expect("mkdir");
    }

    init_repo_via_cli(&lp);
    configure_identity_via_cli(&lp);
    std::fs::write(lp.join("fileA"), "baseA\n").expect("write l fileA");
    std::fs::write(lp.join("fileB"), "baseB\n").expect("write l fileB");
    assert_cli_success(&run_libra_command(&["add", "."], &lp), "l add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &lp),
        "l commit",
    );
    std::fs::write(lp.join("fileA"), "dirtyA\n").expect("dirty l fileA");
    std::fs::write(lp.join("fileB"), "dirtyB\n").expect("dirty l fileB");
    let l_index_before = std::fs::read(lp.join(".libra/index")).expect("read l index");

    let run_git = |args: &[&str], stdin: &[u8]| {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args)
            .current_dir(&gp)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn git");
        if let Some(mut sin) = child.stdin.take() {
            use std::io::Write;
            sin.write_all(stdin).expect("write git stdin");
        }
        child.wait_with_output().expect("wait git")
    };
    assert!(run_git(&["init", "-b", "main"], b"").status.success());
    assert!(run_git(&["config", "user.name", "T"], b"").status.success());
    assert!(
        run_git(&["config", "user.email", "t@e"], b"")
            .status
            .success()
    );
    std::fs::write(gp.join("fileA"), "baseA\n").expect("write g fileA");
    std::fs::write(gp.join("fileB"), "baseB\n").expect("write g fileB");
    assert!(run_git(&["add", "."], b"").status.success());
    assert!(
        run_git(&["commit", "-q", "-m", "base"], b"")
            .status
            .success()
    );
    std::fs::write(gp.join("fileA"), "dirtyA\n").expect("dirty g fileA");
    std::fs::write(gp.join("fileB"), "dirtyB\n").expect("dirty g fileB");

    let list_file = aux.join("list.txt");
    let empty_file = aux.join("empty.txt");
    let newline_file = aux.join("newline.txt");
    let nul_file = aux.join("nul.bin");
    let quoted_empty = aux.join("quoted_empty.txt");
    let mid_empty = aux.join("mid_empty.txt");
    let mid_nul = aux.join("mid_nul.bin");
    std::fs::write(&list_file, "fileA\n").expect("write list");
    std::fs::write(&empty_file, b"").expect("write empty");
    std::fs::write(&newline_file, b"\n").expect("write newline");
    std::fs::write(&nul_file, b"\0").expect("write nul");
    std::fs::write(&quoted_empty, b"\"\"\n").expect("write quoted_empty");
    std::fs::write(&mid_empty, b"fileA\n\nfileB\n").expect("write mid_empty");
    std::fs::write(&mid_nul, b"fileA\0\0fileB\0").expect("write mid_nul");

    let flag = |p: &std::path::Path| format!("--pathspec-from-file={}", p.display());
    let assert_untouched = |label: &str| {
        assert_eq!(
            std::fs::read_to_string(lp.join("fileA")).expect("read fileA"),
            "dirtyA\n",
            "{label}: fileA must remain untouched"
        );
        assert_eq!(
            std::fs::read_to_string(lp.join("fileB")).expect("read fileB"),
            "dirtyB\n",
            "{label}: fileB must remain untouched"
        );
        assert_eq!(
            std::fs::read(lp.join(".libra/index")).expect("read index"),
            l_index_before,
            "{label}: index must remain untouched"
        );
    };

    // AC1: `--pathspec-from-file` + positional pathspec (without and with `--`) -> exit 129.
    let list_flag = flag(&list_file);
    for (label, args) in [
        (
            "from-file + positional",
            vec!["restore", &list_flag, "fileA"],
        ),
        (
            "from-file + -- positional",
            vec!["restore", &list_flag, "--", "fileA"],
        ),
    ] {
        let g = run_git(&args, b"");
        assert!(!g.status.success(), "git {label} must fail");
        let l = run_libra_command(&args, &lp);
        assert_eq!(l.status.code(), Some(129), "{label} expected exit 129");
        let stderr = String::from_utf8_lossy(&l.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label}: {stderr}"
        );
        assert!(
            stderr
                .contains("'--pathspec-from-file' and pathspec arguments cannot be used together"),
            "{label}: {stderr}"
        );
        assert_untouched(label);
    }

    // AC2: `--pathspec-file-nul` without `--pathspec-from-file` (alone and with pathspec) -> exit 129.
    for (label, args) in [
        ("file-nul alone", vec!["restore", "--pathspec-file-nul"]),
        (
            "file-nul + positional",
            vec!["restore", "--pathspec-file-nul", "fileA"],
        ),
    ] {
        let g = run_git(&args, b"");
        assert!(!g.status.success(), "git {label} must fail");
        let l = run_libra_command(&args, &lp);
        assert_eq!(l.status.code(), Some(129), "{label} expected exit 129");
        let stderr = String::from_utf8_lossy(&l.stderr);
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label}: {stderr}"
        );
        assert!(
            stderr.contains("the option '--pathspec-file-nul' requires '--pathspec-from-file'"),
            "{label}: {stderr}"
        );
        assert_untouched(label);
    }

    // `--pathspec-from-file` + `--patch` -> exit 129.
    {
        let args = ["restore", &list_flag, "--patch"];
        let g = run_git(&args, b"");
        assert!(!g.status.success());
        let l = run_libra_command(&args, &lp);
        assert_eq!(l.status.code(), Some(129));
        let stderr = String::from_utf8_lossy(&l.stderr);
        assert!(
            stderr.contains("options '--pathspec-from-file' and '--patch' cannot be used together")
        );
        assert_untouched("from-file + --patch");
    }

    // AC3a: 0-byte empty file and 0-byte stdin -> exit 128 matching Git 2.56.0.
    let empty_flag = flag(&empty_file);
    for (label, args) in [
        ("empty file", vec!["restore", &empty_flag]),
        ("empty stdin", vec!["restore", "--pathspec-from-file=-"]),
    ] {
        let g = run_git(&args, b"");
        let l = run_libra_command_with_stdin(&args, &lp, "");
        assert_eq!(
            l.status.code(),
            g.status.code(),
            "{label} exit code must match Git (128)"
        );
        assert_eq!(l.status.code(), Some(128));
        let stderr = String::from_utf8_lossy(&l.stderr);
        assert!(
            stderr.contains("you must specify path(s) to restore"),
            "{label} missing Git diagnostic:\n{stderr}"
        );
        assert_untouched(label);
    }

    // AC3b: empty line, NUL-only, quoted empty, mid-file empty line/NUL -> exit 128 matching Git 2.56.0.
    let newline_flag = flag(&newline_file);
    let nul_flag = flag(&nul_file);
    let quoted_flag = flag(&quoted_empty);
    let mid_empty_flag = flag(&mid_empty);
    let mid_nul_flag = flag(&mid_nul);
    for (label, args) in [
        ("newline only", vec!["restore", &newline_flag]),
        (
            "nul only",
            vec!["restore", &nul_flag, "--pathspec-file-nul"],
        ),
        ("quoted empty", vec!["restore", &quoted_flag]),
        ("mid empty line", vec!["restore", &mid_empty_flag]),
        (
            "mid empty nul",
            vec!["restore", &mid_nul_flag, "--pathspec-file-nul"],
        ),
    ] {
        let g = run_git(&args, b"");
        let l = run_libra_command(&args, &lp);
        assert_eq!(
            l.status.code(),
            g.status.code(),
            "{label} exit code must match Git (128)"
        );
        assert_eq!(l.status.code(), Some(128));
        let stderr = String::from_utf8_lossy(&l.stderr);
        assert!(
            stderr.contains("empty string is not a valid pathspec"),
            "{label} missing Git empty-pathspec diagnostic:\n{stderr}"
        );
        assert_untouched(label);
    }
}

/// CSR2-14 AC1 (`#1008`): `restore` refusing to replace a non-empty worktree
/// directory emits Git's directory-overwrite diagnostic AND preserves the
/// untracked file inside the directory with `LBR-CONFLICT-002`.
#[test]
fn restore_refuses_non_empty_worktree_dir_with_git_diagnostic_csr214() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("item"), "tracked file\n").expect("write item");
    assert_cli_success(&run_libra_command(&["add", "item"], p), "add item");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add item", "--no-verify"], p),
        "commit item",
    );

    std::fs::remove_file(p.join("item")).expect("rm item");
    std::fs::create_dir_all(p.join("item")).expect("mkdir item");
    std::fs::write(p.join("item/precious.txt"), "keep\n").expect("write precious");

    let out = run_libra_command(&["restore", "item"], p);
    assert!(
        !out.status.success(),
        "restore over non-empty dir must fail"
    );
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("Updating the following directories would lose untracked files in them:"),
        "missing Git directory-overwrite diagnostic:\n{stderr}"
    );
    assert!(
        stderr.contains("refusing to replace non-empty worktree directory 'item'"),
        "missing stable worktree dir refusal text:\n{stderr}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("item/precious.txt")).expect("read precious"),
        "keep\n"
    );
}
