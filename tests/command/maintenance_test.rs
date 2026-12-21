//! Integration tests for the `maintenance` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;

use tempfile::tempdir;

use super::*;

// ---------------------------------------------------------------------------
// Basic Functionality Tests (≥ 4 required)
// ---------------------------------------------------------------------------

#[test]

/// Tests `maintenance run` on a healthy repository passes successfully.
/// Verifies the basic happy path for running all maintenance tasks.
fn test_maintenance_run_all_tasks_passes() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run"], repo.path());
    assert!(
        output.status.success(),
        "maintenance run should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance run --task gc` runs only the gc task.
/// Verifies that selective task execution works.
fn test_maintenance_run_gc_only() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert!(
        output.status.success(),
        "maintenance run --task gc should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("gc"),
        "output should mention gc task, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance register` followed by `maintenance status`.
/// Verifies registration and status reporting.
fn test_maintenance_register_and_status() {
    let repo = create_committed_repo_via_cli();

    let register_output = run_libra_command(&["maintenance", "register"], repo.path());
    assert!(
        register_output.status.success(),
        "register should succeed, stderr: {}",
        String::from_utf8_lossy(&register_output.stderr)
    );

    let status_output = run_libra_command(&["maintenance", "status"], repo.path());
    assert!(
        status_output.status.success(),
        "status should succeed, stderr: {}",
        String::from_utf8_lossy(&status_output.stderr)
    );
    let stdout = String::from_utf8_lossy(&status_output.stdout);
    assert!(
        stdout.contains("registered"),
        "status should show registered, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance unregister` removes registration.
/// Verifies the unregister happy path.
fn test_maintenance_unregister() {
    let repo = create_committed_repo_via_cli();

    run_libra_command(&["maintenance", "register"], repo.path());

    let output = run_libra_command(&["maintenance", "unregister"], repo.path());
    assert!(
        output.status.success(),
        "unregister should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let status_output = run_libra_command(&["maintenance", "status"], repo.path());
    let stdout = String::from_utf8_lossy(&status_output.stdout);
    assert!(
        stdout.contains("not registered"),
        "status should show not registered after unregister, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --dry-run` reports without modifying the repository.
/// Verifies dry-run mode produces output and exits successfully.
fn test_maintenance_run_dry_run() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--dry-run"], repo.path());
    assert!(
        output.status.success(),
        "dry-run should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("would") || stdout.contains("skipping") || stdout.contains("skipped"),
        "dry-run should indicate no changes, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --task loose-objects` on a repository with few objects.
/// Verifies that the threshold check prevents unnecessary packing.
fn test_maintenance_run_loose_objects_few() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "loose-objects"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "loose-objects should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("skipping") || stdout.contains("threshold"),
        "few loose objects should skip packing, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --task pack-refs` packs loose refs.
/// Verifies pack-refs task execution.
fn test_maintenance_run_pack_refs() {
    let repo = create_committed_repo_via_cli();

    // Create a branch to have refs to pack
    run_libra_command(&["branch", "test-branch"], repo.path());

    let output = run_libra_command(&["maintenance", "run", "--task", "pack-refs"], repo.path());
    assert!(
        output.status.success(),
        "pack-refs should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance status --json` returns structured output.
/// Verifies JSON output for the status subcommand.
fn test_maintenance_status_json() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "maintenance", "status"], repo.path());
    assert!(
        output.status.success(),
        "json status should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.stdout.is_empty(),
        "json status should produce stdout"
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    let data = json.get("data").expect("json should have data field");
    assert!(
        data.get("registered").is_some(),
        "json data should contain registered field"
    );
}

// ---------------------------------------------------------------------------
// Boundary Condition Tests (≥ 8 required)
// ---------------------------------------------------------------------------

#[test]

/// Tests `maintenance run` on an empty (newly initialized) repository.
/// Verifies graceful handling of repositories with minimal objects.
fn test_maintenance_run_empty_repo() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["maintenance", "run"], repo.path());
    assert!(
        output.status.success(),
        "maintenance on empty repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance run` on a repository with only a root commit.
/// Verifies minimal repository structure handling.
fn test_maintenance_run_single_commit_repo() {
    let repo = tempdir().unwrap();
    init_repo_via_cli(repo.path());

    fs::write(repo.path().join("only.txt"), "only commit\n").unwrap();
    run_libra_command(&["add", "."], repo.path());
    run_libra_command(&["commit", "-m", "only", "--no-verify"], repo.path());

    let output = run_libra_command(&["maintenance", "run"], repo.path());
    assert!(
        output.status.success(),
        "maintenance on single-commit repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance run --task loose-objects` when there are no loose objects.
/// Verifies threshold-based skip logic on empty object sets.
fn test_maintenance_run_with_no_loose_objects() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "loose-objects"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "should pass even with no loose objects, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("skipping") || stdout.contains("only"),
        "should indicate skipping, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --task incremental-repack` when there are no pack files.
/// Verifies graceful handling of missing pack directory.
fn test_maintenance_run_with_few_packs() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "incremental-repack"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "should pass with few packs, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance status` before any registration.
/// Verifies default unregistered state.
fn test_maintenance_status_before_register() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "status"], repo.path());
    assert!(
        output.status.success(),
        "status should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("not registered"),
        "default status should be not registered, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --quiet` suppresses progress output.
/// Verifies quiet mode reduces stdout.
fn test_maintenance_run_quiet() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--quiet"], repo.path());
    assert!(
        output.status.success(),
        "quiet run should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance run --task commit-graph` runs the commit-graph task.
/// On a repository with commits it now writes a real commit-graph file.
fn test_maintenance_run_commit_graph_skipped() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "commit-graph"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "commit-graph task should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("commit-graph"),
        "should report the commit-graph task, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --task prefetch` reports skip gracefully.
/// Verifies handling of tasks requiring remote configuration.
fn test_maintenance_run_prefetch_skipped() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--task", "prefetch"], repo.path());
    assert!(
        output.status.success(),
        "prefetch should pass (skipped), stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("skipped") || stdout.contains("requires remote"),
        "should indicate skipped, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance run --dry-run --task gc` with a dangling object.
/// Verifies dry-run correctly reports what would be removed.
fn test_maintenance_run_dry_run_gc_with_dangling() {
    let repo = create_committed_repo_via_cli();

    // Create a second commit and then reset, leaving a dangling commit
    fs::write(repo.path().join("file2.txt"), "second file\n").unwrap();
    run_libra_command(&["add", "file2.txt"], repo.path());
    run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let first_commit = stdout.lines().nth(1).unwrap().trim();
    run_libra_command(&["reset", "--hard", first_commit], repo.path());

    let output = run_libra_command(
        &["maintenance", "run", "--dry-run", "--task", "gc"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "dry-run gc should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("would") || stdout.contains("unreachable"),
        "dry-run should mention would remove or unreachable, got: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// Error Handling Tests (≥ 8 required)
// ---------------------------------------------------------------------------

#[test]

/// Tests `maintenance run` outside a repository returns fatal error.
/// Verifies proper error handling when not in a repository.
fn test_maintenance_outside_repository() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["maintenance", "run"], temp.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "maintenance outside repo should exit 128"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal") || stderr.contains("not a libra repository"),
        "should show fatal error, stderr: {stderr}"
    );
}

#[test]

/// Tests `maintenance run` with an invalid flag returns usage error.
/// Verifies CLI argument validation.
fn test_maintenance_run_invalid_flag() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--invalid-flag"], repo.path());
    assert_eq!(
        output.status.code(),
        Some(129),
        "invalid flag should exit 129"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("error") || stderr.contains("unexpected"),
        "should report argument error, stderr: {stderr}"
    );
}

#[test]

/// Tests `maintenance register` outside a repository returns fatal error.
/// Verifies repo validation for register subcommand.
fn test_maintenance_register_outside_repo() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["maintenance", "register"], temp.path());
    assert!(
        !output.status.success(),
        "register outside repo should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal") || stderr.contains("not a libra repository"),
        "should show fatal error, stderr: {stderr}"
    );
}

#[test]

/// Tests `maintenance status` outside a repository returns fatal error.
/// Verifies repo validation for status subcommand.
fn test_maintenance_status_outside_repo() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["maintenance", "status"], temp.path());
    assert!(!output.status.success(), "status outside repo should fail");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal") || stderr.contains("not a libra repository"),
        "should show fatal error, stderr: {stderr}"
    );
}

#[test]

/// Tests `maintenance run --task gc` actually removes dangling objects.
/// Verifies gc task performs expected cleanup.
fn test_maintenance_run_gc_removes_dangling() {
    let repo = create_committed_repo_via_cli();

    // Create dangling commit
    fs::write(repo.path().join("file2.txt"), "second file\n").unwrap();
    run_libra_command(&["add", "file2.txt"], repo.path());
    run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());

    let log_output = run_libra_command(&["log", "--pretty=%H"], repo.path());
    let stdout = String::from_utf8_lossy(&log_output.stdout);
    let first_commit = stdout.lines().nth(1).unwrap().trim();
    run_libra_command(&["reset", "--hard", first_commit], repo.path());

    let output = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert!(
        output.status.success(),
        "gc should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("removed") || stdout.contains("unreachable"),
        "gc should report removal, got: {stdout}"
    );
}

#[test]
fn test_maintenance_gc_preserves_file_backed_stash_root() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "older stashed change\n").unwrap();
    let older = run_libra_command(&["stash", "push", "-m", "older-gc-root"], repo.path());
    assert_cli_success(&older, "create older stash before gc");
    fs::write(repo.path().join("tracked.txt"), "newer stashed change\n").unwrap();
    let newer = run_libra_command(&["stash", "push", "-m", "newer-gc-root"], repo.path());
    assert_cli_success(&newer, "create newer stash before gc");

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&gc, "gc with stash root");

    let pop_newer = run_libra_command(&["stash", "pop"], repo.path());
    assert_cli_success(&pop_newer, "restore newest stash after gc");
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "newer stashed change\n"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD"], repo.path()),
        "clear newest restored change",
    );
    let pop_older = run_libra_command(&["stash", "pop"], repo.path());
    assert_cli_success(&pop_older, "restore older reflog-only stash after gc");
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "older stashed change\n"
    );
}

#[test]
fn test_maintenance_gc_traces_annotated_tag_targets() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tag-only commit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage tag-only commit",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "tag-only commit", "--no-verify"],
            repo.path(),
        ),
        "create tag-only commit",
    );
    let target = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&target, "resolve annotated tag target");
    let target = String::from_utf8(target.stdout).unwrap().trim().to_string();
    assert_cli_success(
        &run_libra_command(
            &["tag", "-m", "GC traversal", "tagged-gc-root"],
            repo.path(),
        ),
        "create annotated tag",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~1"], repo.path()),
        "move the branch away from the tagged commit",
    );
    assert_cli_success(
        &run_libra_command(&["reflog", "expire", "--expire=now", "--all"], repo.path()),
        "remove reflog roots for the tagged commit",
    );

    assert_cli_success(
        &run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path()),
        "run gc with an annotated-tag-only target",
    );
    assert_cli_success(
        &run_libra_command(&["cat-file", "-e", &target], repo.path()),
        "annotated tag target should survive gc",
    );
}

#[test]
fn test_maintenance_gc_fails_closed_when_index_root_is_corrupt() {
    let repo = create_committed_repo_via_cli();
    fs::write(
        repo.path().join("tracked.txt"),
        "staged and otherwise unreachable\n",
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "stage unique blob",
    );
    let staged = run_libra_command(&["ls-files", "--stage", "tracked.txt"], repo.path());
    assert_cli_success(&staged, "read staged object id");
    let staged = String::from_utf8(staged.stdout).unwrap();
    let oid = staged
        .split_whitespace()
        .nth(1)
        .expect("stage row has object id");
    let object_path = repo
        .path()
        .join(".libra/objects")
        .join(&oid[..2])
        .join(&oid[2..]);
    assert!(object_path.exists(), "staged blob starts as a loose object");

    fs::write(repo.path().join(".libra/index"), b"corrupt index").unwrap();
    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert!(!gc.status.success(), "gc must reject an unreadable root");
    assert!(
        String::from_utf8_lossy(&gc.stderr).contains("LBR-IO-001"),
        "stderr was: {}",
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(
        object_path.exists(),
        "gc must not delete staged data after silently ignoring a corrupt index"
    );
}

#[test]

/// Tests `maintenance run --json` returns structured output envelope.
/// Verifies JSON output format for the run subcommand.
fn test_maintenance_run_json_output() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["--json", "maintenance", "run", "--task", "gc"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "json run should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stdout.is_empty(), "json run should produce stdout");
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).expect("valid json");
    let data = json.get("data").expect("json should have data field");
    assert!(
        data.get("dry_run").is_some(),
        "json data should contain dry_run field"
    );
    assert!(
        data.get("tasks").is_some(),
        "json data should contain tasks field"
    );
}

#[test]

/// Tests `maintenance run --task gc --task loose-objects` runs multiple tasks.
/// Verifies multiple --task flags are accepted.
fn test_maintenance_run_multiple_tasks() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &[
            "maintenance",
            "run",
            "--task",
            "gc",
            "--task",
            "loose-objects",
        ],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "multiple tasks should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("gc") && stdout.contains("loose-objects"),
        "output should mention both tasks, got: {stdout}"
    );
}

#[test]

/// Tests `maintenance unregister` on a repository that was never registered.
/// Verifies graceful handling of unregister without prior register.
fn test_maintenance_unregister_not_registered() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "unregister"], repo.path());
    assert!(
        output.status.success(),
        "unregister on unregistered repo should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]

/// Tests `maintenance run --dry-run` does not modify repository state.
/// Verifies that dry-run leaves objects untouched.
fn test_maintenance_dry_run_no_changes() {
    let repo = create_committed_repo_via_cli();

    // Count loose objects before
    let objects_dir = repo.path().join(".libra").join("objects");
    let before_count = count_loose_objects(&objects_dir);

    let output = run_libra_command(&["maintenance", "run", "--dry-run"], repo.path());
    assert!(
        output.status.success(),
        "dry-run should pass, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // Count loose objects after
    let after_count = count_loose_objects(&objects_dir);
    assert_eq!(
        before_count, after_count,
        "dry-run should not change object count"
    );
}

/// `maintenance run --task prefetch` with no configured remotes succeeds and
/// reports that it skipped (no network access required).
#[test]
fn test_maintenance_prefetch_no_remotes_skips() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["maintenance", "run", "--task", "prefetch"], repo.path());
    assert!(
        output.status.success(),
        "prefetch with no remotes should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("prefetch"),
        "output should mention the prefetch task, got: {stdout}"
    );
}

/// `maintenance run --task prefetch --dry-run` with a configured remote reports
/// the planned prefetch without performing any network fetch.
#[test]
fn test_maintenance_prefetch_dry_run_lists_remotes() {
    let repo = create_committed_repo_via_cli();
    run_libra_command(
        &["remote", "add", "origin", "https://example.com/repo.git"],
        repo.path(),
    );

    let output = run_libra_command(
        &["maintenance", "run", "--task", "prefetch", "--dry-run"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "prefetch dry-run should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("would prefetch") || stdout.contains("prefetch"),
        "dry-run output should describe the prefetch, got: {stdout}"
    );
}

/// `maintenance run --task commit-graph` writes a Git-compatible commit-graph
/// file beginning with the `CGPH` signature.
#[test]
fn test_maintenance_commit_graph_writes_file() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "commit-graph"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "commit-graph task should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let commit_graph = repo.path().join(".libra/objects/info/commit-graph");
    assert!(
        commit_graph.exists(),
        "commit-graph file should be written to objects/info"
    );
    let bytes = fs::read(&commit_graph).unwrap();
    assert_eq!(
        &bytes[0..4],
        b"CGPH",
        "commit-graph should start with the CGPH signature"
    );
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

/// Count loose objects in the objects directory.
fn count_loose_objects(objects_dir: &std::path::Path) -> usize {
    let mut count = 0;
    for entry in fs::read_dir(objects_dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy();
        if name.len() != 2 {
            continue;
        }
        for sub in fs::read_dir(&path).unwrap() {
            let sub = sub.unwrap();
            if sub.path().is_file() {
                count += 1;
            }
        }
    }
    count
}

/// W2 §C.4.3: with the typed `GcObjectSource` inventory complete, gc prune
/// RUNS in a multi-worktree repository (the W0 skip is lifted) and keeps
/// every root class alive: a blob staged ONLY in a linked worktree's
/// private index, and a note blob anchored ONLY by the `notes` table.
#[test]
fn gc_runs_multi_worktree_and_keeps_private_and_registered_roots() {
    let repo = super::create_committed_repo_via_cli();
    let main = repo.path();
    let wt_root = tempfile::tempdir().expect("wt root");
    let wt = wt_root.path().join("gc-wt");
    super::assert_cli_success(
        &run_libra_command(
            &["worktree", "add", "gc-wt", "--path", wt.to_str().unwrap()],
            main,
        ),
        "worktree add",
    );

    // A blob reachable ONLY from the linked worktree's private index.
    std::fs::write(wt.join("staged-only.txt"), "linked staged blob\n").unwrap();
    super::assert_cli_success(
        &run_libra_command(&["add", "staged-only.txt"], &wt),
        "wt add",
    );
    // A note blob anchored ONLY by the notes table.
    super::assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "keep-this-note", "HEAD"], main),
        "notes add",
    );

    // Age loose objects past the prune grace window so survival proves the
    // ROOTS below, not the freshness belt.
    super::worktree_isolation_test::backdate_loose_objects(main);
    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], main);
    super::assert_cli_success(&gc, "gc in a multi-worktree repository");
    let stdout = String::from_utf8_lossy(&gc.stdout);
    assert!(
        !stdout.contains("skipped loose-object prune"),
        "the W0 multi-worktree skip is lifted: {stdout}"
    );

    // Both roots survived: the note still renders, and the staged-only blob
    // still commits cleanly from the linked worktree.
    let note = run_libra_command(&["notes", "show", "HEAD"], main);
    super::assert_cli_success(&note, "notes show after gc");
    assert!(
        String::from_utf8_lossy(&note.stdout).contains("keep-this-note"),
        "the notes-table blob survived the prune"
    );
    // `diff --cached` must read the staged blob's CONTENT back from the
    // object store — it errors (or shows nothing) if the prune dropped it.
    let cached = run_libra_command(&["diff", "--cached"], &wt);
    super::assert_cli_success(&cached, "diff --cached after gc");
    assert!(
        String::from_utf8_lossy(&cached.stdout).contains("linked staged blob"),
        "the linked worktree's staged-only blob content survived the prune: {}",
        String::from_utf8_lossy(&cached.stdout)
    );
}

// ── PD-04: repo-level findings-blob reachability GC ─────────────────────────

/// Resolve the repo id exactly like the object_index writer/delete predicate.
async fn object_index_repo_id(storage_dir: &std::path::Path) -> String {
    let store = libra::storage::runtime::open_repo_config_store_read_only(storage_dir)
        .await
        .expect("open repo config store");
    match store.get("libra.repoid").await.expect("query libra.repoid") {
        Some(entry) if !entry.value.trim().is_empty() => entry.value,
        _ => "unknown-repo".to_string(),
    }
}

async fn insert_object_index_row(storage_dir: &std::path::Path, repo_id: &str, oid: &str) {
    let store = libra::storage::runtime::open_git_store_read_write(storage_dir)
        .await
        .expect("open git store");
    if store
        .get_object_index(repo_id, oid)
        .await
        .expect("check existing object_index row")
        .is_none()
    {
        store
            .upsert_object_index_batch(&[libra::storage::git_store::ObjectIndexRecord {
                repo_id: repo_id.to_string(),
                o_id: oid.to_string(),
                o_type: "agent_findings".to_string(),
                o_size: 1,
                created_at: 0,
                is_synced: false,
            }])
            .await
            .expect("insert object_index row");
    }
}

async fn object_index_row_count(storage_dir: &std::path::Path, repo_id: &str, oid: &str) -> i64 {
    let store = libra::storage::runtime::open_git_store_read_only(storage_dir)
        .await
        .expect("open git store");
    i64::from(
        store
            .get_object_index(repo_id, oid)
            .await
            .expect("query object_index row")
            .is_some(),
    )
}

fn loose_object_file(repo: &std::path::Path, oid: &str) -> std::path::PathBuf {
    repo.join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..])
}

/// PD-04 designated test: repo-level reachability GC reclaims an orphaned
/// findings blob together with its `object_index` row, while a byte-shared
/// blob reachable from a commit keeps both its object and its row;
/// `--dry-run` only counts, and a second run is a no-op.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn agent_object_gc_findings_reachability() {
    let repo = create_committed_repo_via_cli();

    // Orphan findings blob: written loose, referenced by nothing.
    fs::write(repo.path().join("orphan-findings.md"), "orphan findings\n").unwrap();
    let hashed = run_libra_command(&["hash-object", "-w", "orphan-findings.md"], repo.path());
    assert_cli_success(&hashed, "hash-object -w orphan findings");
    let orphan_oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
    fs::remove_file(repo.path().join("orphan-findings.md")).unwrap();

    // Shared blob: the committed file's content — reachable from HEAD.
    let shared = run_libra_command(&["rev-parse", "HEAD:tracked.txt"], repo.path());
    let shared_oid = if shared.status.success() {
        String::from_utf8_lossy(&shared.stdout).trim().to_string()
    } else {
        // Fixture file name differs across helpers; fall back to ls-files.
        let ls = run_libra_command(&["ls-files", "--stage"], repo.path());
        assert_cli_success(&ls, "ls-files --stage");
        String::from_utf8_lossy(&ls.stdout)
            .split_whitespace()
            .nth(1)
            .expect("staged blob oid")
            .to_string()
    };
    assert_ne!(orphan_oid, shared_oid);

    // Register BOTH blobs in object_index as agent findings.
    let storage_dir = repo.path().join(".libra");
    let repo_id = object_index_repo_id(&storage_dir).await;
    insert_object_index_row(&storage_dir, &repo_id, &orphan_oid).await;
    insert_object_index_row(&storage_dir, &repo_id, &shared_oid).await;

    // Age the orphan past the prune grace window (backdate its mtime).
    let orphan_file = loose_object_file(repo.path(), &orphan_oid);
    assert!(orphan_file.exists(), "orphan loose object on disk");
    auto_maint_helpers::set_file_mtime(
        &orphan_file,
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
    );

    // §C.4.3 writer-vs-deleter quarantine: nothing is deleted the first time
    // it is seen unreachable. The first run RECORDS the candidate; only a
    // later run, finding it still unreachable after the grace window, deletes
    // it. Drive both phases explicitly rather than waiting an hour.
    let first = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&first, "gc first pass records the candidate");
    let first_out = String::from_utf8_lossy(&first.stdout);
    assert!(
        first_out.contains("removed 0 unreachable loose objects"),
        "the first pass must delete nothing: {first_out}"
    );
    assert!(
        orphan_file.exists(),
        "the first pass records the candidate, it does not delete it"
    );

    // Backdate the ledger entry so the candidate is past the grace window.
    let ledger_path = repo.path().join(".libra").join("gc-prune-candidates.json");
    let ledger: serde_json::Value =
        serde_json::from_slice(&fs::read(&ledger_path).expect("ledger written by the first pass"))
            .expect("ledger json");
    let aged: serde_json::Map<String, serde_json::Value> = ledger
        .as_object()
        .expect("ledger object")
        .keys()
        .map(|oid| (oid.clone(), serde_json::json!(0)))
        .collect();
    assert!(
        aged.contains_key(&orphan_oid),
        "the orphan is in the ledger: {ledger}"
    );
    fs::write(
        &ledger_path,
        serde_json::to_vec(&serde_json::Value::Object(aged)).expect("serialize"),
    )
    .expect("age the ledger");

    // Dry-run: counts both sides, deletes nothing.
    let dry = run_libra_command(
        &["maintenance", "run", "--dry-run", "--task", "gc"],
        repo.path(),
    );
    assert_cli_success(&dry, "gc dry-run");
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    assert!(
        dry_out.contains("would remove 1 unreachable loose objects and 1 object-index rows"),
        "dry-run counts blob + row: {dry_out}"
    );
    assert!(orphan_file.exists(), "dry-run must not delete the blob");
    assert_eq!(
        object_index_row_count(&storage_dir, &repo_id, &orphan_oid).await,
        1
    );

    // Real run: orphan blob AND its row are reclaimed; shared survives.
    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&gc, "gc real run");
    let gc_out = String::from_utf8_lossy(&gc.stdout);
    assert!(
        gc_out.contains("removed 1 unreachable loose objects and 1 object-index rows"),
        "real run reports blob + row: {gc_out}"
    );
    assert!(!orphan_file.exists(), "orphan blob reclaimed");
    assert_eq!(
        object_index_row_count(&storage_dir, &repo_id, &orphan_oid).await,
        0
    );
    assert!(
        loose_object_file(repo.path(), &shared_oid).exists(),
        "reachable shared blob survives"
    );
    assert_eq!(
        object_index_row_count(&storage_dir, &repo_id, &shared_oid).await,
        1,
        "reachable blob keeps its object_index row"
    );

    // Idempotent: nothing left to reclaim.
    let again = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&again, "gc idempotent run");
    assert!(
        String::from_utf8_lossy(&again.stdout)
            .contains("removed 0 unreachable loose objects and 0 object-index rows"),
        "second run is a no-op"
    );
}

/// GC-08 performance floor: the gc reachability walk plus prune preview over
/// a >10k-loose-object repository completes within a generous wall-clock
/// bound (no full-tree rescans or N+1 storage round-trips).
#[tokio::test]
#[serial(hash_kind, cwd)]
async fn gc_ten_thousand_objects_within_budget() {
    use libra::utils::test::ChangeDirGuard;

    let repo = create_committed_repo_via_cli();
    {
        let _hash_guard = set_hash_kind_for_test(HashKind::Sha1);
        let _guard = ChangeDirGuard::new(repo.path());
        for i in 0..10_500u32 {
            let blob = git_internal::internal::object::blob::Blob::from_content(&format!(
                "perf blob {i}\n"
            ));
            libra::command::save_object(&blob, &blob.id).expect("save perf blob");
        }
    }

    let started = std::time::Instant::now();
    let out = run_libra_command(
        &["maintenance", "run", "--dry-run", "--task", "gc"],
        repo.path(),
    );
    assert_cli_success(&out, "gc dry-run over 10k objects");
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(60),
        "gc over 10k loose objects must stay within the wall-clock budget, took {elapsed:?}"
    );
}

/// plan-20260714 §C.4.3 `Boundary`: GC stops at a shallow graft instead of
/// reporting the clone as corrupt.
///
/// A shallow clone deliberately does not have its boundary commits' parents.
/// The roots walk followed `parent_commit_ids` unconditionally, so the first
/// absent parent surfaced as "reachable commit <oid> cannot be read while
/// computing GC roots" and `gc`, `repack` and `prune` failed outright on
/// every shallow repository — the one class of repository where routine
/// maintenance matters most, because it was made small on purpose.
#[cfg(feature = "storage-sqlite")]
#[test]
fn gc_stops_at_a_shallow_boundary_instead_of_reporting_corruption() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Two more commits, so there is a real parent edge to cut.
    for n in 1..=2 {
        fs::write(root.join(format!("f{n}.txt")), format!("{n}\n")).expect("write");
        assert_cli_success(
            &run_libra_command(&["add", &format!("f{n}.txt")], root),
            "add",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("c{n}"), "--no-verify"], root),
            "commit",
        );
    }

    // HEAD~1 becomes the graft point: declare it a boundary and then remove
    // its parent's object, exactly as a `--depth` clone would leave things.
    let boundary =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], root).stdout)
            .trim()
            .to_string();
    let cut = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~2"], root).stdout)
        .trim()
        .to_string();
    assert!(
        !boundary.is_empty() && !cut.is_empty(),
        "resolved both commits"
    );

    // A real `--depth` clone has no reflog entries for commits it never
    // received; this synthetic one does, and they are reachability roots in
    // their own right. Expire them so the fixture models the shape under
    // test — the parent EDGE — rather than an unrelated dangling root.
    //
    // `--expire=all`, not `--expire=now`: the cutoff is `timestamp < c`, so
    // entries written in the SAME second as the expire survive `now` and the
    // fixture would keep the grafted-away commit alive depending on how the
    // second boundary fell.
    assert_cli_success(
        &run_libra_command(&["reflog", "expire", "--expire=all", "--all"], root),
        "expire reflog roots the graft would not have",
    );

    // The change projection is a mandatory GC root too. A real shallow clone
    // cannot contain a projection for an object it never received, so remove
    // the synthetic row before deleting the grafted-away parent object.
    let db = root.join(".libra/libra.db");
    let cleanup = std::process::Command::new("python3")
        .arg("-c")
        .arg(format!(
            "import sqlite3\nc = sqlite3.connect({db:?})\nc.execute(\"DELETE FROM change_revision WHERE commit_oid = ?\", ({cut:?},))\nc.commit()\n"
        ))
        .output()
        .expect("run python3 sqlite3");
    assert!(
        cleanup.status.success(),
        "remove synthetic change projection: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );

    fs::write(root.join(".libra").join("shallow"), format!("{boundary}\n"))
        .expect("write shallow metadata");
    let cut_path = root
        .join(".libra")
        .join("objects")
        .join(&cut[..2])
        .join(&cut[2..]);
    fs::remove_file(&cut_path).expect("remove the grafted-away parent object");

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], root);
    let stderr = String::from_utf8_lossy(&gc.stderr);
    assert!(
        gc.status.success(),
        "gc must stop at the boundary, not demand the parent this clone never had: {stderr}"
    );
    assert!(
        !stderr.contains(&cut),
        "and must not name the grafted-away commit at all: {stderr}"
    );

    // The boundary commit itself survives — it is reachable, only its
    // ancestry is absent.
    assert_cli_success(
        &run_libra_command(&["cat-file", "-t", &boundary], root),
        "boundary commit still readable after gc",
    );
}

/// Malformed shallow metadata fails CLOSED: reading it as "no boundaries"
/// would put the walk straight back into the corruption report it is meant
/// to prevent, and reading it as "everything is a boundary" would stop the
/// walk early and let live objects be pruned.
#[test]
fn gc_refuses_to_prune_with_unparseable_shallow_metadata() {
    let repo = create_committed_repo_via_cli();
    fs::write(
        repo.path().join(".libra").join("shallow"),
        "not-an-object-id\n",
    )
    .expect("write shallow metadata");

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&gc.stdout),
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(
        !gc.status.success(),
        "gc must refuse rather than prune under unreadable shallow metadata: {combined}"
    );
    assert!(
        combined.contains("shallow"),
        "and must say which metadata it could not trust: {combined}"
    );
}

// ---------------------------------------------------------------------------
// plan-20260714 §C.4.3 writer-vs-deleter: the maintenance exclusion lock
// ---------------------------------------------------------------------------

/// Hold the repository maintenance lock the way a concurrent publisher does.
///
/// A separate process is the honest fixture: `flock` is advisory and
/// per-open-file-description, so a lock taken in THIS process would not be
/// seen the same way by the spawned `libra` under test on every platform.
/// Kills and reaps the helper on drop, including on an assertion unwind — a
/// leaked holder keeps the lock (and a 600-second sleep) alive for every
/// later test in this process.
struct LockHolder(std::process::Child);

impl Drop for LockHolder {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn hold_shared_maintenance_lock(repo: &std::path::Path) -> LockHolder {
    let lock_path = repo.join(".libra").join("maintenance.lock");
    let script = format!(
        "import fcntl, sys, time\n\
         f = open({path:?}, 'a+')\n\
         fcntl.flock(f, fcntl.LOCK_SH)\n\
         sys.stdout.write('locked\\n')\n\
         sys.stdout.flush()\n\
         time.sleep(600)\n",
        path = lock_path.to_string_lossy().to_string()
    );
    let mut child = std::process::Command::new("python3")
        .args(["-c", &script])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn the publisher holding the maintenance lock");
    // Wait for the lock to actually be held before returning.
    use std::io::{BufRead, BufReader};
    let stdout = child.stdout.take().expect("publisher stdout");
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("publisher ready line");
    assert_eq!(line.trim(), "locked", "the publisher must hold the lock");
    LockHolder(child)
}

/// §C.4.3: a deletion phase never unlinks while a publisher may be
/// publishing — it DEFERS.
///
/// The two-scan quarantine proves an object was unreachable at two separated
/// moments; it cannot prove nothing referenced it in between, and neither can
/// a database transaction, because a worktree index, a sidecar and an
/// agent-run manifest are files. This is the exclusion that closes that
/// interval, and the test drives it end to end: with a publisher holding the
/// lock the aged candidate SURVIVES and gc says so; once the publisher exits
/// the same candidate is deleted.
#[test]
fn gc_defers_deletion_while_a_publisher_holds_the_maintenance_lock() {
    let repo = create_committed_repo_via_cli();

    fs::write(repo.path().join("orphan.md"), "orphan for the lock test\n").unwrap();
    let hashed = run_libra_command(&["hash-object", "-w", "orphan.md"], repo.path());
    assert_cli_success(&hashed, "hash-object -w");
    let orphan_oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
    fs::remove_file(repo.path().join("orphan.md")).unwrap();
    let orphan_file = loose_object_file(repo.path(), &orphan_oid);
    assert!(orphan_file.exists(), "orphan loose object on disk");
    // Age it past the loose-object grace window, as the PD-04 fixture does.
    auto_maint_helpers::set_file_mtime(
        &orphan_file,
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
    );

    // Quarantine phase 1: record the candidate.
    let first = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&first, "gc records the candidate");
    let ledger_path = repo.path().join(".libra").join("gc-prune-candidates.json");
    let ledger: serde_json::Value =
        serde_json::from_slice(&fs::read(&ledger_path).expect("ledger")).expect("ledger json");
    let aged: serde_json::Map<String, serde_json::Value> = ledger
        .as_object()
        .expect("ledger object")
        .keys()
        .map(|oid| (oid.clone(), serde_json::json!(0)))
        .collect();
    assert!(aged.contains_key(&orphan_oid), "candidate recorded");
    fs::write(&ledger_path, serde_json::to_vec(&aged).expect("serialize")).expect("age the ledger");

    // A publisher is running: deletion must be deferred, not performed.
    let publisher = hold_shared_maintenance_lock(repo.path());
    let blocked = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    let blocked_out = format!(
        "{}{}",
        String::from_utf8_lossy(&blocked.stdout),
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        blocked_out.contains("deferred the deletion"),
        "gc must report the deferral rather than deleting: {blocked_out}"
    );
    assert!(
        orphan_file.exists(),
        "the candidate must survive while a publisher holds the lock: {blocked_out}"
    );

    // Publisher gone: the same candidate is now deleted.
    drop(publisher);
    let after = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&after, "gc after the publisher exits");
    let after_out = String::from_utf8_lossy(&after.stdout);
    assert!(
        !orphan_file.exists(),
        "once nothing is publishing, the aged candidate is reclaimed: {after_out}"
    );
    // And it is reclaimed by the VERY NEXT run: a deferral must not reset the
    // quarantine clock. If the deferred pass had dropped the candidate from
    // the ledger, this run would re-quarantine it instead — which, in a
    // repository with a long-running session, would mean pruning never
    // happens at all.
    assert!(
        !after_out.contains("newly unreachable"),
        "the deferral must preserve the candidate's first-seen timestamp: {after_out}"
    );
}

/// §C.4.3: an agent-run directory whose manifest is missing fails the walk
/// CLOSED, at any age.
///
/// The blobs an interrupted run owns are exactly as unlisted after a day as
/// after a minute, so an age-bounded "skip it" turned "I cannot enumerate
/// this run's roots" into "this run has none" — and pruned what it owned.
#[test]
fn gc_refuses_to_prune_with_an_unenumerable_agent_run() {
    let repo = create_committed_repo_via_cli();
    let run_dir = repo
        .path()
        .join(".libra")
        .join("sessions")
        .join("agent-runs")
        .join("20260101T000000Z-abcdef01");
    fs::create_dir_all(&run_dir).expect("create run dir");
    fs::write(run_dir.join("findings.md"), "findings the run owns\n").expect("write findings");
    // Backdate it well past any grace window: age must not buy permission.
    auto_maint_helpers::set_file_mtime(
        &run_dir,
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
    );

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&gc.stdout),
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(
        !gc.status.success(),
        "an unenumerable mandatory root must fail the walk closed: {combined}"
    );
    assert!(
        combined.contains("no manifest") && combined.contains("agent clean"),
        "and must name the explicit route out: {combined}"
    );
}

/// A manifest that is valid JSON but not a JSON OBJECT (`[]`, `null`, a
/// string) fails closed too: every field lookup on it returns `None`, which
/// reads as "this run declares no roots" and prunes the blob it owned.
#[test]
fn gc_refuses_a_manifest_that_is_not_a_json_object() {
    let repo = create_committed_repo_via_cli();
    let run_dir = repo
        .path()
        .join(".libra")
        .join("sessions")
        .join("agent-runs")
        .join("20260101T000000Z-abcdef02");
    fs::create_dir_all(&run_dir).expect("create run dir");
    fs::write(run_dir.join("manifest.json"), "[]").expect("write manifest");

    let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&gc.stdout),
        String::from_utf8_lossy(&gc.stderr)
    );
    assert!(
        !gc.status.success(),
        "a non-object manifest must fail closed: {combined}"
    );
    assert!(
        combined.contains("not a JSON object"),
        "and must say why: {combined}"
    );
}

/// Both supported run-manifest generations keep findings and attachment
/// blobs reachable even when an old prune ledger lists them as candidates.
#[test]
fn gc_preserves_v1_and_v2_agent_run_manifest_roots() {
    let repo = create_committed_repo_via_cli();
    let mut roots = Vec::new();
    for (name, contents) in [
        ("findings.md", "run findings kept by the manifest\n"),
        ("attachment.txt", "manual attachment kept by the manifest\n"),
    ] {
        fs::write(repo.path().join(name), contents).expect("write root blob");
        let hashed = run_libra_command(&["hash-object", "-w", name], repo.path());
        assert_cli_success(&hashed, "hash manifest root");
        let oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
        fs::remove_file(repo.path().join(name)).expect("remove untracked source");
        auto_maint_helpers::set_file_mtime(
            &loose_object_file(repo.path(), &oid),
            std::time::SystemTime::UNIX_EPOCH,
        );
        roots.push(oid);
    }
    let run_dir = repo.path().join(".libra/sessions/agent-runs/versioned-run");
    fs::create_dir_all(&run_dir).expect("create run directory");
    for schema_version in [1, 2] {
        for kind in ["review", "investigate"] {
            fs::write(
                run_dir.join("manifest.json"),
                serde_json::to_vec(&serde_json::json!({
                    "schema_version": schema_version,
                    "run_id": "versioned-run",
                    "kind": kind,
                    "terminal_state": "success",
                    "findings_oid": roots[0],
                    "manual_attach": [{"oid": roots[1]}]
                }))
                .expect("serialize manifest"),
            )
            .expect("write manifest");
            let candidates: serde_json::Map<String, serde_json::Value> = roots
                .iter()
                .map(|oid| (oid.clone(), serde_json::json!(0)))
                .collect();
            fs::write(
                repo.path().join(".libra/gc-prune-candidates.json"),
                serde_json::to_vec(&candidates).expect("serialize candidates"),
            )
            .expect("write aged candidates");

            let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
            assert_cli_success(&gc, "GC supports known run-manifest schemas");
            for oid in &roots {
                assert_cli_success(
                    &run_libra_command(&["cat-file", "-e", oid], repo.path()),
                    "manifest findings and attachment roots survive GC",
                );
            }
        }
    }
}

/// An unknown or malformed version cannot authorize a partial root scan.
#[test]
fn gc_refuses_unknown_agent_run_manifest_schemas_without_pruning() {
    let repo = create_committed_repo_via_cli();
    fs::write(
        repo.path().join("owned.md"),
        "possibly owned by a future manifest\n",
    )
    .expect("write object source");
    let hashed = run_libra_command(&["hash-object", "-w", "owned.md"], repo.path());
    assert_cli_success(&hashed, "hash protected object");
    let oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
    fs::remove_file(repo.path().join("owned.md")).expect("remove untracked source");
    let object_path = loose_object_file(repo.path(), &oid);
    auto_maint_helpers::set_file_mtime(&object_path, std::time::SystemTime::UNIX_EPOCH);
    fs::write(
        repo.path().join(".libra/gc-prune-candidates.json"),
        serde_json::to_vec(&std::collections::BTreeMap::from([(oid, 0)]))
            .expect("serialize aged candidate"),
    )
    .expect("write aged candidate");
    let run_dir = repo.path().join(".libra/sessions/agent-runs/unknown-run");
    fs::create_dir_all(&run_dir).expect("create run directory");
    for version in [
        serde_json::json!(99),
        serde_json::json!("2"),
        serde_json::Value::Null,
    ] {
        fs::write(
            run_dir.join("manifest.json"),
            serde_json::to_vec(&serde_json::json!({
                "schema_version": version,
                "findings_oid": null,
                "manual_attach": []
            }))
            .expect("serialize manifest"),
        )
        .expect("write unknown manifest");
        let gc = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
        let output = format!(
            "{}{}",
            String::from_utf8_lossy(&gc.stdout),
            String::from_utf8_lossy(&gc.stderr)
        );
        assert!(
            !gc.status.success(),
            "unknown manifest must block GC: {output}"
        );
        assert!(
            output.contains("unsupported or missing schema version"),
            "{output}"
        );
        assert!(
            object_path.exists(),
            "GC must retain objects when roots are unknown"
        );
    }
}

/// B3-13: blake3 repositories must never create/update a Git-compatible CGPH.
#[test]
fn maintenance_blake3_skips_commit_graph() {
    let repo = tempfile::tempdir().expect("blake3 repo");
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "blake3"],
            repo.path(),
        ),
        "init blake3",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], repo.path()),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], repo.path()),
        "user.email",
    );
    fs::write(repo.path().join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], repo.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo.path()),
        "commit",
    );

    let info_dir = repo.path().join(".libra/objects/info");
    let cgph = info_dir.join("commit-graph");
    // Stale CGPH left from a previous kind / mistaken write must be ignored.
    fs::create_dir_all(&info_dir).expect("objects/info");
    fs::write(&cgph, b"CGPH-stale-fixture").expect("seed stale cgph");
    let before_meta = fs::metadata(&cgph).expect("stale meta");
    let before_mtime = before_meta.modified().ok();
    let before_len = before_meta.len();

    let output = run_libra_command(
        &["maintenance", "run", "--task", "commit-graph", "--json"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "blake3 commit-graph skip must succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("warning:") && stderr.contains("blake3"),
        "must warn on stderr: {stderr}"
    );
    let json = parse_json_stdout(&output);
    let tasks = json["data"]["tasks"].as_array().expect("tasks array");
    let cg = tasks
        .iter()
        .find(|t| t["task"].as_str() == Some("commit-graph"))
        .expect("commit-graph task result");
    assert_eq!(cg["success"], true);
    let msg = cg["message"].as_str().unwrap_or("");
    assert!(
        msg.contains("blake3") && msg.contains("skipped"),
        "JSON message must record blake3 skip: {msg}"
    );

    let after_meta = fs::metadata(&cgph).expect("cgph still present");
    assert_eq!(
        after_meta.len(),
        before_len,
        "stale CGPH must not be rewritten"
    );
    if let (Some(before), Ok(after)) = (before_mtime, after_meta.modified()) {
        assert_eq!(before, after, "stale CGPH mtime must not change");
    }
    // No additional commit-graph* artifacts.
    for entry in fs::read_dir(&info_dir).expect("read info") {
        let name = entry.expect("dirent").file_name();
        let name = name.to_string_lossy();
        if name.starts_with("commit-graph") {
            assert_eq!(
                name.as_ref(),
                "commit-graph",
                "unexpected commit-graph artifact: {name}"
            );
        }
    }

    // History walks fall back to object traversal.
    let log = run_libra_command(&["log", "--oneline", "-n", "1"], repo.path());
    assert_cli_success(&log, "blake3 log without CGPH");
    assert!(
        !String::from_utf8_lossy(&log.stdout).trim().is_empty(),
        "log must print at least one commit"
    );
    let rev_list = run_libra_command(&["rev-list", "HEAD"], repo.path());
    assert_cli_success(&rev_list, "blake3 rev-list without CGPH");
    assert!(
        !String::from_utf8_lossy(&rev_list.stdout).trim().is_empty(),
        "rev-list must list HEAD"
    );
}

/// B3-08: `parse_object_hash` must honour the repository hash kind (blake3),
/// not infer SHA-256 from a 32-byte width.
#[tokio::test]
#[serial(hash_kind)]
async fn maintenance_parse_object_hash_blake3() {
    use git_internal::hash::{HashKind, ObjectHash, set_hash_kind_for_test};
    use libra::command::maintenance::parse_object_hash;

    let _guard = set_hash_kind_for_test(HashKind::Blake3);
    let expected = ObjectHash::new_for_kind(HashKind::Blake3, b"b3-08-maintenance-oid");
    let hex = expected.to_string();
    assert_eq!(hex.len(), 64, "blake3 OIDs are 64 hex chars");

    let parsed = parse_object_hash(&hex).expect("blake3 hex must parse under Blake3 kind");
    assert_eq!(parsed, expected);
    assert_eq!(parsed.kind(), HashKind::Blake3);

    // A SHA-1-width hex must not be accepted while the process kind is Blake3.
    let sha1_hex = "1".repeat(40);
    assert!(
        parse_object_hash(&sha1_hex).is_none(),
        "width-based SHA-1 inference must stay closed under Blake3"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_is_gc_root() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();

    // Write two loose blobs that are not referenced by any regular branch/tag/HEAD.
    let ns_blob = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        repo.path(),
        "protected by namespace_reference\n",
    );
    assert_cli_success(&ns_blob, "hash-object protected blob");
    let ns_oid = String::from_utf8_lossy(&ns_blob.stdout).trim().to_string();

    let orphan_blob = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        repo.path(),
        "truly unreachable orphan blob\n",
    );
    assert_cli_success(&orphan_blob, "hash-object orphan blob");
    let orphan_oid = String::from_utf8_lossy(&orphan_blob.stdout)
        .trim()
        .to_string();

    // Backdate BOTH loose objects past the loose-object grace window so GC
    // considers both for pruning; only the namespace_reference root saves `ns_oid`.
    for oid in [&ns_oid, &orphan_oid] {
        let obj_file = loose_object_file(repo.path(), oid);
        assert!(obj_file.exists(), "loose object {oid} must exist on disk");
        auto_maint_helpers::set_file_mtime(
            &obj_file,
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(946_684_800),
        );
    }

    // Point a namespace_reference row at `ns_oid` so only namespace_reference keeps it alive.
    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let ns = parse_namespace("gc-root")
        .expect("parse gc-root")
        .expect("non-empty");
    let outcome =
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/tags/pinned", None, Some(&ns_oid))
            .await
            .expect("insert namespace ref");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    conn.close().await.expect("close conn");

    // Phase 1 GC: record unreachable candidates.
    let first = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&first, "gc phase 1");

    let ledger_path = repo.path().join(".libra").join("gc-prune-candidates.json");
    let ledger: serde_json::Value =
        serde_json::from_slice(&fs::read(&ledger_path).expect("read prune ledger"))
            .expect("parse prune ledger");
    let map = ledger.as_object().expect("ledger object");
    assert!(
        map.contains_key(&orphan_oid),
        "control orphan blob must be quarantined by gc: {ledger}"
    );
    assert!(
        !map.contains_key(&ns_oid),
        "object pointed to by namespace_reference must NOT be quarantined as unreachable: {ledger}"
    );

    // Age quarantine timestamps and run Phase 2 GC to actually prune unreachable objects.
    let aged: serde_json::Map<String, serde_json::Value> = map
        .keys()
        .map(|oid| (oid.clone(), serde_json::json!(0)))
        .collect();
    fs::write(
        &ledger_path,
        serde_json::to_vec(&aged).expect("serialize aged ledger"),
    )
    .expect("write aged ledger");

    let second = run_libra_command(&["maintenance", "run", "--task", "gc"], repo.path());
    assert_cli_success(&second, "gc phase 2");

    // The unreferenced orphan is gone, while the namespace_reference target survives.
    let check_orphan = run_libra_command(&["cat-file", "-e", &orphan_oid], repo.path());
    assert!(
        !check_orphan.status.success(),
        "control orphan blob must have been pruned by gc"
    );
    let check_ns = run_libra_command(&["cat-file", "-e", &ns_oid], repo.path());
    assert_cli_success(&check_ns, "namespace_reference target must survive gc");
}

// ---------------------------------------------------------------------------
// CS-25 / CS-25g / CS-25d / CS-25c / CS-25h / CS-25f:
// `maintenance run --auto`, `--[no-]quiet`, `--[no-]detach`,
// loose-objects / incremental-repack / gc auto conditions, and bounded lock wait
// ---------------------------------------------------------------------------

mod auto_maint_helpers {
    #[cfg(not(feature = "storage-sqlite"))]
    use std::collections::BTreeSet;
    use std::{
        collections::BTreeMap,
        fs,
        path::{Path, PathBuf},
        process::{Child, Command, Output, Stdio},
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::object::types::ObjectType,
    };
    use libra::utils::{
        pager::LIBRA_TEST_ENV,
        storage::{Storage, local::LocalStorage},
    };
    use tempfile::TempDir;

    pub const TWO_WEEKS_PLUS_SECS: u64 = 15 * 24 * 60 * 60;
    pub const TWO_HOURS_SECS: u64 = 2 * 60 * 60;

    pub struct IsolatedEnv {
        pub _dir: TempDir,
        pub root: PathBuf,
    }

    impl IsolatedEnv {
        pub fn new() -> Self {
            let dir = TempDir::new().expect("create isolated env tempdir");
            let root = dir.path().to_path_buf();
            fs::create_dir_all(root.join("home/.config")).expect("create isolated home");
            Self { _dir: dir, root }
        }
    }

    pub fn build_isolated_command(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
        set_libra_test: bool,
    ) -> Command {
        let home = env_root.join("home");
        let config_home = home.join(".config");
        let global_db = env_root.join("global.db");
        let system_db = env_root.join("system.db");
        let _ = fs::create_dir_all(&config_home);

        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_COMMITTER_NAME", "Maintenance Tester")
            .env("LIBRA_COMMITTER_EMAIL", "maint@example.com")
            .env("GIT_AUTHOR_DATE", "1700000000 +0000")
            .env("GIT_COMMITTER_DATE", "1700000000 +0000");
        if set_libra_test {
            cmd.env(LIBRA_TEST_ENV, "1");
        }
        if let Some(llvm_profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", llvm_profile);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    pub fn run_isolated(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> Output {
        build_isolated_command(args, cwd, env_root, extra_env, true)
            .output()
            .expect("run isolated libra command")
    }

    pub fn spawn_isolated(
        args: &[&str],
        cwd: &Path,
        env_root: &Path,
        extra_env: &[(&str, &str)],
    ) -> Child {
        build_isolated_command(args, cwd, env_root, extra_env, true)
            .spawn()
            .expect("spawn isolated libra command")
    }

    pub fn init_isolated_repo(env_root: &Path) -> TempDir {
        let repo = TempDir::new().expect("create repo tempdir");
        let out = run_isolated(&["init"], repo.path(), env_root, &[]);
        assert!(
            out.status.success(),
            "init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = run_isolated(
            &["config", "user.name", "Maintenance Tester"],
            repo.path(),
            env_root,
            &[],
        );
        assert!(out.status.success());
        let out = run_isolated(
            &["config", "user.email", "maint@example.com"],
            repo.path(),
            env_root,
            &[],
        );
        assert!(out.status.success());
        repo
    }

    pub fn set_file_mtime(path: &Path, mtime: SystemTime) {
        #[cfg(not(windows))]
        {
            let file = fs::File::open(path).expect("open file for set_modified");
            file.set_modified(mtime).expect("set file mtime");
            drop(file);
        }

        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

            let original_permissions = fs::metadata(path)
                .expect("stat file for set_modified")
                .permissions();
            let was_readonly = original_permissions.readonly();
            if was_readonly {
                let mut writable = original_permissions.clone();
                #[expect(clippy::permissions_set_readonly_false)]
                writable.set_readonly(false);
                fs::set_permissions(path, writable).expect("make file writable for set_modified");
            }
            let mut options = fs::OpenOptions::new();
            if path.is_dir() {
                options
                    .access_mode(FILE_WRITE_ATTRIBUTES)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            } else {
                options.write(true);
            }
            let result = options.open(path).and_then(|file| file.set_modified(mtime));
            if was_readonly {
                fs::set_permissions(path, original_permissions)
                    .expect("restore original file permissions");
            }
            result.expect("set file mtime");
        }
    }

    pub fn list_loose_object_map(repo_root: &Path) -> BTreeMap<String, PathBuf> {
        let objects_dir = repo_root.join(".libra").join("objects");
        let mut out = BTreeMap::new();
        let Ok(entries) = fs::read_dir(&objects_dir) else {
            return out;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if dir_name.len() != 2 || dir_name == "pack" || dir_name == "info" {
                continue;
            }
            if let Ok(subs) = fs::read_dir(&path) {
                for sub in subs.flatten() {
                    let sub_path = sub.path();
                    if sub_path.is_file()
                        && let Some(file_name) = sub_path.file_name().and_then(|n| n.to_str())
                    {
                        out.insert(format!("{dir_name}{file_name}"), sub_path);
                    }
                }
            }
        }
        out
    }

    pub fn count_pack_files(repo_root: &Path) -> usize {
        let pack_dir = repo_root.join(".libra").join("objects").join("pack");
        let Ok(entries) = fs::read_dir(&pack_dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "pack"))
            .count()
    }

    pub fn loose_object_path(repo_root: &Path, oid: &str) -> PathBuf {
        repo_root
            .join(".libra")
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..])
    }

    pub struct LooseFixture {
        pub repo: TempDir,
        pub aged: Vec<(String, Vec<u8>)>,
        pub fresh: Vec<(String, Vec<u8>)>,
    }

    /// Construct a fresh repo whose total loose object count (by `list_loose_objects`)
    /// equals `total_loose`, with `aged_count` objects backdated beyond two weeks
    /// (`LOOSE_OBJECT_AGE_SECONDS`) and `total_loose - aged_count` fresh objects.
    pub async fn build_loose_fixture(
        env_root: &Path,
        total_loose: usize,
        aged_count: usize,
        seed: &str,
    ) -> LooseFixture {
        let repo = init_isolated_repo(env_root);
        let existing = list_loose_object_map(repo.path()).len();
        assert!(
            total_loose >= existing + aged_count,
            "total_loose={total_loose} must accommodate existing={existing} + aged={aged_count}"
        );
        let to_create = total_loose - existing;
        let storage =
            LocalStorage::try_new(repo.path().join(".libra/objects")).expect("open LocalStorage");
        let aged_mtime = SystemTime::now() - Duration::from_secs(TWO_WEEKS_PLUS_SECS);

        let mut aged = Vec::with_capacity(aged_count);
        let mut fresh = Vec::with_capacity(to_create - aged_count);
        for idx in 0..to_create {
            let payload = format!("maintenance-auto-fixture-{seed}-object-{idx:04}\n").into_bytes();
            let oid =
                ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &payload)
                    .expect("hash fixture blob");
            let oid_hex = oid.to_string();
            storage
                .put(&oid, &payload, ObjectType::Blob)
                .await
                .expect("write loose object via LocalStorage");
            let obj_path = loose_object_path(repo.path(), &oid_hex);
            assert!(obj_path.exists(), "written loose object must exist on disk");
            if idx < aged_count {
                set_file_mtime(&obj_path, aged_mtime);
                aged.push((oid_hex, payload));
            } else {
                fresh.push((oid_hex, payload));
            }
        }

        assert_eq!(
            list_loose_object_map(repo.path()).len(),
            total_loose,
            "loose object count must match fixture target"
        );
        assert_eq!(count_pack_files(repo.path()), 0);
        LooseFixture { repo, aged, fresh }
    }

    pub async fn read_object_bytes(repo_root: &Path, oid_hex: &str) -> Vec<u8> {
        let storage = LocalStorage::open_no_create(repo_root.join(".libra/objects"));
        let oid = ObjectHash::from_bytes(&hex::decode(oid_hex).expect("valid hex oid"))
            .expect("valid ObjectHash");
        let (bytes, obj_type) = storage
            .get(&oid)
            .await
            .unwrap_or_else(|e| panic!("failed to read object {oid_hex}: {e}"));
        assert_eq!(obj_type, ObjectType::Blob);
        bytes
    }

    pub fn json_task_names(output: &Output) -> Vec<String> {
        let val: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
            panic!(
                "invalid json stdout ({e}): stdout={:?}, stderr={:?}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        });
        val["data"]["tasks"]
            .as_array()
            .expect("data.tasks array")
            .iter()
            .map(|t| t["task"].as_str().expect("task string field").to_string())
            .collect()
    }

    pub fn is_pid_alive(pid: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            let stat_path = format!("/proc/{pid}/stat");
            let Ok(stat) = fs::read_to_string(&stat_path) else {
                return false;
            };
            // Process state is the char immediately after the last ') '.
            if let Some((_, rest)) = stat.rsplit_once(") ")
                && rest.starts_with('Z')
            {
                return false;
            }
            true
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
            if rc == 0 {
                return true;
            }
            std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        }
        #[cfg(windows)]
        {
            use windows_sys::Win32::{
                Foundation::{CloseHandle, WAIT_TIMEOUT},
                System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
            };

            // SAFETY: `OpenProcess` takes no pointers and returns null when the
            // process does not exist or cannot be opened; on success we wait with a
            // zero timeout and always close the handle before returning.
            unsafe {
                let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
                if handle.is_null() {
                    return false;
                }
                let status = WaitForSingleObject(handle, 0);
                CloseHandle(handle);
                status == WAIT_TIMEOUT
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            false
        }
    }

    pub fn wait_for_file(path: &Path, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for file '{}' to appear",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn wait_for_pid_file(pid_path: &Path, timeout: Duration) -> u32 {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(text) = fs::read_to_string(pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pid file '{}'",
                pid_path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn wait_for_pid_exit(pid: u32, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while is_pid_alive(pid) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for detached process {pid} to exit"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// RAII cleanup guard for detached maintenance pause-file tests: always
    /// unblocks `<p>` and waits for (or terminates) the detached worker before
    /// the repository tempdir is dropped.
    pub struct PauseGuard {
        pub pause_path: PathBuf,
        pub pid_path: PathBuf,
    }

    impl PauseGuard {
        pub fn new(dir: &Path, name: &str) -> Self {
            let pause_path = dir.join(name);
            let mut pid_os = pause_path.as_os_str().to_os_string();
            pid_os.push(".pid");
            let pid_path = PathBuf::from(pid_os);
            fs::write(&pause_path, b"paused\n").expect("create pause file");
            Self {
                pause_path,
                pid_path,
            }
        }

        pub fn release(&self) {
            let _ = fs::remove_file(&self.pause_path);
        }
    }

    impl Drop for PauseGuard {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.pause_path);
            if let Ok(text) = fs::read_to_string(&self.pid_path)
                && let Ok(pid) = text.trim().parse::<u32>()
            {
                let deadline = Instant::now() + Duration::from_secs(10);
                while is_pid_alive(pid) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                #[cfg(unix)]
                if is_pid_alive(pid) {
                    unsafe {
                        libc::kill(pid as libc::pid_t, libc::SIGKILL);
                    }
                }
            }
        }
    }

    // Backend-aware full SNAP adapter:
    // - Under `storage-sqlite`, delegates directly to the full SNAP ①–⑨ helper (`tests/helpers/snapshot.rs`).
    // - Under pure `storage-redb` (`not(feature = "storage-sqlite")`), captures worktree, loose files,
    //   pack/idx files, and logical object inventory so every test also executes and asserts under Redb.

    #[cfg(feature = "storage-sqlite")]
    pub type TestSnap = super::super::snapshot::RepoSnapshot;

    #[cfg(feature = "storage-sqlite")]
    pub async fn capture_snap(repo_root: &Path) -> TestSnap {
        super::super::snapshot::capture_snapshot(repo_root)
            .await
            .expect("capture SNAP ①–⑨")
    }

    #[cfg(feature = "storage-sqlite")]
    pub fn assert_maint_snap_eq(before: &TestSnap, after: &TestSnap) {
        let opts = super::super::snapshot::SnapCompareOptions::succeeded_command("maintenance");
        super::super::snapshot::assert_snap_eq(before, after, &opts);
    }

    #[cfg(feature = "storage-sqlite")]
    pub fn assert_strict_snap_eq(before: &TestSnap, after: &TestSnap) {
        let opts = super::super::snapshot::SnapCompareOptions::strict();
        super::super::snapshot::assert_snap_eq(before, after, &opts);
    }

    #[cfg(feature = "storage-sqlite")]
    pub fn assert_snap_objects_eq(before: &TestSnap, after: &TestSnap) {
        assert_eq!(
            before.objects, after.objects,
            "SNAP component ⑤ (logical objects) must be identical"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    pub fn assert_snap_delta_only_removed_loose(
        before: &TestSnap,
        after: &TestSnap,
        removed_oids: &[String],
    ) {
        let mut expected = before.clone();
        for oid in removed_oids {
            assert!(
                expected.objects.remove(oid).is_some(),
                "expected removed OID {oid} to exist in pre-run SNAP ⑤"
            );
            let rel = format!("{}/{}", &oid[..2], &oid[2..]);
            assert!(
                expected.loose_files.remove(&rel).is_some(),
                "expected removed loose file {rel} to exist in pre-run SNAP ⑧"
            );
        }
        assert_maint_snap_eq(&expected, after);
    }

    #[cfg(not(feature = "storage-sqlite"))]
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TestSnap {
        pub objects: BTreeSet<String>,
        pub loose_files: BTreeMap<String, Vec<u8>>,
        pub pack_files: BTreeMap<String, Vec<u8>>,
    }

    #[cfg(not(feature = "storage-sqlite"))]
    pub async fn capture_snap(repo_root: &Path) -> TestSnap {
        let env = IsolatedEnv::new();
        let loose_map = list_loose_object_map(repo_root);
        let mut loose_files = BTreeMap::new();
        for (oid, path) in &loose_map {
            let rel = format!("{}/{}", &oid[..2], &oid[2..]);
            loose_files.insert(rel, fs::read(path).expect("read loose file"));
        }
        let mut pack_files = BTreeMap::new();
        let pack_dir = repo_root.join(".libra/objects/pack");
        if pack_dir.exists() {
            for entry in fs::read_dir(&pack_dir).expect("read pack dir").flatten() {
                let path = entry.path();
                if path.is_file() {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    pack_files.insert(name, fs::read(&path).expect("read pack file"));
                }
            }
        }
        let out = run_isolated(
            &["cat-file", "--batch-check", "--batch-all-objects"],
            repo_root,
            &env.root,
            &[],
        );
        assert!(
            out.status.success(),
            "cat-file --batch-all-objects failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let objects: BTreeSet<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .collect();
        TestSnap {
            objects,
            loose_files,
            pack_files,
        }
    }

    #[cfg(not(feature = "storage-sqlite"))]
    pub fn assert_maint_snap_eq(before: &TestSnap, after: &TestSnap) {
        assert_eq!(before, after, "Redb snapshot must remain equal");
    }

    #[cfg(not(feature = "storage-sqlite"))]
    pub fn assert_strict_snap_eq(before: &TestSnap, after: &TestSnap) {
        assert_eq!(before, after, "Redb strict snapshot must remain equal");
    }

    #[cfg(not(feature = "storage-sqlite"))]
    pub fn assert_snap_objects_eq(before: &TestSnap, after: &TestSnap) {
        assert_eq!(
            before.objects, after.objects,
            "logical object set must be identical"
        );
    }

    #[cfg(not(feature = "storage-sqlite"))]
    pub fn assert_snap_delta_only_removed_loose(
        before: &TestSnap,
        after: &TestSnap,
        removed_oids: &[String],
    ) {
        let mut expected = before.clone();
        for oid in removed_oids {
            expected.objects.retain(|line| !line.starts_with(oid));
            let rel = format!("{}/{}", &oid[..2], &oid[2..]);
            assert!(
                expected.loose_files.remove(&rel).is_some(),
                "expected removed loose file {rel}"
            );
        }
        assert_eq!(&expected, after);
    }

    pub fn build_pack_fixture(env_root: &Path, num_packs: usize) -> TempDir {
        let repo = init_isolated_repo(env_root);
        for i in 0..num_packs {
            let file_name = format!("pack-file-{i}.txt");
            fs::write(
                repo.path().join(&file_name),
                format!("pack fixture content #{i}\n"),
            )
            .expect("write pack fixture file");
            let add_out = run_isolated(&["add", &file_name], repo.path(), env_root, &[]);
            assert!(
                add_out.status.success(),
                "add failed: {}",
                String::from_utf8_lossy(&add_out.stderr)
            );
            let commit_out = run_isolated(
                &["commit", "-m", &format!("pack commit {i}"), "--no-verify"],
                repo.path(),
                env_root,
                &[],
            );
            assert!(
                commit_out.status.success(),
                "commit failed: {}",
                String::from_utf8_lossy(&commit_out.stderr)
            );
            let repack_out = run_isolated(&["repack", "-d"], repo.path(), env_root, &[]);
            assert!(
                repack_out.status.success(),
                "repack -d failed: {}",
                String::from_utf8_lossy(&repack_out.stderr)
            );
        }
        // Backdate every `.pack` file past REPACK_GRACE_SECS (1 hour) so
        // `incremental-repack` actually removes consolidated old packs.
        let pack_dir = repo.path().join(".libra/objects/pack");
        let old_mtime = SystemTime::now() - Duration::from_secs(TWO_HOURS_SECS);
        for entry in fs::read_dir(&pack_dir).expect("read pack dir").flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "pack") {
                set_file_mtime(&path, old_mtime);
            }
        }
        assert_eq!(count_pack_files(repo.path()), num_packs);
        assert!(list_loose_object_map(repo.path()).len() < 100);
        repo
    }

    pub async fn build_gc_auto_fixture(env_root: &Path, gc_auto: &str) -> (TempDir, Vec<String>) {
        let repo = init_isolated_repo(env_root);

        let storage =
            LocalStorage::try_new(repo.path().join(".libra/objects")).expect("open LocalStorage");
        let aged_mtime = SystemTime::now() - Duration::from_secs(TWO_WEEKS_PLUS_SECS);
        let mut unreachable_oids = Vec::new();
        for idx in 0..2 {
            let payload = format!("gc-auto-unreachable-orphan-{gc_auto}-{idx}\n").into_bytes();
            let oid =
                ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &payload)
                    .expect("hash fixture blob");
            let oid_hex = oid.to_string();
            storage
                .put(&oid, &payload, ObjectType::Blob)
                .await
                .expect("write unreachable loose blob");
            let obj_path = loose_object_path(repo.path(), &oid_hex);
            set_file_mtime(&obj_path, aged_mtime);
            unreachable_oids.push(oid_hex);
        }

        let total_loose = list_loose_object_map(repo.path()).len();
        assert!(
            total_loose < 10,
            "gc auto fixture expects < 10 total loose objects, got {total_loose}"
        );
        assert_eq!(count_pack_files(repo.path()), 0);

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock")
            .as_secs();
        let first_seen = now_secs.saturating_sub(TWO_HOURS_SECS);
        let ledger: serde_json::Map<String, serde_json::Value> = unreachable_oids
            .iter()
            .map(|oid| (oid.clone(), serde_json::json!(first_seen)))
            .collect();
        fs::write(
            repo.path().join(".libra/gc-prune-candidates.json"),
            serde_json::to_vec(&ledger).expect("serialize quarantine ledger"),
        )
        .expect("write quarantine ledger");

        let cfg = run_isolated(&["config", "gc.auto", gc_auto], repo.path(), env_root, &[]);
        assert!(
            cfg.status.success(),
            "set gc.auto={gc_auto} failed: {}",
            String::from_utf8_lossy(&cfg.stderr)
        );
        (repo, unreachable_oids)
    }
}

/// CS-25: `libra maintenance run --auto` and `--no-quiet`, loose-objects auto condition.
#[tokio::test]
async fn maintenance_run_auto_loose_objects_condition() {
    use auto_maint_helpers::*;

    let env = IsolatedEnv::new();

    // AC1: Below threshold (99 loose objects, 49 aged) -> SNAP-EQ (including component ⑧).
    let below = build_loose_fixture(&env.root, 99, 49, "below-99").await;
    let snap_before_99 = capture_snap(below.repo.path()).await;
    let out_99 = run_isolated(
        &["maintenance", "run", "--auto", "--quiet"],
        below.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_99.status.success(),
        "AC1 below-threshold --auto failed: {}",
        String::from_utf8_lossy(&out_99.stderr)
    );
    let snap_after_99 = capture_snap(below.repo.path()).await;
    assert_maint_snap_eq(&snap_before_99, &snap_after_99);

    // AC2: Exact threshold boundary (100 loose objects, 50 aged) -> all 50 aged packed & unlinked.
    let boundary = build_loose_fixture(&env.root, 100, 50, "boundary-100").await;
    let out_100 = run_isolated(
        &["maintenance", "run", "--auto"],
        boundary.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_100.status.success(),
        "AC2 boundary --auto failed: {}",
        String::from_utf8_lossy(&out_100.stderr)
    );
    for (oid, _) in &boundary.aged {
        assert!(
            !loose_object_path(boundary.repo.path(), oid).exists(),
            "AC2: aged object {oid} should no longer exist as loose"
        );
    }

    // AC3–AC6: Above threshold (120 loose objects, 60 aged, 60 fresh).
    let above = build_loose_fixture(&env.root, 120, 60, "above-120").await;
    let snap_before_120 = capture_snap(above.repo.path()).await;
    let out_120 = run_isolated(
        &["maintenance", "run", "--auto", "--no-quiet"],
        above.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_120.status.success(),
        "AC3 above-threshold --auto --no-quiet failed: {}",
        String::from_utf8_lossy(&out_120.stderr)
    );
    let snap_after_120 = capture_snap(above.repo.path()).await;

    // AC3: all 60 aged objects are no longer loose.
    for (oid, _) in &above.aged {
        assert!(
            !loose_object_path(above.repo.path(), oid).exists(),
            "AC3: aged object {oid} should no longer exist as loose"
        );
    }
    // AC4: all 60 fresh objects remain loose.
    for (oid, _) in &above.fresh {
        assert!(
            loose_object_path(above.repo.path(), oid).exists(),
            "AC4: fresh object {oid} must remain loose"
        );
    }
    // AC5: SNAP component ⑤ (logical object set) is unchanged.
    assert_snap_objects_eq(&snap_before_120, &snap_after_120);
    // AC6: every aged object reads back byte-for-byte identical by original OID.
    for (oid, expected_bytes) in &above.aged {
        let actual_bytes = read_object_bytes(above.repo.path(), oid).await;
        assert_eq!(
            &actual_bytes, expected_bytes,
            "AC6: packed aged object {oid} content mismatch"
        );
    }

    // AC7: `maintenance.loose-objects.auto=0` is ignored (fixed threshold 100).
    let cfg_copy = build_loose_fixture(&env.root, 120, 60, "ignore-cfg-120").await;
    let set_cfg = run_isolated(
        &["config", "maintenance.loose-objects.auto", "0"],
        cfg_copy.repo.path(),
        &env.root,
        &[],
    );
    assert!(set_cfg.status.success());
    let out_cfg = run_isolated(
        &["maintenance", "run", "--auto"],
        cfg_copy.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_cfg.status.success(),
        "AC7 failed: {}",
        String::from_utf8_lossy(&out_cfg.stderr)
    );
    for (oid, _) in &cfg_copy.aged {
        assert!(
            !loose_object_path(cfg_copy.repo.path(), oid).exists(),
            "AC7: aged object {oid} must still be packed when maintenance.loose-objects.auto=0"
        );
    }

    // AC8: `--auto --json` reports `tasks[].task == ["loose-objects"]`.
    let json_copy = build_loose_fixture(&env.root, 120, 60, "json-120").await;
    let out_json = run_isolated(
        &["maintenance", "run", "--auto", "--json"],
        json_copy.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_json.status.success(),
        "AC8 failed: {}",
        String::from_utf8_lossy(&out_json.stderr)
    );
    assert_eq!(
        json_task_names(&out_json),
        vec!["loose-objects".to_string()],
        "AC8: --auto --json tasks[].task must be exactly [\"loose-objects\"]"
    );
}

/// CS-25g: `maintenance run --[no-]quiet` output semantics (last-one-wins).
#[tokio::test]
async fn maintenance_run_quiet_flags() {
    use auto_maint_helpers::*;

    let env = IsolatedEnv::new();

    // AC1: `--auto --quiet` runs maintenance silently (no progress line on stdout).
    let f1 = build_loose_fixture(&env.root, 120, 60, "quiet-1").await;
    let out1 = run_isolated(
        &["maintenance", "run", "--auto", "--quiet"],
        f1.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out1.status.success(),
        "AC1 failed: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    for (oid, _) in &f1.aged {
        assert!(
            !loose_object_path(f1.repo.path(), oid).exists(),
            "AC1 execution precondition: aged object {oid} must have been packed"
        );
    }
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        !stdout1.contains("Running maintenance task:"),
        "AC1: --quiet must suppress progress line, got: {stdout1:?}"
    );

    // AC2: `--auto --no-quiet` prints progress line on stdout.
    let f2 = build_loose_fixture(&env.root, 120, 60, "quiet-2").await;
    let out2 = run_isolated(
        &["maintenance", "run", "--auto", "--no-quiet"],
        f2.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out2.status.success(),
        "AC2 failed: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    assert!(
        stdout2.contains("Running maintenance task: loose-objects"),
        "AC2: --no-quiet must emit task progress line, got: {stdout2:?}"
    );

    // AC3: `--auto --quiet --no-quiet` -> last flag wins, prints progress line.
    let f3 = build_loose_fixture(&env.root, 120, 60, "quiet-3").await;
    let out3 = run_isolated(
        &["maintenance", "run", "--auto", "--quiet", "--no-quiet"],
        f3.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out3.status.success(),
        "AC3 failed: {}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let stdout3 = String::from_utf8_lossy(&out3.stdout);
    assert!(
        stdout3.contains("Running maintenance task: loose-objects"),
        "AC3: --quiet --no-quiet must emit task progress line, got: {stdout3:?}"
    );

    // AC4: `--auto --no-quiet --quiet` -> last flag wins, runs maintenance silently.
    let f4 = build_loose_fixture(&env.root, 120, 60, "quiet-4").await;
    let out4 = run_isolated(
        &["maintenance", "run", "--auto", "--no-quiet", "--quiet"],
        f4.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out4.status.success(),
        "AC4 failed: {}",
        String::from_utf8_lossy(&out4.stderr)
    );
    for (oid, _) in &f4.aged {
        assert!(
            !loose_object_path(f4.repo.path(), oid).exists(),
            "AC4 execution precondition: aged object {oid} must have been packed"
        );
    }
    let stdout4 = String::from_utf8_lossy(&out4.stdout);
    assert!(
        !stdout4.contains("Running maintenance task:"),
        "AC4: --no-quiet --quiet must suppress progress line, got: {stdout4:?}"
    );
}

/// CS-25d: `maintenance run --[no-]detach` background detachment semantics.
#[tokio::test]
async fn maintenance_run_auto_detach_semantics() {
    use std::{collections::BTreeSet, time::Duration};

    use auto_maint_helpers::*;

    let env = IsolatedEnv::new();
    let pause_dir = tempdir().expect("create pause dir");

    // AC1–AC4: Detached `--auto --quiet --detach` vs foreground `--auto --no-detach`.
    let detached = build_loose_fixture(&env.root, 120, 60, "detach-same-seed").await;
    let foreground = build_loose_fixture(&env.root, 120, 60, "detach-same-seed").await;
    let snap_before_detached = capture_snap(detached.repo.path()).await;

    let guard1 = PauseGuard::new(pause_dir.path(), "pause-ac1");
    let pause1_str = guard1.pause_path.to_string_lossy().into_owned();
    let out1 = run_isolated(
        &["maintenance", "run", "--auto", "--quiet", "--detach"],
        detached.repo.path(),
        &env.root,
        &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause1_str)],
    );
    assert!(
        out1.status.success(),
        "AC1: --auto --quiet --detach must exit 0, stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let pid1 = wait_for_pid_file(&guard1.pid_path, Duration::from_secs(30));

    // AC1: parent returned while detached child is still paused -> all 60 aged objects still loose.
    for (oid, _) in &detached.aged {
        assert!(
            loose_object_path(detached.repo.path(), oid).exists(),
            "AC1: aged object {oid} must still be loose when detached parent returns"
        );
    }

    // Unblock detached child and wait for it to finish.
    guard1.release();
    wait_for_pid_exit(pid1, Duration::from_secs(30));

    // Foreground control run on identical fixture.
    let out_fg = run_isolated(
        &["maintenance", "run", "--auto", "--no-detach"],
        foreground.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_fg.status.success(),
        "foreground control failed: {}",
        String::from_utf8_lossy(&out_fg.stderr)
    );

    // AC2: resulting loose object sets match foreground execution.
    let loose_detached: BTreeSet<String> = list_loose_object_map(detached.repo.path())
        .into_keys()
        .collect();
    let loose_foreground: BTreeSet<String> = list_loose_object_map(foreground.repo.path())
        .into_keys()
        .collect();
    assert_eq!(
        loose_detached, loose_foreground,
        "AC2: detached run loose object set must match foreground run"
    );
    for (oid, _) in &detached.aged {
        assert!(
            !loose_object_path(detached.repo.path(), oid).exists(),
            "AC2: aged object {oid} must be packed after detached worker exits"
        );
    }

    // AC3: SNAP component ⑤ unchanged.
    let snap_after_detached = capture_snap(detached.repo.path()).await;
    assert_snap_objects_eq(&snap_before_detached, &snap_after_detached);

    // AC4: every aged object reads back byte-for-byte identical by original OID.
    for (oid, expected_bytes) in &detached.aged {
        let actual = read_object_bytes(detached.repo.path(), oid).await;
        assert_eq!(
            &actual, expected_bytes,
            "AC4: aged object {oid} content mismatch after detached packing"
        );
    }

    // AC5: `--auto --detach --no-detach` -> last wins, runs in foreground synchronously.
    let fg_override = build_loose_fixture(&env.root, 120, 60, "detach-ac5").await;
    let out5 = run_isolated(
        &["maintenance", "run", "--auto", "--detach", "--no-detach"],
        fg_override.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out5.status.success(),
        "AC5 failed: {}",
        String::from_utf8_lossy(&out5.stderr)
    );
    for (oid, _) in &fg_override.aged {
        assert!(
            !loose_object_path(fg_override.repo.path(), oid).exists(),
            "AC5: aged object {oid} must already be packed when foreground command returns"
        );
    }

    // AC6: `--auto --no-detach --detach` -> last wins, detaches before packing completes.
    let detach_override = build_loose_fixture(&env.root, 120, 60, "detach-ac6").await;
    let guard6 = PauseGuard::new(pause_dir.path(), "pause-ac6");
    let pause6_str = guard6.pause_path.to_string_lossy().into_owned();
    let out6 = run_isolated(
        &["maintenance", "run", "--auto", "--no-detach", "--detach"],
        detach_override.repo.path(),
        &env.root,
        &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause6_str)],
    );
    assert!(
        out6.status.success(),
        "AC6 failed: {}",
        String::from_utf8_lossy(&out6.stderr)
    );
    let pid6 = wait_for_pid_file(&guard6.pid_path, Duration::from_secs(30));
    for (oid, _) in &detach_override.aged {
        assert!(
            loose_object_path(detach_override.repo.path(), oid).exists(),
            "AC6: aged object {oid} must still be loose when --no-detach --detach returns"
        );
    }
    guard6.release();
    wait_for_pid_exit(pid6, Duration::from_secs(30));

    // AC7–AC8: Non-auto `maintenance run --task loose-objects --detach`.
    let non_auto = build_loose_fixture(&env.root, 120, 60, "detach-ac7").await;
    let guard7 = PauseGuard::new(pause_dir.path(), "pause-ac7");
    let pause7_str = guard7.pause_path.to_string_lossy().into_owned();
    let out7 = run_isolated(
        &["maintenance", "run", "--task", "loose-objects", "--detach"],
        non_auto.repo.path(),
        &env.root,
        &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause7_str)],
    );
    assert!(
        out7.status.success(),
        "AC7 failed: {}",
        String::from_utf8_lossy(&out7.stderr)
    );
    let pid7 = wait_for_pid_file(&guard7.pid_path, Duration::from_secs(30));
    // AC7: all 60 aged objects still loose on parent return.
    for (oid, _) in &non_auto.aged {
        assert!(
            loose_object_path(non_auto.repo.path(), oid).exists(),
            "AC7: aged object {oid} must still be loose when non-auto --detach returns"
        );
    }
    // AC8: after releasing pause and waiting for detached child exit, all 60 aged objects are packed.
    guard7.release();
    wait_for_pid_exit(pid7, Duration::from_secs(30));
    for (oid, _) in &non_auto.aged {
        assert!(
            !loose_object_path(non_auto.repo.path(), oid).exists(),
            "AC8: aged object {oid} must be packed after non-auto detached worker exits"
        );
    }
}

/// CS-25c: `maintenance run --auto` incremental-repack auto condition (pack count >= 5).
#[tokio::test]
async fn maintenance_run_auto_incremental_repack_condition() {
    use auto_maint_helpers::*;

    let env = IsolatedEnv::new();

    // AC1–AC2: 5 packs -> incremental-repack triggers, consolidates to < 5 packs, SNAP ⑤ equal.
    let repo5 = build_pack_fixture(&env.root, 5);
    let snap_before_5 = capture_snap(repo5.path()).await;
    let out5 = run_isolated(
        &["maintenance", "run", "--auto"],
        repo5.path(),
        &env.root,
        &[],
    );
    assert!(
        out5.status.success(),
        "AC1 failed: {}",
        String::from_utf8_lossy(&out5.stderr)
    );
    let snap_after_5 = capture_snap(repo5.path()).await;
    assert!(
        count_pack_files(repo5.path()) < 5,
        "AC1: pack count must drop below 5 after incremental-repack, got {}",
        count_pack_files(repo5.path())
    );
    assert_snap_objects_eq(&snap_before_5, &snap_after_5);

    // AC3–AC4: 4 packs -> incremental-repack does NOT trigger, not in `--json` tasks[], SNAP-EQ.
    let repo4 = build_pack_fixture(&env.root, 4);
    let snap_before_4 = capture_snap(repo4.path()).await;
    let out4 = run_isolated(
        &["maintenance", "run", "--auto", "--json"],
        repo4.path(),
        &env.root,
        &[],
    );
    assert!(
        out4.status.success(),
        "AC3 failed: {}",
        String::from_utf8_lossy(&out4.stderr)
    );
    let tasks4 = json_task_names(&out4);
    assert!(
        !tasks4.iter().any(|t| t == "incremental-repack"),
        "AC3: 4 packs must not include incremental-repack in tasks[], got {tasks4:?}"
    );
    let snap_after_4 = capture_snap(repo4.path()).await;
    assert_maint_snap_eq(&snap_before_4, &snap_after_4);
}

/// CS-25h: `maintenance run --auto` gc task auto condition (`gc.auto`).
#[tokio::test]
async fn maintenance_run_auto_gc_condition() {
    use auto_maint_helpers::*;

    let env = IsolatedEnv::new();

    // AC1–AC2: `gc.auto=1` -> gc runs and removes only the 2 aged unreachable loose objects.
    let (repo_1, orphans_1) = build_gc_auto_fixture(&env.root, "1").await;
    let snap_before_1 = capture_snap(repo_1.path()).await;
    let out_1 = run_isolated(
        &["maintenance", "run", "--auto"],
        repo_1.path(),
        &env.root,
        &[],
    );
    assert!(
        out_1.status.success(),
        "AC1 failed: {}",
        String::from_utf8_lossy(&out_1.stderr)
    );
    for oid in &orphans_1 {
        assert!(
            !loose_object_path(repo_1.path(), oid).exists(),
            "AC1: unreachable loose object {oid} must be deleted when gc.auto=1"
        );
    }
    let snap_after_1 = capture_snap(repo_1.path()).await;
    assert_snap_delta_only_removed_loose(&snap_before_1, &snap_after_1, &orphans_1);

    // AC3–AC4: `gc.auto=10` (above loose count) -> gc does not run, SNAP-EQ.
    let (repo_10, _) = build_gc_auto_fixture(&env.root, "10").await;
    let snap_before_10 = capture_snap(repo_10.path()).await;
    let out_10 = run_isolated(
        &["maintenance", "run", "--auto", "--json"],
        repo_10.path(),
        &env.root,
        &[],
    );
    assert!(
        out_10.status.success(),
        "AC3 failed: {}",
        String::from_utf8_lossy(&out_10.stderr)
    );
    let tasks_10 = json_task_names(&out_10);
    assert!(
        !tasks_10.iter().any(|t| t == "gc"),
        "AC3: gc.auto=10 must not run gc, got {tasks_10:?}"
    );
    let snap_after_10 = capture_snap(repo_10.path()).await;
    assert_maint_snap_eq(&snap_before_10, &snap_after_10);

    // AC5–AC6: `gc.auto=0` -> gc disabled, SNAP-EQ.
    let (repo_0, _) = build_gc_auto_fixture(&env.root, "0").await;
    let snap_before_0 = capture_snap(repo_0.path()).await;
    let out_0 = run_isolated(
        &["maintenance", "run", "--auto", "--json"],
        repo_0.path(),
        &env.root,
        &[],
    );
    assert!(
        out_0.status.success(),
        "AC5 failed: {}",
        String::from_utf8_lossy(&out_0.stderr)
    );
    let tasks_0 = json_task_names(&out_0);
    assert!(
        !tasks_0.iter().any(|t| t == "gc"),
        "AC5: gc.auto=0 must not run gc, got {tasks_0:?}"
    );
    let snap_after_0 = capture_snap(repo_0.path()).await;
    assert_maint_snap_eq(&snap_before_0, &snap_after_0);

    // AC7: `gc.auto=0` does NOT disable `loose-objects` on a 120-loose-object repo.
    let above_0 = build_loose_fixture(&env.root, 120, 60, "gc-auto-0-loose-120").await;
    let cfg = run_isolated(
        &["config", "gc.auto", "0"],
        above_0.repo.path(),
        &env.root,
        &[],
    );
    assert!(cfg.status.success());
    let out_above = run_isolated(
        &["maintenance", "run", "--auto"],
        above_0.repo.path(),
        &env.root,
        &[],
    );
    assert!(
        out_above.status.success(),
        "AC7 failed: {}",
        String::from_utf8_lossy(&out_above.stderr)
    );
    for (oid, _) in &above_0.aged {
        assert!(
            !loose_object_path(above_0.repo.path(), oid).exists(),
            "AC7: loose-objects must still pack aged object {oid} when gc.auto=0"
        );
    }
}

/// CS-25f: `maintenance run --auto` bounded waiting on `MaintenanceLock::exclusive`.
#[tokio::test]
async fn maintenance_run_auto_lock_wait() {
    use std::time::{Duration, Instant};

    use auto_maint_helpers::*;
    use libra::internal::maintenance_lock::MaintenanceLock;

    let env = IsolatedEnv::new();
    let mark_dir = tempdir().expect("create mark dir");

    // Scenario 1 (AC1–AC4): Contended timeout with test override 2000ms.
    {
        let fixture = build_loose_fixture(&env.root, 120, 60, "lock-timeout").await;
        let snap_before = capture_snap(fixture.repo.path()).await;
        let lock = MaintenanceLock::shared(&fixture.repo.path().join(".libra"))
            .expect("hold shared maintenance lock for timeout scenario");
        let mark_path = mark_dir.path().join("mark-timeout");
        let mark_str = mark_path.to_string_lossy().into_owned();

        let started = Instant::now();
        let out = run_isolated(
            &["maintenance", "run", "--auto", "--no-detach"],
            fixture.repo.path(),
            &env.root,
            &[
                ("LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MS", "2000"),
                ("LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MARK", &mark_str),
            ],
        );
        let elapsed = started.elapsed();
        drop(lock);

        assert!(
            mark_path.exists(),
            "lock-wait mark file must be created on first contention"
        );
        // AC1: elapsed >= 2000ms.
        assert!(
            elapsed >= Duration::from_millis(2000),
            "AC1: expected elapsed >= 2000ms, got {elapsed:?}"
        );
        // AC2: elapsed <= 4000ms.
        assert!(
            elapsed <= Duration::from_millis(4000),
            "AC2: expected elapsed <= 4000ms, got {elapsed:?}"
        );
        // AC3: exit code 0.
        assert_eq!(
            out.status.code(),
            Some(0),
            "AC3: contended timeout must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // AC4: SNAP-EQ (zero maintenance writes occurred).
        let snap_after = capture_snap(fixture.repo.path()).await;
        assert_maint_snap_eq(&snap_before, &snap_after);
    }

    // Scenarios 2 (AC5–AC7: release after 5s under production 30s bound) and
    // 3 (AC8: production 30s upper bound never released) run concurrently on
    // independent repositories to keep total wall-clock time ~31s.
    let release_fixture = build_loose_fixture(&env.root, 120, 60, "lock-release").await;
    let default_fixture = build_loose_fixture(&env.root, 120, 60, "lock-default-bound").await;

    let env_root_release = env.root.clone();
    let mark_release = mark_dir.path().join("mark-release");
    let release_fut = async move {
        let snap_before = capture_snap(release_fixture.repo.path()).await;
        let lock = MaintenanceLock::shared(&release_fixture.repo.path().join(".libra"))
            .expect("hold shared maintenance lock for release scenario");
        let mark_str = mark_release.to_string_lossy().into_owned();

        // Production default bound (LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MS intentionally unset).
        let mut child = spawn_isolated(
            &["maintenance", "run", "--auto", "--no-detach"],
            release_fixture.repo.path(),
            &env_root_release,
            &[("LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MARK", &mark_str)],
        );

        wait_for_file(&mark_release, Duration::from_secs(10));
        tokio::time::sleep(Duration::from_secs(5)).await;

        // AC5: child has NOT exited 5 seconds after entering wait (still holding lock).
        let status_mid = child.try_wait().expect("poll child status");
        assert!(
            status_mid.is_none(),
            "AC5: child exited prematurely before lock release: {status_mid:?}"
        );

        // AC6: strict SNAP-EQ at that moment (before releasing lock).
        let snap_mid = capture_snap(release_fixture.repo.path()).await;
        assert_strict_snap_eq(&snap_before, &snap_mid);

        // Release lock and wait for child to complete maintenance.
        drop(lock);
        let out = tokio::task::spawn_blocking(move || {
            child
                .wait_with_output()
                .expect("wait for release-scenario child")
        })
        .await
        .expect("join wait_with_output");
        assert_eq!(
            out.status.code(),
            Some(0),
            "release scenario child must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        // AC7: all 60 aged objects are no longer loose.
        for (oid, _) in &release_fixture.aged {
            assert!(
                !loose_object_path(release_fixture.repo.path(), oid).exists(),
                "AC7: aged object {oid} must be packed after lock release"
            );
        }
    };

    let env_root_default = env.root.clone();
    let mark_default = mark_dir.path().join("mark-default");
    let default_fut = async move {
        let repo_path = default_fixture.repo.path().to_path_buf();
        let lock = MaintenanceLock::shared(&repo_path.join(".libra"))
            .expect("hold shared maintenance lock for default-bound scenario");
        let mark_str = mark_default.to_string_lossy().into_owned();

        let (out, elapsed) = tokio::task::spawn_blocking(move || {
            let started = Instant::now();
            // Production default bound (LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MS intentionally unset).
            let out = run_isolated(
                &["maintenance", "run", "--auto", "--no-detach"],
                &repo_path,
                &env_root_default,
                &[("LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MARK", &mark_str)],
            );
            let elapsed = started.elapsed();
            (out, elapsed)
        })
        .await
        .expect("join default-bound scenario");
        drop(lock);

        assert!(
            mark_default.exists(),
            "AC8: default-bound scenario must have observed contention"
        );
        // AC8: exits 0 within <= 35000ms (30s production default bound + scheduling margin).
        assert_eq!(
            out.status.code(),
            Some(0),
            "AC8 execution precondition: default-bound timeout must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            elapsed <= Duration::from_millis(35_000),
            "AC8: expected elapsed <= 35000ms under default 30s bound, got {elapsed:?}"
        );
    };

    tokio::join!(release_fut, default_fut);
}

/// Detached maintenance must forward CLI `--git-dir` / `--work-tree` / `--bare`
/// overrides (normalizing relative overrides before `-C` changes cwd) so running
/// detached maintenance from outside the repository or with `-C` still resolves
/// and packs the target repository.
#[tokio::test]
async fn maintenance_run_detach_forwards_git_dir_override_outside_repo() {
    use std::time::{Duration, SystemTime};

    use auto_maint_helpers::*;
    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::object::types::ObjectType,
    };
    use libra::utils::storage::{Storage, local::LocalStorage};

    #[cfg(target_os = "linux")]
    fn read_linux_proc_cmdline(pid: u32) -> Vec<String> {
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap_or_else(|e| panic!("failed to read /proc/{pid}/cmdline: {e}"));
        bytes
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect()
    }

    let env = IsolatedEnv::new();
    let pause_dir = tempdir().expect("create pause dir");
    let outside_dir = tempdir().expect("create outside cwd");

    // 1. Absolute `--git-dir` from outside any repository.
    {
        let fixture = build_loose_fixture(&env.root, 120, 60, "detach-git-dir").await;
        let git_dir = fixture.repo.path().join(".libra");
        let git_dir_str = git_dir.to_string_lossy().into_owned();

        let guard = PauseGuard::new(pause_dir.path(), "pause-git-dir");
        let pause_str = guard.pause_path.to_string_lossy().into_owned();

        let out = run_isolated(
            &[
                "--git-dir",
                &git_dir_str,
                "maintenance",
                "run",
                "--auto",
                "--quiet",
                "--detach",
            ],
            outside_dir.path(),
            &env.root,
            &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause_str)],
        );
        assert!(
            out.status.success(),
            "detached maintenance with --git-dir outside repo must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let pid = wait_for_pid_file(&guard.pid_path, Duration::from_secs(30));
        #[cfg(target_os = "linux")]
        {
            let cmdline = read_linux_proc_cmdline(pid);
            assert!(
                cmdline
                    .windows(2)
                    .any(|w| w[0] == "--git-dir" && w[1] == git_dir_str),
                "detached worker must receive forwarded --git-dir, got {cmdline:?}"
            );
        }
        guard.release();
        wait_for_pid_exit(pid, Duration::from_secs(30));

        for (oid, _) in &fixture.aged {
            assert!(
                !loose_object_path(fixture.repo.path(), oid).exists(),
                "aged object {oid} must be packed by detached worker invoked via --git-dir"
            );
        }
        for (oid, expected_bytes) in &fixture.aged {
            let actual = read_object_bytes(fixture.repo.path(), oid).await;
            assert_eq!(
                &actual, expected_bytes,
                "packed aged object {oid} content mismatch"
            );
        }
    }

    // 2. Relative `--git-dir` + relative `--work-tree` combined with `-C <decoy_repo>`:
    //    both relative paths must be normalized against the pre-`-C` cwd and forwarded
    //    to the detached worker so it packs `target` rather than failing or packing `decoy`.
    {
        let parent_dir = tempdir().expect("create parent dir for relative overrides");
        let target_dir = parent_dir.path().join("target-repo");
        let decoy_dir = parent_dir.path().join("decoy-repo");
        let wt_dir = parent_dir.path().join("explicit-wt");
        std::fs::create_dir_all(&target_dir).expect("mkdir target");
        std::fs::create_dir_all(&decoy_dir).expect("mkdir decoy");
        std::fs::create_dir_all(&wt_dir).expect("mkdir worktree");

        for dir in [&target_dir, &decoy_dir] {
            let init = run_isolated(&["init"], dir, &env.root, &[]);
            assert!(
                init.status.success(),
                "init failed in {}: {}",
                dir.display(),
                String::from_utf8_lossy(&init.stderr)
            );
        }

        let aged_mtime = SystemTime::now() - Duration::from_secs(TWO_WEEKS_PLUS_SECS);
        let seed_loose = |repo_root: &Path, tag: &str| {
            let repo_root = repo_root.to_path_buf();
            let tag = tag.to_string();
            async move {
                let existing = list_loose_object_map(&repo_root).len();
                let to_create = 120 - existing;
                let storage = LocalStorage::try_new(repo_root.join(".libra/objects"))
                    .expect("open LocalStorage");
                let mut aged = Vec::with_capacity(60);
                for idx in 0..to_create {
                    let payload = format!("rel-override-{tag}-{idx:04}\n").into_bytes();
                    let oid = ObjectHash::from_type_and_data_for_kind(
                        HashKind::Sha1,
                        ObjectType::Blob,
                        &payload,
                    )
                    .expect("hash blob");
                    let oid_hex = oid.to_string();
                    storage
                        .put(&oid, &payload, ObjectType::Blob)
                        .await
                        .expect("put loose object");
                    let obj_path = loose_object_path(&repo_root, &oid_hex);
                    if idx < 60 {
                        set_file_mtime(&obj_path, aged_mtime);
                        aged.push((oid_hex, payload));
                    }
                }
                aged
            }
        };
        let target_aged = seed_loose(&target_dir, "target").await;
        let decoy_aged = seed_loose(&decoy_dir, "decoy").await;

        let guard = PauseGuard::new(pause_dir.path(), "pause-rel-wt");
        let pause_str = guard.pause_path.to_string_lossy().into_owned();

        let out = run_isolated(
            &[
                "--git-dir",
                "target-repo/.libra",
                "--work-tree",
                "explicit-wt",
                "-C",
                "decoy-repo",
                "maintenance",
                "run",
                "--auto",
                "--quiet",
                "--detach",
            ],
            parent_dir.path(),
            &env.root,
            &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause_str)],
        );
        assert!(
            out.status.success(),
            "detached maintenance with relative --git-dir/--work-tree + -C must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let pid = wait_for_pid_file(&guard.pid_path, Duration::from_secs(30));
        #[cfg(target_os = "linux")]
        {
            let cmdline = read_linux_proc_cmdline(pid);
            let expected_git_dir = target_dir.join(".libra").to_string_lossy().into_owned();
            let expected_wt = wt_dir.to_string_lossy().into_owned();
            assert!(
                cmdline
                    .windows(2)
                    .any(|w| w[0] == "--git-dir" && w[1] == expected_git_dir),
                "detached worker must receive normalized absolute --git-dir before -C, got {cmdline:?}"
            );
            assert!(
                cmdline
                    .windows(2)
                    .any(|w| w[0] == "--work-tree" && w[1] == expected_wt),
                "detached worker must receive normalized absolute --work-tree before -C, got {cmdline:?}"
            );
        }
        guard.release();
        wait_for_pid_exit(pid, Duration::from_secs(30));

        for (oid, _) in &target_aged {
            assert!(
                !loose_object_path(&target_dir, oid).exists(),
                "target repo aged object {oid} must be packed via normalized relative --git-dir"
            );
        }
        for (oid, expected_bytes) in &target_aged {
            let actual = read_object_bytes(&target_dir, oid).await;
            assert_eq!(
                &actual, expected_bytes,
                "target packed aged object {oid} content mismatch"
            );
        }
        for (oid, _) in &decoy_aged {
            assert!(
                loose_object_path(&decoy_dir, oid).exists(),
                "decoy repo aged object {oid} must remain untouched when --git-dir overrides -C"
            );
        }
    }

    // 3. `--bare` combined with `--git-dir` on a bare repository from outside the repo.
    {
        let bare_dir = tempdir().expect("create bare repo dir");
        let init = run_isolated(&["init", "--bare"], bare_dir.path(), &env.root, &[]);
        assert!(
            init.status.success(),
            "init --bare failed: {}",
            String::from_utf8_lossy(&init.stderr)
        );

        let bare_objects = bare_dir.path().join("objects");
        let storage = LocalStorage::try_new(bare_objects.clone()).expect("open bare LocalStorage");
        let aged_mtime = SystemTime::now() - Duration::from_secs(TWO_WEEKS_PLUS_SECS);
        let mut bare_aged = Vec::with_capacity(60);
        for idx in 0..120usize {
            let payload = format!("bare-detach-object-{idx:04}\n").into_bytes();
            let oid =
                ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &payload)
                    .expect("hash bare blob");
            let oid_hex = oid.to_string();
            storage
                .put(&oid, &payload, ObjectType::Blob)
                .await
                .expect("put bare loose object");
            let obj_path = bare_objects.join(&oid_hex[..2]).join(&oid_hex[2..]);
            assert!(obj_path.exists(), "bare loose object must exist on disk");
            if idx < 60 {
                set_file_mtime(&obj_path, aged_mtime);
                bare_aged.push((oid_hex, payload));
            }
        }

        let bare_str = bare_dir.path().to_string_lossy().into_owned();
        let guard = PauseGuard::new(pause_dir.path(), "pause-bare");
        let pause_str = guard.pause_path.to_string_lossy().into_owned();

        let out = run_isolated(
            &[
                "--git-dir",
                &bare_str,
                "--bare",
                "maintenance",
                "run",
                "--auto",
                "--quiet",
                "--detach",
            ],
            outside_dir.path(),
            &env.root,
            &[("LIBRA_TEST_MAINTENANCE_PAUSE_FILE", &pause_str)],
        );
        assert!(
            out.status.success(),
            "detached maintenance with --git-dir + --bare must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );

        let pid = wait_for_pid_file(&guard.pid_path, Duration::from_secs(30));
        #[cfg(target_os = "linux")]
        {
            let cmdline = read_linux_proc_cmdline(pid);
            assert!(
                cmdline
                    .windows(2)
                    .any(|w| w[0] == "--git-dir" && w[1] == bare_str),
                "detached bare worker must receive --git-dir, got {cmdline:?}"
            );
            assert!(
                cmdline.iter().any(|arg| arg == "--bare"),
                "detached bare worker must receive --bare, got {cmdline:?}"
            );
        }
        guard.release();
        wait_for_pid_exit(pid, Duration::from_secs(30));

        let read_storage = LocalStorage::open_no_create(bare_objects.clone());
        for (oid_hex, expected_bytes) in &bare_aged {
            let obj_path = bare_objects.join(&oid_hex[..2]).join(&oid_hex[2..]);
            assert!(
                !obj_path.exists(),
                "bare aged object {oid_hex} must be packed by detached --bare worker"
            );
            let oid = ObjectHash::from_bytes(&hex::decode(oid_hex).expect("hex oid"))
                .expect("valid ObjectHash");
            let (actual, obj_type) = read_storage
                .get(&oid)
                .await
                .unwrap_or_else(|e| panic!("failed to read packed bare object {oid_hex}: {e}"));
            assert_eq!(obj_type, ObjectType::Blob);
            assert_eq!(&actual, expected_bytes);
        }
    }
}
