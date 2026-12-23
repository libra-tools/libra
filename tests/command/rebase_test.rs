//! Tests rebase command applying commits onto new bases and handling conflicts.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

#![cfg(test)]
use std::{collections::VecDeque, fs, path::Path};

use libra::{
    command::rebase::{RebaseArgs, execute},
    common_utils::parse_commit_msg,
};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

#[test]
fn test_rebase_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["rebase", "main"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_rebase_cli_missing_upstream_returns_usage_129() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rebase"], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(stderr.contains("Usage:"), "unexpected stderr: {stderr}");
}

#[test]
fn test_rebase_cli_invalid_upstream_returns_fatal_128() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rebase", "nonexistent-upstream"], repo.path());
    assert_eq!(output.status.code(), Some(129));
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("fatal:"),
        "expected fatal error for invalid upstream, got: {stderr}"
    );
    assert!(
        stderr.contains("nonexistent-upstream"),
        "stderr should include invalid ref name, got: {stderr}"
    );
}

#[test]
fn test_rebase_json_no_state_subcommands_return_repo_state_code() {
    let repo = create_committed_repo_via_cli();

    for flag in ["--continue", "--abort", "--skip"] {
        let output = run_libra_command(&["--json", "rebase", flag], repo.path());
        assert_eq!(output.status.code(), Some(128), "flag: {flag}");
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout for {flag}, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );

        let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-REPO-003", "flag: {flag}");
        assert_eq!(report.category, "repo", "flag: {flag}");
        assert_eq!(report.exit_code, 128, "flag: {flag}");
        assert_eq!(report.message, "no rebase in progress", "flag: {flag}");
        assert!(
            report
                .hints
                .iter()
                .any(|hint| hint.contains(&format!("cannot {flag}"))),
            "expected hint for {flag}, got {:?}",
            report.hints
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_json_abort_outputs_restored_branch() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let repo = create_committed_repo_via_cli();
    let repo_path = repo.path();
    let _guard = ChangeDirGuard::new(repo_path);
    let head = Head::current_commit()
        .await
        .expect("committed repo should have HEAD");

    RebaseState {
        head_name: "main".to_string(),
        onto: head,
        orig_head: head,
        todo: VecDeque::new(),
        todo_actions: VecDeque::new(),
        done: Vec::new(),
        stopped_sha: None,
        current_head: head,
        autosquash: false,
        empty_mode: libra::command::rebase::RebaseEmptyMode::Keep,
    }
    .save()
    .await
    .expect("failed to save rebase state");

    let output = run_libra_command(&["--json", "rebase", "--abort"], repo_path);
    assert_cli_success(&output, "json rebase abort");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "abort");
    assert_eq!(json["data"]["branch"], "main");
    assert_eq!(json["data"]["commit"], head.to_string());
    assert_eq!(json["data"]["previous_commit"], head.to_string());
    assert_eq!(json["data"]["restored"], true);
    assert!(output.stderr.is_empty());
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state")
    );
}

#[test]
fn test_rebase_machine_no_state_subcommands_return_repo_state_code() {
    let repo = create_committed_repo_via_cli();

    for flag in ["--continue", "--abort", "--skip"] {
        let output = run_libra_command(&["--machine", "rebase", flag], repo.path());
        assert_eq!(output.status.code(), Some(128), "flag: {flag}");
        assert!(
            output.stdout.is_empty(),
            "expected empty stdout for {flag}, got: {}",
            String::from_utf8_lossy(&output.stdout)
        );

        let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(report.error_code, "LBR-REPO-003", "flag: {flag}");
        assert_eq!(report.category, "repo", "flag: {flag}");
        assert_eq!(report.exit_code, 128, "flag: {flag}");
        assert_eq!(report.message, "no rebase in progress", "flag: {flag}");
        assert!(
            report
                .hints
                .iter()
                .any(|hint| hint.contains(&format!("cannot {flag}"))),
            "expected hint for {flag}, got {:?}",
            report.hints
        );
    }
}

#[test]
fn test_rebase_machine_abort_outputs_restored_branch() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let repo = create_committed_repo_via_cli();
    let repo_path = repo.path();
    let _guard = ChangeDirGuard::new(repo_path);
    let runtime = tokio::runtime::Runtime::new().expect("failed to create runtime");
    let head = runtime
        .block_on(Head::current_commit())
        .expect("committed repo should have HEAD");

    runtime
        .block_on(async {
            RebaseState {
                head_name: "main".to_string(),
                onto: head,
                orig_head: head,
                todo: VecDeque::new(),
                todo_actions: VecDeque::new(),
                done: Vec::new(),
                stopped_sha: None,
                current_head: head,
                autosquash: false,
                empty_mode: libra::command::rebase::RebaseEmptyMode::Keep,
            }
            .save()
            .await
        })
        .expect("failed to save rebase state");

    let output = run_libra_command(&["--machine", "rebase", "--abort"], repo_path);
    assert_cli_success(&output, "machine rebase abort");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "abort");
    assert_eq!(json["data"]["branch"], "main");
    assert_eq!(json["data"]["commit"], head.to_string());
    assert_eq!(json["data"]["previous_commit"], head.to_string());
    assert_eq!(json["data"]["restored"], true);
    assert!(output.stderr.is_empty());
    assert!(
        !runtime
            .block_on(RebaseState::is_in_progress())
            .expect("failed to query rebase state")
    );
}

#[test]
fn test_rebase_machine_continue_outputs_completed_result() {
    let repo = create_cli_rebase_conflict_repo();

    fs::write(repo.path().join("conflict.txt"), "merged\n").expect("failed to resolve conflict");
    let output = run_libra_command(&["add", "conflict.txt"], repo.path());
    assert_cli_success(&output, "failed to stage resolved conflict");

    let output = run_libra_command(&["--machine", "rebase", "--continue"], repo.path());
    assert_cli_success(&output, "machine rebase continue");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "continue");
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(json["data"]["applied_commits"].as_array().unwrap().len(), 1);
    assert_eq!(
        json["data"]["applied_commits"][0]["subject"],
        "Feature modifies conflict.txt"
    );
    assert!(json["data"]["commit"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["onto"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["previous_commit"].as_str().unwrap().len() >= 7);
}

fn commit_file_via_cli(repo: &Path, path: &str, contents: &str, message: &str) {
    fs::write(repo.join(path), contents).expect("failed to write test file");

    let output = run_libra_command(&["add", path], repo);
    assert_cli_success(&output, "failed to stage test file");

    let output = run_libra_command(&["commit", "-m", message, "--no-verify"], repo);
    assert_cli_success(&output, "failed to commit test file");
}

fn create_cli_rebase_conflict_ready_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "conflict.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(
        repo_path,
        "conflict.txt",
        "feature\n",
        "Feature modifies conflict.txt",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(
        repo_path,
        "conflict.txt",
        "main\n",
        "Main modifies conflict.txt",
    );

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    repo
}

fn create_cli_rebase_conflict_repo() -> tempfile::TempDir {
    let repo = create_cli_rebase_conflict_ready_repo();
    let repo_path = repo.path();

    let output = run_libra_command(&["rebase", "main"], repo_path);
    assert_eq!(output.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("conflict.txt"),
        "expected conflict setup to stop rebase, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    repo
}

fn create_cli_rebase_success_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, ".libraignore", "", "Track ignore file");
    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature adds file");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    repo
}

/// A rename on the new base must carry the replayed commit's edit to the new
/// path. This exercises rebase through merge's rename arbitration instead of
/// treating the change as a delete plus an unrelated add.
#[test]
fn test_rebase_rename_uses_shared_tree_engine() {
    let repo = tempdir().expect("failed to create temp repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    let base = "line1\nline2\nline3\nline4\nline5\nline6\nline7\nline8\n";
    let feature_edit = "line1\nfeature edit\nline3\nline4\nline5\nline6\nline7\nline8\n";
    commit_file_via_cli(root, "old.txt", base, "base tracks old path");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], root),
        "create feature branch",
    );
    commit_file_via_cli(root, "old.txt", feature_edit, "feature edits old path");

    assert_cli_success(
        &run_libra_command(&["switch", "main"], root),
        "switch to main",
    );
    fs::rename(root.join("old.txt"), root.join("new.txt")).expect("rename base path");
    assert_cli_success(
        &run_libra_command(&["add", "-A", "."], root),
        "stage base rename",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main renames path", "--no-verify"], root),
        "commit base rename",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "feature"], root),
        "switch to feature",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "main"], root),
        "rebase edit across renamed path",
    );
    assert_eq!(
        fs::read_to_string(root.join("new.txt")).expect("read replayed rename result"),
        feature_edit
    );
    assert!(
        !root.join("old.txt").exists(),
        "the old path must not return after the replay"
    );
}

/// Attribute-selected drivers are part of the shared tree engine. The union
/// driver makes an otherwise overlapping replay clean and preserves both sides.
#[test]
fn test_rebase_driver_uses_shared_tree_engine() {
    let repo = tempdir().expect("failed to create temp repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("driver.txt"), "top\nbase\nbottom\n").expect("write driver base");
    fs::write(root.join(".gitattributes"), "*.txt merge=union\n").expect("write driver attributes");
    assert_cli_success(
        &run_libra_command(&["add", "driver.txt", ".gitattributes"], root),
        "stage driver base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "driver base", "--no-verify"], root),
        "commit driver base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], root),
        "create feature branch",
    );
    commit_file_via_cli(
        root,
        "driver.txt",
        "top\ntheirs\nbottom\n",
        "feature driver change",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], root),
        "switch to main",
    );
    commit_file_via_cli(
        root,
        "driver.txt",
        "top\nours\nbottom\n",
        "main driver change",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "feature"], root),
        "switch to feature",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "main"], root),
        "rebase through union driver",
    );
    assert_eq!(
        fs::read_to_string(root.join("driver.txt")).expect("read union result"),
        "top\nours\ntheirs\nbottom\n"
    );
}

/// A flattened replay of a merge commit still has every original parent as a
/// tree-merge base. Here the merge resolution differs from its first parent:
/// using that parent alone would replay cleanly, while the shared engine's
/// recursive virtual ancestor correctly exposes a conflict.
#[test]
fn test_rebase_recursive_uses_all_merge_parents() {
    let repo = tempdir().expect("failed to create temp repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    commit_file_via_cli(root, "shared.txt", "base\n", "root");
    assert_cli_success(
        &run_libra_command(&["branch", "target"], root),
        "create target branch",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], root),
        "create topic branch",
    );
    commit_file_via_cli(root, "shared.txt", "topic\n", "topic change");

    assert_cli_success(
        &run_libra_command(&["switch", "main"], root),
        "switch to main",
    );
    commit_file_via_cli(root, "shared.txt", "main\n", "main change");

    assert_cli_success(
        &run_libra_command(&["switch", "topic"], root),
        "switch to topic",
    );
    let merge = run_libra_command(&["merge", "main"], root);
    assert_eq!(merge.status.code(), Some(1), "topic/main merge conflicts");
    fs::write(root.join("shared.txt"), "resolution\n").expect("write merge resolution");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], root),
        "stage merge resolution",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], root),
        "complete merge commit",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "target"], root),
        "switch to target",
    );
    commit_file_via_cli(root, "target.txt", "target\n", "target-only change");

    assert_cli_success(
        &run_libra_command(&["switch", "topic"], root),
        "return to topic",
    );
    let output = run_libra_command(&["rebase", "target"], root);
    assert_eq!(
        output.status.code(),
        Some(128),
        "recursive virtual base must expose the merge-resolution conflict"
    );
    let markers = fs::read_to_string(root.join("shared.txt")).expect("read recursive markers");
    assert!(
        markers.contains("topic") && markers.contains("resolution"),
        "the virtual-base replay must compare the rewritten topic with the merge resolution: {markers:?}"
    );
}

/// Rebase conflict presentation and index stages are written by the same
/// materializer as merge. `diff3` exposes the ancestor block while the index
/// retains the base/ours/theirs roles required by `rebase --continue`.
#[test]
fn test_rebase_refine_uses_shared_tree_engine() {
    let repo = create_cli_rebase_conflict_ready_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "merge.conflictStyle", "diff3"], root),
        "configure diff3 markers",
    );

    let output = run_libra_command(&["rebase", "main"], root);
    assert_eq!(
        output.status.code(),
        Some(128),
        "rebase must stop on conflict"
    );
    let marker_file = fs::read_to_string(root.join("conflict.txt")).expect("read markers");
    assert!(
        marker_file.contains("||||||| base\nbase\n=======\n"),
        "diff3 ancestor section comes from the shared renderer: {marker_file:?}"
    );

    let stages = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&stages, "inspect conflicted index stages");
    let stage_stdout = String::from_utf8_lossy(&stages.stdout);
    let stage_lines: Vec<_> = stage_stdout
        .lines()
        .filter(|line| line.ends_with("\tconflict.txt"))
        .collect();
    assert_eq!(
        stage_lines.len(),
        3,
        "expected three conflict stages: {stage_lines:?}"
    );
    for stage in [" 1\t", " 2\t", " 3\t"] {
        assert!(
            stage_lines.iter().any(|line| line.contains(stage)),
            "missing stage {stage:?}: {stage_lines:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn test_rebase_preserves_executable_mode_in_rewritten_commit() {
    use std::os::unix::fs::PermissionsExt;

    use git_internal::internal::object::{
        commit::Commit,
        tree::{Tree, TreeItemMode},
    };
    use libra::{command::load_object, internal::head::Head, utils::object_ext::TreeExt};

    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, ".libraignore", "", "Track ignore file");
    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");

    let script_path = repo_path.join("script.sh");
    fs::write(&script_path, "#!/bin/sh\necho feature\n").expect("write script");
    let mut permissions = fs::metadata(&script_path)
        .expect("script metadata")
        .permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&script_path, permissions).expect("chmod script executable");

    let output = run_libra_command(&["add", "script.sh"], repo_path);
    assert_cli_success(&output, "failed to stage executable script");
    let output = run_libra_command(
        &["commit", "-m", "Feature adds executable", "--no-verify"],
        repo_path,
    );
    assert_cli_success(&output, "failed to commit executable script");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");
    let output = run_libra_command(&["rebase", "main"], repo_path);
    assert_cli_success(&output, "rebase should rewrite feature branch");

    let _guard = ChangeDirGuard::new(repo_path);
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    let head = runtime
        .block_on(Head::current_commit())
        .expect("rebased HEAD");
    let commit: Commit = load_object(&head).expect("load rebased commit");
    let tree: Tree = load_object(&commit.tree_id).expect("load rebased tree");
    let script_mode = tree
        .get_plain_items_with_mode()
        .expect("storage")
        .into_iter()
        .find_map(|(path, _hash, mode)| (path == Path::new("script.sh")).then_some(mode))
        .expect("rebased tree should contain script.sh");
    assert_eq!(
        script_mode,
        TreeItemMode::BlobExecutable,
        "rebased commit must preserve script.sh executable bit"
    );

    let status = run_libra_command(&["status", "--short"], repo_path);
    assert_cli_success(&status, "status after rebase");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "mode loss should not leave the worktree dirty: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

fn create_cli_rebase_fast_forward_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    repo
}

fn create_cli_rebase_ahead_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature adds file");

    repo
}

#[test]
fn test_rebase_autosquash_folds_fixup_commit() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature adds file");
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\nfixup\n",
        "fixup! Feature adds file",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\nfixup\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "4"], repo_path);
    assert_cli_success(&output, "log after autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("Feature adds file"),
        "autosquashed history should keep target commit subject, got: {log}"
    );
    assert!(
        !log.contains("fixup! Feature adds file"),
        "autosquashed history should fold the fixup commit, got: {log}"
    );
}

/// M-AUTOSQUASH A1–A4 / A6 (HF-12): explicit `--autosquash` skips the
/// already-up-to-date shortcut; `--no-autosquash` and `rebase.autosquash`
/// do not fold a linear history.
#[test]
fn test_rebase_autosquash_on_up_to_date_branch_matrix() {
    let linear_fixup = |name: &str| -> tempfile::TempDir {
        let repo = tempdir().expect("failed to create temp repo");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        commit_file_via_cli(p, "base.txt", "base\n", "init");
        let output = run_libra_command(&["switch", "-c", name], p);
        assert_cli_success(&output, "create topic");
        commit_file_via_cli(p, "a.txt", "A\n", "A");
        commit_file_via_cli(p, "a.txt", "A\nfixup\n", "fixup! A");
        repo
    };

    let linear_plain = || -> tempfile::TempDir {
        let repo = tempdir().expect("failed to create temp repo");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        commit_file_via_cli(p, "base.txt", "base\n", "init");
        let output = run_libra_command(&["switch", "-c", "topic"], p);
        assert_cli_success(&output, "create topic");
        commit_file_via_cli(p, "a.txt", "A\n", "A");
        repo
    };

    let log_oneline = |p: &Path| -> String {
        let output = run_libra_command(&["log", "--oneline"], p);
        assert_cli_success(&output, "log --oneline");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    // A1: linear `init ← A ← fixup! A`, `rebase --autosquash main` folds to A, init.
    let repo = linear_fixup("topic-a1");
    let p = repo.path();
    let before_a1 = rev_parse_cli(p, "HEAD");
    let out = run_libra_command(&["--json", "rebase", "--autosquash", "main"], p);
    assert_cli_success(&out, "A1 rebase --autosquash main");
    let json = parse_json_stdout(&out);
    assert_ne!(
        json["data"]["status"], "already-up-to-date",
        "A1 must skip the shortcut: {json}"
    );
    let log = log_oneline(p);
    assert!(log.contains("A"), "A1 keeps A: {log}");
    assert!(log.contains("init"), "A1 keeps init: {log}");
    assert!(!log.contains("fixup! A"), "A1 must fold the fixup: {log}");
    assert_eq!(log.lines().count(), 2, "A1 history is A then init: {log}");
    assert_ne!(
        rev_parse_cli(p, "HEAD"),
        before_a1,
        "A1 folded commit must be rewritten"
    );

    // A2: linear history without fixup/squash keeps original hashes.
    let repo = linear_plain();
    let p = repo.path();
    let head_before = rev_parse_cli(p, "HEAD");
    let main_before = rev_parse_cli(p, "main");
    let out = run_libra_command(&["--json", "rebase", "--autosquash", "main"], p);
    assert_cli_success(&out, "A2 rebase --autosquash main");
    assert_eq!(rev_parse_cli(p, "HEAD"), head_before, "A2 HEAD hash");
    assert_eq!(rev_parse_cli(p, "HEAD~1"), main_before, "A2 parent hash");

    // A3: `--no-autosquash` keeps the existing already-up-to-date shortcut.
    let repo = linear_fixup("topic-a3");
    let p = repo.path();
    let head_before = rev_parse_cli(p, "HEAD");
    let out = run_libra_command(&["--json", "rebase", "--no-autosquash", "main"], p);
    assert_cli_success(&out, "A3 rebase --no-autosquash main");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["status"], "already-up-to-date",
        "A3 shortcut: {json}"
    );
    assert_eq!(rev_parse_cli(p, "HEAD"), head_before, "A3 no rewrite");
    assert!(
        log_oneline(p).contains("fixup! A"),
        "A3 must not fold: {}",
        log_oneline(p)
    );

    // A4: last flag wins.
    let repo = linear_fixup("topic-a4-off");
    let p = repo.path();
    let out = run_libra_command(
        &[
            "--json",
            "rebase",
            "--autosquash",
            "--no-autosquash",
            "main",
        ],
        p,
    );
    assert_cli_success(&out, "A4 --autosquash --no-autosquash");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["status"], "already-up-to-date",
        "A4 latter --no-autosquash: {json}"
    );
    assert!(
        log_oneline(p).contains("fixup! A"),
        "A4 must not fold: {}",
        log_oneline(p)
    );

    let repo = linear_fixup("topic-a4-on");
    let p = repo.path();
    let out = run_libra_command(
        &[
            "--json",
            "rebase",
            "--no-autosquash",
            "--autosquash",
            "main",
        ],
        p,
    );
    assert_cli_success(&out, "A4 --no-autosquash --autosquash");
    let json = parse_json_stdout(&out);
    assert_ne!(
        json["data"]["status"], "already-up-to-date",
        "A4 latter --autosquash: {json}"
    );
    assert!(
        !log_oneline(p).contains("fixup! A"),
        "A4 latter --autosquash must fold: {}",
        log_oneline(p)
    );

    // A6: `rebase.autosquash=true` without a flag does not fold (t3415).
    let repo = linear_fixup("topic-a6");
    let p = repo.path();
    let cfg = run_libra_command(&["config", "rebase.autosquash", "true"], p);
    assert_cli_success(&cfg, "set rebase.autosquash");
    let head_before = rev_parse_cli(p, "HEAD");
    let out = run_libra_command(&["--json", "rebase", "main"], p);
    assert_cli_success(&out, "A6 rebase main with config");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["status"], "already-up-to-date",
        "A6 config must not fold: {json}"
    );
    assert_eq!(rev_parse_cli(p, "HEAD"), head_before, "A6 no rewrite");
    assert!(
        log_oneline(p).contains("fixup! A"),
        "A6 must not fold: {}",
        log_oneline(p)
    );
}

#[test]
fn test_rebase_root_matrix() {
    let linear_plain = || -> tempfile::TempDir {
        let repo = tempdir().expect("failed to create temp repo");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        commit_file_via_cli(p, "base.txt", "base\n", "init");
        commit_file_via_cli(p, "a.txt", "A\n", "A");
        repo
    };
    let linear_fixup = || -> tempfile::TempDir {
        let repo = tempdir().expect("failed to create temp repo");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        commit_file_via_cli(p, "base.txt", "base\n", "init");
        commit_file_via_cli(p, "a.txt", "A\n", "A");
        commit_file_via_cli(p, "a.txt", "A\nfixup\n", "fixup! A");
        repo
    };
    let log_oneline = |p: &Path| -> String {
        let output = run_libra_command(&["log", "--oneline"], p);
        assert_cli_success(&output, "log --oneline");
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let current_branch = |p: &Path| -> String {
        let output = run_libra_command(&["branch", "--show-current"], p);
        assert_cli_success(&output, "branch --show-current");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };

    // R1: unchanged linear history keeps hashes.
    let repo = linear_plain();
    let p = repo.path();
    let head_before = rev_parse_cli(p, "HEAD");
    let root_before = rev_parse_cli(p, "HEAD~1");
    let out = run_libra_command(&["--json", "rebase", "--root"], p);
    assert_cli_success(&out, "R1 rebase --root");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["status"], "completed", "R1/R6 status: {json}");
    assert_eq!(rev_parse_cli(p, "HEAD"), head_before, "R1 HEAD hash");
    assert_eq!(rev_parse_cli(p, "HEAD~1"), root_before, "R1 root hash");
    assert_eq!(
        fs::read_to_string(p.join("a.txt")).unwrap(),
        "A\n",
        "R1 worktree"
    );

    // R2: `--root --autosquash` folds fixup! A, keeping init.
    let repo = linear_fixup();
    let p = repo.path();
    let init_before = rev_parse_cli(p, "HEAD~2");
    let out = run_libra_command(&["--json", "rebase", "--root", "--autosquash"], p);
    assert_cli_success(&out, "R2 rebase --root --autosquash");
    let log = log_oneline(p);
    assert!(log.contains("A"), "R2 keeps A: {log}");
    assert!(log.contains("init"), "R2 keeps init: {log}");
    assert!(!log.contains("fixup! A"), "R2 must fold the fixup: {log}");
    assert_eq!(log.lines().count(), 2, "R2 history is A then init: {log}");
    assert_eq!(rev_parse_cli(p, "HEAD~1"), init_before, "R2 init hash");

    // R3: `--root --onto other` replays the full history onto other.
    let repo = tempdir().expect("failed to create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    commit_file_via_cli(p, "base.txt", "base\n", "init");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], p),
        "R3 create other",
    );
    commit_file_via_cli(p, "other.txt", "other\n", "other");
    let other_tip = rev_parse_cli(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "R3 switch main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "R3 create topic",
    );
    commit_file_via_cli(p, "topic.txt", "topic\n", "topic");
    let topic_before = rev_parse_cli(p, "HEAD");
    let out = run_libra_command(&["--json", "rebase", "--root", "--onto", "other"], p);
    assert_cli_success(&out, "R3 rebase --root --onto other");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["status"], "completed", "R3/R6 status: {json}");
    assert_eq!(rev_parse_cli(p, "HEAD~2"), other_tip, "R3 lands on other");
    assert_ne!(
        rev_parse_cli(p, "HEAD"),
        topic_before,
        "R3 must rewrite topic"
    );
    assert_eq!(fs::read_to_string(p.join("other.txt")).unwrap(), "other\n");
    assert_eq!(fs::read_to_string(p.join("topic.txt")).unwrap(), "topic\n");
    assert_eq!(fs::read_to_string(p.join("base.txt")).unwrap(), "base\n");

    // R4: `--root <branch>` checks the branch out, then replays from the root.
    let repo = linear_plain();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "R4 create topic",
    );
    let topic_head = rev_parse_cli(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "R4 switch main");
    assert_eq!(current_branch(p), "main");
    let out = run_libra_command(&["rebase", "--root", "topic"], p);
    assert_eq!(out.status.code(), Some(0), "R4 exit 0");
    assert_eq!(current_branch(p), "topic");
    assert_eq!(rev_parse_cli(p, "HEAD"), topic_head, "R4 topic hashes");

    // `--root` plus two positionals is a usage error (ADR-HF-13).
    let repo = linear_plain();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "usage create topic",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "usage switch");
    let out = run_libra_command(&["rebase", "--root", "main", "topic"], p);
    assert_eq!(out.status.code(), Some(129), "root+upstream usage");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--root cannot be used together with <upstream>"),
        "usage stderr: {stderr}"
    );

    // R5: `--root --onto other` add/add conflict, then --continue / --abort.
    let conflict_repo = || -> tempfile::TempDir {
        let repo = tempdir().expect("failed to create temp repo");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        commit_file_via_cli(p, "base.txt", "base\n", "init");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "other"], p),
            "R5 create other",
        );
        commit_file_via_cli(p, "conflict.txt", "other\n", "other adds conflict");
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "R5 switch main");
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "R5 create topic",
        );
        commit_file_via_cli(p, "conflict.txt", "topic\n", "topic adds conflict");
        repo
    };

    let repo = conflict_repo();
    let p = repo.path();
    let topic_before = rev_parse_cli(p, "HEAD");
    let out = run_libra_command(&["rebase", "--root", "--onto", "other"], p);
    assert_eq!(out.status.code(), Some(128), "R5 conflict exit");
    let conflicted = fs::read_to_string(p.join("conflict.txt")).unwrap();
    assert!(
        conflicted.contains("<<<<<<<"),
        "R5 conflict markers: {conflicted}"
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--abort"], p),
        "R5 rebase --abort",
    );
    assert_eq!(rev_parse_cli(p, "HEAD"), topic_before, "R5 abort restores");
    assert_eq!(current_branch(p), "topic");

    let repo = conflict_repo();
    let p = repo.path();
    let out = run_libra_command(&["rebase", "--root", "--onto", "other"], p);
    assert_eq!(out.status.code(), Some(128), "R5 continue setup");
    fs::write(p.join("conflict.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "R5 stage resolution",
    );
    let cont = run_libra_command(&["--json", "rebase", "--continue"], p);
    assert_cli_success(&cont, "R5 rebase --continue");
    assert_eq!(
        fs::read_to_string(p.join("conflict.txt")).unwrap(),
        "resolved\n"
    );
    assert_eq!(current_branch(p), "topic");
}

#[test]
fn test_rebase_autosquash_keeps_unmatched_fixup_as_pick() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature adds file");
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\nunmatched\n",
        "fixup! Missing target",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\nunmatched\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "4"], repo_path);
    assert_cli_success(&output, "log after autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("Feature adds file"),
        "target commit should remain in history, got: {log}"
    );
    assert!(
        log.contains("fixup! Missing target"),
        "unmatched fixup should remain a standalone pick, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_keeps_unmatched_fixup_at_original_position() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature adds file");
    commit_file_via_cli(
        repo_path,
        "unmatched.txt",
        "unmatched\n",
        "fixup! Missing target",
    );
    commit_file_via_cli(repo_path, "later.txt", "later\n", "Feature follow-up");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    let output = run_libra_command(&["log", "--reverse", "--oneline", "-n", "6"], repo_path);
    assert_cli_success(&output, "reverse log after autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    let feature_idx = log
        .find("Feature adds file")
        .expect("feature commit should remain in history");
    let fixup_idx = log
        .find("fixup! Missing target")
        .expect("unmatched fixup should remain in history");
    let later_idx = log
        .find("Feature follow-up")
        .expect("later commit should remain in history");
    assert!(
        feature_idx < fixup_idx && fixup_idx < later_idx,
        "unmatched fixup should keep its original position, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_peels_stacked_fixup_markers() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature target");
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\nnested fixup\n",
        "fixup! fixup! Feature target",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\nnested fixup\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "5"], repo_path);
    assert_cli_success(&output, "log after stacked autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("Feature target"),
        "target commit should remain in history, got: {log}"
    );
    assert!(
        !log.contains("fixup! fixup! Feature target"),
        "stacked fixup should fold into the peeled target, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_prefers_exact_target_before_prefix_target() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "extra\n", "Feature extra");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature");
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\nfixup\n",
        "fixup! Feature",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\nfixup\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "5"], repo_path);
    assert_cli_success(&output, "log after autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("Feature extra"),
        "prefix commit should remain in history, got: {log}"
    );
    assert!(
        log.contains("Feature"),
        "exact target commit should remain in history, got: {log}"
    );
    assert!(
        !log.contains("fixup! Feature"),
        "fixup should fold into exact target, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_does_not_fold_into_later_target() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "early.txt", "early\n", "fixup! Feature");
    commit_file_via_cli(repo_path, "feature.txt", "feature\n", "Feature");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("early.txt")).unwrap(),
        "early\n"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "5"], repo_path);
    assert_cli_success(&output, "log after autosquash rebase");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("fixup! Feature"),
        "fixup before its target should remain a standalone pick, got: {log}"
    );
    assert!(
        log.contains("Feature"),
        "later target commit should remain in history, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_skip_target_keeps_dependent_fixup_as_pick() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "conflict.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "conflict.txt", "feature\n", "Feature target");
    commit_file_via_cli(repo_path, "fixup.txt", "fixup\n", "fixup! Feature target");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "conflict.txt", "main\n", "Main target");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_eq!(output.status.code(), Some(128));
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        report.message.contains("Feature target"),
        "rebase should stop on the autosquash target, got: {}",
        report.message
    );

    let output = run_libra_command(&["--json", "rebase", "--skip"], repo_path);
    assert_cli_success(&output, "autosquash rebase skip should complete");

    assert_eq!(
        fs::read_to_string(repo_path.join("conflict.txt")).unwrap(),
        "main\n"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("fixup.txt")).unwrap(),
        "fixup\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "5"], repo_path);
    assert_cli_success(&output, "log after autosquash skip");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        log.contains("fixup! Feature target"),
        "dependent fixup should become a standalone pick after its target is skipped, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_skip_fixup_preserves_later_fixup_action() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "conflict.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(repo_path, "feature.txt", "target\n", "Feature target");
    commit_file_via_cli(
        repo_path,
        "conflict.txt",
        "first fixup\n",
        "fixup! Feature target",
    );
    commit_file_via_cli(repo_path, "second.txt", "second\n", "fixup! Feature target");

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "conflict.txt", "main\n", "Main target");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_eq!(output.status.code(), Some(128));
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert!(
        report.message.contains("fixup! Feature target"),
        "rebase should stop on the first fixup, got: {}",
        report.message
    );

    let output = run_libra_command(&["--json", "rebase", "--skip"], repo_path);
    assert_cli_success(&output, "autosquash rebase skip should complete");

    assert_eq!(
        fs::read_to_string(repo_path.join("conflict.txt")).unwrap(),
        "main\n"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "target\n"
    );
    assert_eq!(
        fs::read_to_string(repo_path.join("second.txt")).unwrap(),
        "second\n"
    );

    let output = run_libra_command(&["log", "--oneline", "-n", "5"], repo_path);
    assert_cli_success(&output, "log after skipping conflicted fixup");
    let log = String::from_utf8_lossy(&output.stdout);
    assert!(
        !log.contains("fixup! Feature target"),
        "later fixup should still fold after an earlier fixup is skipped, got: {log}"
    );
}

#[test]
fn test_rebase_autosquash_amend_replaces_target_message() {
    use git_internal::internal::object::commit::Commit;
    use libra::{command::load_object, internal::head::Head};

    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\n",
        "Feature adds file\n\nOriginal body",
    );
    commit_file_via_cli(
        repo_path,
        "feature.txt",
        "feature\namended\n",
        "amend! Feature adds file\n\nReplacement subject\n\nReplacement body",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch to feature");

    let output = run_libra_command(&["--json", "rebase", "--autosquash", "main"], repo_path);
    assert_cli_success(&output, "autosquash rebase should succeed");

    assert_eq!(
        fs::read_to_string(repo_path.join("feature.txt")).unwrap(),
        "feature\namended\n"
    );

    let _guard = ChangeDirGuard::new(repo_path);
    let runtime = tokio::runtime::Runtime::new().expect("failed to create runtime");
    let head = runtime
        .block_on(Head::current_commit())
        .expect("rebased branch should have HEAD");
    let commit: Commit = load_object(&head).expect("failed to load rebased HEAD commit");
    let (clean_message, _trailers) = parse_commit_msg(&commit.message);
    let subject = clean_message.lines().next().unwrap_or("");
    assert_eq!(subject, "Replacement subject");
    assert!(
        clean_message.contains("Replacement body"),
        "amend commit message should replace target message: {:?}",
        clean_message
    );
    assert!(
        !clean_message.contains("amend! Feature adds file"),
        "amend marker should be stripped from replacement message: {:?}",
        clean_message
    );
    assert!(
        !clean_message.contains("Original body"),
        "amend should not keep target commit message: {:?}",
        clean_message
    );
}

#[test]
fn test_rebase_reapply_cherry_picks_flag_is_accepted() {
    let repo = create_cli_rebase_success_repo();

    let output = run_libra_command(
        &["--json", "rebase", "--reapply-cherry-picks", "main"],
        repo.path(),
    );
    assert_cli_success(&output, "rebase --reapply-cherry-picks");

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["replay_count"], 1);
}

#[test]
fn test_rebase_no_autostash_flag_is_accepted_noop() {
    let repo = create_cli_rebase_success_repo();

    // `--no-autostash` is accepted and a no-op: Libra's rebase never autostashes
    // (it requires a clean tree), so the rebase proceeds normally.
    let output = run_libra_command(&["--json", "rebase", "--no-autostash", "main"], repo.path());
    assert_cli_success(&output, "rebase --no-autostash");

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["replay_count"], 1);
}

#[test]
fn test_rebase_no_rerere_autoupdate_flag_is_accepted_noop() {
    let repo = create_cli_rebase_success_repo();

    // Rerere is disabled by default, so an explicit override remains a no-op
    // for an otherwise clean rebase.
    let output = run_libra_command(
        &["--json", "rebase", "--no-rerere-autoupdate", "main"],
        repo.path(),
    );
    assert_cli_success(&output, "rebase --no-rerere-autoupdate");

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["replay_count"], 1);
}

#[test]
fn rebase_rerere_autoupdate_flags_override_configured_staging() {
    let repo = create_cli_rebase_conflict_ready_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "rerere.enabled", "true"], p),
        "enable rerere",
    );

    // Seed the reusable resolution cache, then restore the feature branch.
    assert_eq!(
        run_libra_command(&["rebase", "main"], p).status.code(),
        Some(128)
    );
    fs::write(p.join("conflict.txt"), "resolved\n").expect("write resolution");
    assert_cli_success(&run_libra_command(&["rerere"], p), "record resolution");
    assert_cli_success(
        &run_libra_command(&["rebase", "--abort"], p),
        "abort seed rebase",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "true"], p),
        "configure auto staging",
    );
    assert_eq!(
        run_libra_command(&["rebase", "--no-rerere-autoupdate", "main"], p)
            .status
            .code(),
        Some(128),
        "explicit off still reports the replayed conflict"
    );
    assert_eq!(
        fs::read_to_string(p.join("conflict.txt")).unwrap(),
        "resolved\n"
    );
    assert!(
        !run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "explicit off must leave replayed content unstaged despite true config"
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--abort"], p),
        "abort explicit-off rebase",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "false"], p),
        "configure no auto staging",
    );
    assert_eq!(
        run_libra_command(&["rebase", "--rerere-autoupdate", "main"], p)
            .status
            .code(),
        Some(128),
        "explicit on still reports the replayed conflict"
    );
    assert_eq!(
        fs::read_to_string(p.join("conflict.txt")).unwrap(),
        "resolved\n"
    );
    assert!(
        run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "explicit on must stage replayed content despite false config"
    );
}

#[test]
fn rebase_rerere_autoupdate_off_survives_conflict_resume() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for path in ["first.txt", "second.txt"] {
        commit_file_via_cli(p, path, "base\n", &format!("base {path}"));
    }
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "topic branch",
    );
    commit_file_via_cli(p, "first.txt", "topic first\n", "topic f1");
    commit_file_via_cli(p, "second.txt", "topic second\n", "topic f2");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit_file_via_cli(p, "first.txt", "main first\n", "main f1");
    commit_file_via_cli(p, "second.txt", "main second\n", "main f2");
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
    assert_cli_success(
        &run_libra_command(&["config", "rerere.enabled", "true"], p),
        "enable rerere",
    );

    // Populate resolutions for both replayed commits, then restore the topic.
    assert_eq!(
        run_libra_command(&["rebase", "main"], p).status.code(),
        Some(128)
    );
    fs::write(p.join("first.txt"), "resolved first\n").unwrap();
    assert_cli_success(&run_libra_command(&["rerere"], p), "record f1 resolution");
    assert_cli_success(
        &run_libra_command(&["add", "first.txt"], p),
        "stage f1 seed",
    );
    assert_eq!(
        run_libra_command(&["rebase", "--continue"], p)
            .status
            .code(),
        Some(128),
        "f2 seed conflict"
    );
    fs::write(p.join("second.txt"), "resolved second\n").unwrap();
    assert_cli_success(&run_libra_command(&["rerere"], p), "record f2 resolution");
    assert_cli_success(
        &run_libra_command(&["rebase", "--abort"], p),
        "abort seed rebase",
    );

    assert_cli_success(
        &run_libra_command(&["config", "rerere.autoUpdate", "true"], p),
        "configure auto staging",
    );
    assert_eq!(
        run_libra_command(&["rebase", "--no-rerere-autoupdate", "main"], p)
            .status
            .code(),
        Some(128),
        "f1 replay stops unstaged"
    );
    assert_cli_success(
        &run_libra_command(&["add", "first.txt"], p),
        "manually stage f1 before the new-process continue",
    );

    // The fresh --continue must use the sidecar's explicit off value for f2.
    assert_eq!(
        run_libra_command(&["rebase", "--continue"], p)
            .status
            .code(),
        Some(128),
        "f2 replay stops after continue"
    );
    assert_eq!(
        fs::read_to_string(p.join("second.txt")).unwrap(),
        "resolved second\n"
    );
    assert!(
        !run_libra_command(&["ls-files", "-u"], p).stdout.is_empty(),
        "persisted explicit off must leave f2's replayed resolution unstaged"
    );
}

#[test]
fn test_rebase_human_start_uses_structured_runner_output() {
    let repo = create_cli_rebase_success_repo();

    let output = run_libra_command(&["rebase", "main"], repo.path());
    assert_cli_success(&output, "human rebase start");
    assert!(output.stderr.is_empty());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Found common ancestor:"),
        "expected common ancestor progress, got: {stdout}"
    );
    assert!(
        stdout.contains("Rebasing 1 commits from `feature` onto `main`..."),
        "expected replay progress, got: {stdout}"
    );
    assert!(
        stdout.contains("Applied:") && stdout.contains("Feature adds file"),
        "expected applied commit summary, got: {stdout}"
    );
    assert!(
        stdout.contains("Successfully rebased branch 'feature' onto"),
        "expected final success message, got: {stdout}"
    );
}

#[test]
fn test_rebase_human_start_conflict_returns_structured_failure() {
    let repo = create_cli_rebase_conflict_ready_repo();

    let output = run_libra_command(&["rebase", "main"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout on conflict, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("fatal: rebase stopped while applying"),
        "unexpected stderr: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.category, "conflict");
    assert_eq!(report.details["paths"][0], "conflict.txt");
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("conflict.txt")),
        "expected conflicted path hint, got {:?}",
        report.hints
    );

    let abort = run_libra_command(&["rebase", "--abort"], repo.path());
    assert_cli_success(&abort, "abort after human rebase conflict");
}

#[test]
fn test_rebase_json_start_outputs_completed_result() {
    let repo = create_cli_rebase_success_repo();

    let output = run_libra_command(&["--json", "rebase", "main"], repo.path());
    assert_cli_success(&output, "json rebase start");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "start");
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["upstream"], "main");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(json["data"]["replay_count"], 1);
    assert_eq!(json["data"]["applied_commits"].as_array().unwrap().len(), 1);
    assert_eq!(
        json["data"]["applied_commits"][0]["subject"],
        "Feature adds file"
    );
    assert!(json["data"]["commit"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["onto"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["common_ancestor"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["previous_commit"].as_str().unwrap().len() >= 7);
}

#[test]
fn test_rebase_machine_start_outputs_single_json_line() {
    let repo = create_cli_rebase_success_repo();

    let output = run_libra_command(&["--machine", "rebase", "main"], repo.path());
    assert_cli_success(&output, "machine rebase start");
    assert!(output.stderr.is_empty());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.lines().count(),
        1,
        "machine rebase output should be exactly one line: {stdout}"
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["action"], "start");
    assert_eq!(json["data"]["status"], "completed");
}

#[test]
fn test_rebase_json_start_outputs_fast_forward_result() {
    let repo = create_cli_rebase_fast_forward_repo();

    let output = run_libra_command(&["--json", "rebase", "main"], repo.path());
    assert_cli_success(&output, "json rebase fast-forward start");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["action"], "start");
    assert_eq!(json["data"]["status"], "fast-forwarded");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(json["data"]["commit"], json["data"]["onto"]);
    assert!(json["data"]["applied_commits"].is_null());
}

#[test]
fn test_rebase_json_start_outputs_already_up_to_date_result() {
    let repo = create_cli_rebase_ahead_repo();

    let output = run_libra_command(&["--json", "rebase", "main"], repo.path());
    assert_cli_success(&output, "json rebase already-up-to-date start");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["action"], "start");
    assert_eq!(json["data"]["status"], "already-up-to-date");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(json["data"]["commit"], json["data"]["previous_commit"]);
    assert!(json["data"]["applied_commits"].is_null());
}

#[test]
fn test_rebase_json_start_conflict_returns_structured_error() {
    let repo = create_cli_rebase_conflict_ready_repo();

    let output = run_libra_command(&["--json", "rebase", "main"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.category, "conflict");
    assert!(
        report.message.contains("rebase stopped while applying"),
        "unexpected message: {}",
        report.message
    );
    assert_eq!(report.details["paths"][0], "conflict.txt");

    let abort = run_libra_command(&["--json", "rebase", "--abort"], repo.path());
    assert_cli_success(&abort, "abort after json rebase conflict");
}

#[test]
fn test_rebase_json_continue_with_unresolved_conflicts_returns_structured_error() {
    let repo = create_cli_rebase_conflict_repo();

    let output = run_libra_command(&["--json", "rebase", "--continue"], repo.path());
    assert_eq!(output.status.code(), Some(128));
    assert!(
        output.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-001");
    assert_eq!(report.category, "conflict");
    assert_eq!(
        report.message,
        "you must resolve all conflicts before continuing"
    );
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("libra add <file>")),
        "expected conflict-resolution hint, got {:?}",
        report.hints
    );
}

#[test]
fn test_rebase_json_continue_outputs_completed_result() {
    let repo = create_cli_rebase_conflict_repo();
    fs::write(repo.path().join("conflict.txt"), "merged\n").expect("failed to resolve conflict");
    let output = run_libra_command(&["add", "conflict.txt"], repo.path());
    assert_cli_success(&output, "failed to stage resolved conflict");

    let output = run_libra_command(&["--json", "rebase", "--continue"], repo.path());
    assert_cli_success(&output, "json rebase continue");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "continue");
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(json["data"]["applied_commits"].as_array().unwrap().len(), 1);
    assert_eq!(
        json["data"]["applied_commits"][0]["subject"],
        "Feature modifies conflict.txt"
    );
    assert!(json["data"]["commit"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["onto"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["previous_commit"].as_str().unwrap().len() >= 7);
}

#[test]
fn test_rebase_machine_skip_outputs_completed_result() {
    let repo = create_cli_rebase_conflict_repo();

    let output = run_libra_command(&["--machine", "rebase", "--skip"], repo.path());
    assert_cli_success(&output, "machine rebase skip");
    assert!(output.stderr.is_empty());

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "rebase");
    assert_eq!(json["data"]["action"], "skip");
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["branch"], "feature");
    assert_eq!(json["data"]["remaining"], 0);
    assert_eq!(
        json["data"]["skipped_subject"],
        "Feature modifies conflict.txt"
    );
    assert!(json["data"]["skipped_commit"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["commit"].as_str().unwrap().len() >= 7);
    assert!(json["data"]["onto"].as_str().unwrap().len() >= 7);
}

fn commit_messages_from_head(start: &ObjectHash, max: usize) -> Vec<String> {
    let mut messages = Vec::new();
    let mut current = Some(*start);
    while let Some(hash) = current {
        let commit = load_object::<Commit>(&hash).unwrap();
        let (message, _) = parse_commit_msg(&commit.message);
        messages.push(message.trim().to_string());

        current = commit.parent_commit_ids.first().copied();
        if messages.len() >= max {
            break;
        }
    }
    messages
}

#[tokio::test]
#[serial(cwd)]
async fn test_basic_rebase() {
    use libra::internal::head::Head;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commits on master
    fs::write(temp_path.path().join("file.txt"), "content1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C1: Add file.txt on master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "content1\ncontent2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C2: Modify file.txt on master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create and switch to feature branch
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // 3. Create commits on feature branch
    fs::write(temp_path.path().join("feature_a.txt"), "featureA").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature_a.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("F1: Add feature_a.txt on feature branch".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write(temp_path.path().join("feature_b.txt"), "featureB").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature_b.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("F2: Add feature_b.txt on feature branch".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Switch back to master and make it diverge
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("master_only.txt"), "master_change").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["master_only.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("C3: Add master_only.txt on master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 5. Switch back to feature and perform rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 6. Verify the rebase result
    // Check that all files exist after rebase
    assert!(temp_path.path().join("file.txt").exists());
    assert!(temp_path.path().join("feature_a.txt").exists());
    assert!(temp_path.path().join("feature_b.txt").exists());
    assert!(temp_path.path().join("master_only.txt").exists());

    // Check file contents
    assert_eq!(
        fs::read_to_string(temp_path.path().join("file.txt")).unwrap(),
        "content1\ncontent2"
    );
    assert_eq!(
        fs::read_to_string(temp_path.path().join("feature_a.txt")).unwrap(),
        "featureA"
    );
    assert_eq!(
        fs::read_to_string(temp_path.path().join("feature_b.txt")).unwrap(),
        "featureB"
    );
    assert_eq!(
        fs::read_to_string(temp_path.path().join("master_only.txt")).unwrap(),
        "master_change"
    );

    let head_commit = Head::current_commit().await.expect("expected HEAD commit");
    let messages = commit_messages_from_head(&head_commit, 5);
    assert_eq!(
        messages,
        vec![
            "F2: Add feature_b.txt on feature branch",
            "F1: Add feature_a.txt on feature branch",
            "C3: Add master_only.txt on master",
            "C2: Modify file.txt on master",
            "C1: Add file.txt on master"
        ]
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_preserves_untracked_files() {
    use libra::internal::head::Head;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("file.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch and add a commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("feature.txt"), "feature").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Advance master to force a real rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "base\nmaster").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Advance master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch back to feature and create an untracked file
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    let feature_head_before = Head::current_commit().await.unwrap();
    fs::write(temp_path.path().join("notes.txt"), "keep me").unwrap();

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    let feature_head_after = Head::current_commit().await.unwrap();
    assert_ne!(
        feature_head_after, feature_head_before,
        "Rebase should move feature HEAD"
    );

    let file_contents = fs::read_to_string(temp_path.path().join("file.txt")).unwrap();
    assert_eq!(file_contents, "base\nmaster");

    let notes_contents = fs::read_to_string(temp_path.path().join("notes.txt")).unwrap();
    assert_eq!(notes_contents, "keep me");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_already_up_to_date() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create commits on master
    fs::write(temp_path.path().join("file1.txt"), "content1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file1.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("First commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write(temp_path.path().join("file2.txt"), "content2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file2.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Second commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch from current master (no divergence)
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Try to rebase feature onto master (should be up to date)
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Should complete without errors (already up to date)
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_abort_when_no_rebase_in_progress() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create initial commit on master
    fs::write(temp_path.path().join("file.txt"), "base content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch and make a commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("feature.txt"), "feature content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch back to master and make a conflicting commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("master.txt"), "master content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["master.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch back to feature
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Start rebase
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    let head_before_abort = Head::current_commit().await.expect("expected HEAD commit");
    let messages_before_abort = commit_messages_from_head(&head_before_abort, 3);
    assert_eq!(
        messages_before_abort,
        vec!["Feature commit", "Master commit", "Initial commit"]
    );

    // Rebase should complete (no conflict in this case)
    // But let's test abort when no rebase is in progress
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    let head_after_abort = Head::current_commit().await.expect("expected HEAD commit");
    assert_eq!(
        head_after_abort, head_before_abort,
        "Abort without rebase should not move HEAD"
    );
    let messages_after_abort = commit_messages_from_head(&head_after_abort, 3);
    assert_eq!(messages_after_abort, messages_before_abort);

    // Should handle gracefully (no rebase in progress)
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state")
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_abort_restores_branch_after_finalize_failure() {
    use std::collections::VecDeque;

    use libra::{
        command::rebase::RebaseState,
        internal::{branch::Branch, head::Head},
    };

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create base commit on master
    fs::write(temp_path.path().join("base.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch and commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    fs::write(temp_path.path().join("feature.txt"), "feature").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let orig_head = Head::current_commit().await.expect("expected feature HEAD");

    // Advance master to force a rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    fs::write(temp_path.path().join("master.txt"), "main").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["master.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let master_head = Head::current_commit().await.expect("expected master HEAD");

    // Rebase feature onto master
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    let rebased_head = Head::current_commit().await.expect("expected rebased HEAD");
    assert_ne!(
        rebased_head, orig_head,
        "rebase should rewrite the feature tip"
    );
    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md —
    // storage errors no longer collapse into "feature branch should exist".
    let branch_after_rebase = Branch::find_branch_result("feature", None)
        .await
        .expect("failed to query feature branch")
        .expect("feature branch should exist");
    assert_eq!(branch_after_rebase.commit, rebased_head);

    // Simulate a failed finalize: branch already moved, but rebase state still exists.
    let state = RebaseState {
        head_name: "feature".to_string(),
        onto: master_head,
        orig_head,
        todo: VecDeque::new(),
        todo_actions: VecDeque::new(),
        done: Vec::new(),
        stopped_sha: None,
        current_head: rebased_head,
        autosquash: false,
        empty_mode: libra::command::rebase::RebaseEmptyMode::Keep,
    };
    state
        .save()
        .await
        .expect("failed to save simulated rebase state");
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state")
    );

    // Abort should restore the original branch ref.
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Migrated from lossy `Branch::find_branch` per docs/development/commands/branch.md.
    let branch_after_abort = Branch::find_branch_result("feature", None)
        .await
        .expect("failed to query feature branch after abort")
        .expect("feature branch should exist");
    assert_eq!(
        branch_after_abort.commit, orig_head,
        "abort should restore branch ref to orig_head"
    );
    let head_after_abort = Head::current_commit().await.expect("expected HEAD commit");
    assert_eq!(
        head_after_abort, orig_head,
        "abort should restore HEAD to orig_head"
    );
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state")
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_continue_no_rebase() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create initial commit
    fs::write(temp_path.path().join("file.txt"), "content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Try to continue when no rebase is in progress
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: true,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Should handle gracefully (outputs error message)
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_skip_no_rebase() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create initial commit
    fs::write(temp_path.path().join("file.txt"), "content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Initial commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Try to skip when no rebase is in progress
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: false,
        skip: true,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Should handle gracefully (outputs error message)
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_with_conflict_and_abort() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commit on master with a file
    fs::write(temp_path.path().join("conflict.txt"), "base content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create feature branch and modify the file
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(
        temp_path.path().join("conflict.txt"),
        "feature modification",
    )
    .unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature modifies conflict.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Switch to master and make a conflicting modification
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "master modification").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master modifies conflict.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Switch back to feature and attempt rebase (should conflict)
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 5. Rebase should be in progress (conflict should have stopped it)
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    // Verify conflict markers in file
    let content = fs::read_to_string(temp_path.path().join("conflict.txt")).unwrap();
    assert!(
        content.contains("<<<<<<<") || content.contains("=======") || content.contains(">>>>>>>"),
        "Expected conflict markers in file"
    );

    // 6. Abort the rebase
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 7. Verify rebase is no longer in progress
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should not be in progress after abort"
    );

    // 8. Verify we're back on feature branch
    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should be back on feature branch"),
        _ => panic!("Should be on a branch after abort"),
    }

    // 9. Verify file content is restored to feature branch version
    let restored_content = fs::read_to_string(temp_path.path().join("conflict.txt")).unwrap();
    assert_eq!(
        restored_content, "feature modification",
        "File should be restored to feature branch content after abort"
    );

    let head_commit = Head::current_commit().await.expect("expected HEAD commit");
    let messages = commit_messages_from_head(&head_commit, 2);
    assert_eq!(
        messages,
        vec!["Feature modifies conflict.txt", "Base commit"]
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_binary_conflict_writes_markers() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let file_path = temp_path.path().join("binary.bin");
    let base_bytes = vec![0x00, 0xFF, 0x01, 0x02];
    let feature_bytes = vec![0x10, 0xFF, 0x20, 0x21];
    let master_bytes = vec![0x30, 0xFF, 0x40, 0x41];

    // 1. Base commit on master with binary content
    fs::write(&file_path, &base_bytes).unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["binary.bin".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base binary".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Feature branch modifies binary content
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    fs::write(&file_path, &feature_bytes).unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["binary.bin".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature binary".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Master modifies binary content differently
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    fs::write(&file_path, &master_bytes).unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["binary.bin".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master binary".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Rebase feature onto master (should conflict)
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    // Binary conflict should still write conflict markers for resolution.
    let current = fs::read_to_string(&file_path).unwrap();
    assert!(
        current.contains("<<<<<<< HEAD"),
        "Expected conflict markers in binary conflict file"
    );
    assert!(
        current.contains("[binary content, 4 bytes]"),
        "Expected binary placeholder content"
    );

    // Cleanup: abort rebase
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should not be in progress after abort"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_with_conflict_and_skip() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commit on master
    fs::write(temp_path.path().join("conflict.txt"), "base content").unwrap();
    fs::write(temp_path.path().join("other.txt"), "other base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string(), "other.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create feature branch with two commits
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // First feature commit - will conflict
    fs::write(
        temp_path.path().join("conflict.txt"),
        "feature modification",
    )
    .unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit 1 - conflicts".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Second feature commit - no conflict
    fs::write(
        temp_path.path().join("feature_only.txt"),
        "feature only content",
    )
    .unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["feature_only.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit 2 - no conflict".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Switch to master and make a conflicting change
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "master modification").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master modifies conflict.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Switch back to feature and attempt rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 5. Rebase should stop due to conflict; skip the conflicting commit
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: false,
        skip: true,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // After skip, rebase should complete and apply the non-conflicting commit
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should complete after skip"
    );
    assert!(
        temp_path.path().join("feature_only.txt").exists(),
        "feature_only.txt should exist after skip and continue"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_with_conflict_and_continue() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commit on master
    fs::write(temp_path.path().join("conflict.txt"), "base content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create feature branch and modify the file
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(
        temp_path.path().join("conflict.txt"),
        "feature modification",
    )
    .unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature modifies conflict.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Switch to master and make a conflicting modification
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "master modification").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master modifies conflict.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Switch back to feature and attempt rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 5. Rebase should stop due to conflict, resolve it and continue
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    // Resolve the conflict by writing merged content
    fs::write(
        temp_path.path().join("conflict.txt"),
        "merged content from both branches",
    )
    .unwrap();

    // Stage the resolved file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    // Continue the rebase
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: true,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Verify rebase completed
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should be complete after continue"
    );

    // Verify the merged content
    let final_content = fs::read_to_string(temp_path.path().join("conflict.txt")).unwrap();
    assert_eq!(
        final_content, "merged content from both branches",
        "File should contain merged content"
    );

    // Verify we're on feature branch
    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should be on feature branch"),
        _ => panic!("Should be on a branch after rebase"),
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_multiple_commits_partial_conflict() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commit on master
    fs::write(temp_path.path().join("file1.txt"), "base1").unwrap();
    fs::write(temp_path.path().join("file2.txt"), "base2").unwrap();
    fs::write(temp_path.path().join("file3.txt"), "base3").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![
            "file1.txt".to_string(),
            "file2.txt".to_string(),
            "file3.txt".to_string(),
        ],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit with 3 files".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create feature branch with 3 commits
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Commit 1: modify file1 (will conflict)
    fs::write(temp_path.path().join("file1.txt"), "feature1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file1.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("F1: modify file1".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Commit 2: add new file (no conflict)
    fs::write(
        temp_path.path().join("new_feature.txt"),
        "new feature content",
    )
    .unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["new_feature.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("F2: add new_feature.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Commit 3: modify file3 (no conflict)
    fs::write(temp_path.path().join("file3.txt"), "feature3").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file3.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("F3: modify file3".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Switch to master and make conflicting change to file1
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file1.txt"), "master1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file1.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("M1: modify file1".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Switch back to feature and attempt rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 5. Handle conflicts - skip the first conflicting commit
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    // Skip the conflicting commit (F1)
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: false,
        skip: true,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // The remaining commits (F2 and F3) should apply without conflict
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should complete after skip"
    );

    // Verify file1 has master's content (since we skipped feature's change)
    let file1_content = fs::read_to_string(temp_path.path().join("file1.txt")).unwrap();
    assert_eq!(
        file1_content, "master1",
        "file1 should have master's content after skip"
    );

    // Verify new_feature.txt exists (from F2)
    assert!(
        temp_path.path().join("new_feature.txt").exists(),
        "new_feature.txt should exist from commit F2"
    );

    // Verify file3 has feature's content (from F3)
    let file3_content = fs::read_to_string(temp_path.path().join("file3.txt")).unwrap();
    assert_eq!(
        file3_content, "feature3",
        "file3 should have feature's content from F3"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_state_persistence() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // 1. Create initial commit
    fs::write(temp_path.path().join("file.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 2. Create feature branch with conflicting change
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "feature").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 3. Create conflicting change on master
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "main").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // 4. Start rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // 5. Check state persistence
    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    // Verify legacy state files are not created
    let rebase_dir = temp_path.path().join(".libra/rebase-merge");
    assert!(
        !rebase_dir.exists(),
        "legacy rebase-merge directory should not be created"
    );

    // Load and verify state
    let state = RebaseState::load()
        .await
        .expect("Should be able to load state");
    assert_eq!(state.head_name, "feature", "head_name should be 'feature'");
    assert!(
        state.stopped_sha.is_some(),
        "stopped_sha should be set during conflict"
    );

    // Clean up - abort the rebase
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    // Verify state is cleaned up
    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase state should be cleaned up after abort"
    );
    assert!(
        !rebase_dir.exists(),
        "legacy rebase-merge directory should not exist after abort"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_fast_forward_branch_behind() {
    use libra::internal::head::Head;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Initial commit on master
    fs::write(temp_path.path().join("file.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch at the same commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Advance master by one commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "master-advance").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Advance master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let master_head = Head::current_commit().await.unwrap();

    // Rebase feature onto master (fast-forward)
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should be on feature branch"),
        _ => panic!("Should be on a branch after fast-forward"),
    }

    let feature_head = Head::current_commit().await.unwrap();
    assert_eq!(
        feature_head, master_head,
        "Feature should fast-forward to master"
    );

    let content = fs::read_to_string(temp_path.path().join("file.txt")).unwrap();
    assert_eq!(content, "master-advance");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_fast_forward_blocks_dirty_workdir() {
    use libra::internal::head::Head;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("file.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch at base
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Advance master by one commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "master-advance").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Advance master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch to feature and introduce a dirty tracked file
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    let feature_head = Head::current_commit().await.unwrap();
    fs::write(temp_path.path().join("file.txt"), "local-modification").unwrap();

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should stay on feature branch"),
        _ => panic!("Should be on a branch after failed fast-forward"),
    }

    let feature_head_after = Head::current_commit().await.unwrap();
    assert_eq!(
        feature_head_after, feature_head,
        "Feature should not move with dirty workdir"
    );

    let content = fs::read_to_string(temp_path.path().join("file.txt")).unwrap();
    assert_eq!(content, "local-modification");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_fast_forward_blocks_untracked_overwrite() {
    use libra::internal::head::Head;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("base.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["base.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch at base
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    // Advance master with a new file that will conflict with untracked
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("new.txt"), "master-content").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["new.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Add new.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch to feature and create untracked file that would be overwritten
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    let feature_head = Head::current_commit().await.unwrap();
    fs::write(temp_path.path().join("new.txt"), "local-untracked").unwrap();

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should stay on feature branch"),
        _ => panic!("Should be on a branch after failed fast-forward"),
    }

    let feature_head_after = Head::current_commit().await.unwrap();
    assert_eq!(
        feature_head_after, feature_head,
        "Feature should not move when untracked would be overwritten"
    );

    let content = fs::read_to_string(temp_path.path().join("new.txt")).unwrap();
    assert_eq!(content, "local-untracked");
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_blocks_dirty_workdir_non_fast_forward() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("file.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create feature branch and add a commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "feature").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Advance master to force a non-fast-forward rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("file.txt"), "main").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Advance master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Switch back to feature and introduce a dirty tracked file
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    let feature_head = Head::current_commit().await.unwrap();
    fs::write(temp_path.path().join("file.txt"), "dirty").unwrap();

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature", "Should stay on feature branch"),
        _ => panic!("Should be on a branch after failed rebase"),
    }

    let feature_head_after = Head::current_commit().await.unwrap();
    assert_eq!(
        feature_head_after, feature_head,
        "Feature should not move with dirty workdir"
    );

    let content = fs::read_to_string(temp_path.path().join("file.txt")).unwrap();
    assert_eq!(content, "dirty");

    assert!(
        !RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state")
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_conflict_preserves_non_conflicting_workdir() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("conflict.txt"), "base").unwrap();
    fs::write(temp_path.path().join("clean.txt"), "base-clean").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string(), "clean.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Feature commit modifies both files (conflict + clean)
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "feature-conflict").unwrap();
    fs::write(temp_path.path().join("clean.txt"), "feature-clean").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string(), "clean.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature changes".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Master conflicting change
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "master-conflict").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master conflict".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Rebase feature onto master; should stop with conflict
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    let clean_content = fs::read_to_string(temp_path.path().join("clean.txt")).unwrap();
    assert_eq!(
        clean_content, "feature-clean",
        "Non-conflicting file should be updated in workdir"
    );

    // Clean up
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_conflict_does_not_overwrite_untracked_paths() {
    use libra::command::rebase::RebaseState;

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("conflict.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Feature commit adds a file and changes conflict.txt
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "feature").unwrap();
    fs::write(temp_path.path().join("new.txt"), "added").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string(), "new.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature adds new.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Remove the file so HEAD no longer tracks it.
    fs::remove_file(temp_path.path().join("new.txt")).unwrap();
    commit::execute(CommitArgs {
        message: Some("Feature removes new.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: true,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Master conflicting change
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "main").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master conflict".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Rebase feature onto master with an untracked file at the added path.
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("new.txt"), "keep me").unwrap();

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    let new_content = fs::read_to_string(temp_path.path().join("new.txt")).unwrap();
    assert_eq!(new_content, "keep me");

    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected rebase to stop for untracked overwrite"
    );

    // Clean up
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_continue_requires_resolution() {
    use libra::{command::rebase::RebaseState, internal::head::Head};

    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Base commit on master
    fs::write(temp_path.path().join("conflict.txt"), "base").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Feature commit
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some("feature".to_string()),
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "feature").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Feature".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Master conflict
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("main".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    fs::write(temp_path.path().join("conflict.txt"), "main").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["conflict.txt".to_string()],
        all: false,
        update: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        refresh: false,
        force: false,

        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;
    commit::execute(CommitArgs {
        message: Some("Master".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Start rebase
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("feature".to_string()),
        create: None,
        force_create: None,
        orphan: None,
        detach: false,
        track: None,
        no_track: false,
        force: false,
        ignore_other_worktrees: false,
        guess: false,
        no_guess: false,
    })
    .await;

    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: Some("main".to_string()),
        continue_rebase: false,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Expected conflict to stop rebase"
    );

    let head_before = Head::current_commit().await.unwrap();

    // Continue without resolving conflicts
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: true,
        abort: false,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;

    assert!(
        RebaseState::is_in_progress()
            .await
            .expect("failed to query rebase state"),
        "Rebase should remain in progress after unresolved continue"
    );
    let head_after = Head::current_commit().await.unwrap();
    assert_eq!(head_before, head_after, "HEAD should not move");

    // Clean up
    execute(RebaseArgs {
        rerere_autoupdate: false,
        no_rerere_autoupdate: false,
        keep_empty: false,
        no_keep_empty: false,
        empty: None,
        autostash: false,
        no_autostash: false,
        exec: Vec::new(),
        update_refs: false,
        no_update_refs: false,
        fork_point: false,
        no_fork_point: false,
        onto: None,
        branch: None,
        upstream: None,
        continue_rebase: false,
        abort: true,
        skip: false,
        root: false,
        interactive: false,
        edit_todo: false,
        autosquash: false,
        no_autosquash: false,
        reapply_cherry_picks: false,
        ..Default::default()
    })
    .await;
}

/// `libra rebase --help` surfaces the EXAMPLES banner so users see the
/// four mode invocations (start / `--continue` / `--skip` / `--abort`)
/// plus the JSON variant before they have to deal with conflict state.
/// Cross-cutting `--help` EXAMPLES rollout per
/// `docs/development/commands/_general.md` item B.
#[test]
fn test_rebase_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for rebase --help");
    let output = run_libra_command(&["rebase", "--help"], repo.path());
    assert!(
        output.status.success(),
        "rebase --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "rebase --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "libra rebase main",
        "libra rebase --continue",
        "libra rebase --skip",
        "libra rebase --abort",
        "libra rebase --json main",
    ] {
        assert!(
            stdout.contains(invocation),
            "rebase --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

// ── PR-14: rebase --onto <newbase> [<upstream>] [<branch>] ──────────────────

/// Resolve a revision to its full OID via the CLI.
fn rev_parse_cli(repo: &Path, rev: &str) -> String {
    let output = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&output, &format!("rev-parse {rev}"));
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// HEAD-first first-parent commit messages via `log --oneline`.
fn log_messages_cli(repo: &Path) -> Vec<String> {
    let output = run_libra_command(&["log", "--oneline"], repo);
    assert_cli_success(&output, "log --oneline");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            line.split_once(' ')
                .map(|(_, msg)| msg)
                .unwrap_or("")
                .trim()
                .to_string()
        })
        .collect()
}

/// Build `base -> A` on main; `topic` (from A) -> `T1, T2`; main -> `B`. Returns
/// `(repo, A_oid, B_oid)`. Leaves `topic` checked out. The `A..topic` range is
/// `{T1, T2}`; `B` is the newbase candidate.
fn create_cli_rebase_onto_repo() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("failed to create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    commit_file_via_cli(p, "base.txt", "base\n", "base");
    commit_file_via_cli(p, "a.txt", "a\n", "A");
    let a = rev_parse_cli(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch -c topic",
    );
    commit_file_via_cli(p, "t1.txt", "t1\n", "T1");
    commit_file_via_cli(p, "t2.txt", "t2\n", "T2");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit_file_via_cli(p, "b.txt", "b\n", "B");
    let b = rev_parse_cli(p, "HEAD");

    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
    (repo, a, b)
}

#[test]
fn test_rebase_onto_basic_graph_replays_range_onto_newbase() {
    let (repo, a, _b) = create_cli_rebase_onto_repo();
    let p = repo.path();

    let output = run_libra_command(&["--json", "rebase", "--onto", "main", &a], p);
    assert_cli_success(&output, "rebase --onto main <A>");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["status"], "completed");
    assert_eq!(json["data"]["replay_count"], 2);

    // topic must land T1/T2 onto B: base -> A -> B -> T1' -> T2' (HEAD-first).
    let msgs = log_messages_cli(p);
    assert!(msgs.len() >= 5, "unexpected history: {msgs:?}");
    assert_eq!(
        &msgs[..5],
        &["T2", "T1", "B", "A", "base"],
        "range A..topic must replay onto B, got: {msgs:?}"
    );
}

#[test]
fn test_rebase_onto_json_distinguishes_onto_from_upstream() {
    let (repo, a, b) = create_cli_rebase_onto_repo();

    let output = run_libra_command(&["--json", "rebase", "--onto", &b, &a], repo.path());
    assert_cli_success(&output, "rebase --onto <B> <A>");
    let json = parse_json_stdout(&output);
    assert_eq!(
        json["data"]["onto"].as_str().unwrap(),
        b,
        "onto must be the newbase OID, not the upstream"
    );
    assert_eq!(
        json["data"]["upstream"].as_str().unwrap(),
        a,
        "upstream must be the upstream argument"
    );
    assert_eq!(json["data"]["replay_count"], 2);
}

#[test]
fn test_rebase_without_onto_lands_on_upstream() {
    let repo = create_cli_rebase_success_repo();
    let p = repo.path();

    let main_oid = rev_parse_cli(p, "main");
    let output = run_libra_command(&["--json", "rebase", "main"], p);
    assert_cli_success(&output, "plain rebase main");
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["status"], "completed");
    // Plain rebase: the landing point IS the upstream commit.
    assert_eq!(json["data"]["onto"].as_str().unwrap(), main_oid);
    assert_eq!(json["data"]["upstream"], "main");
}

#[test]
fn test_rebase_onto_empty_range_does_not_move_branch() {
    let repo = tempdir().expect("failed to create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    commit_file_via_cli(p, "base.txt", "base\n", "base");
    commit_file_via_cli(p, "a.txt", "a\n", "A");
    let a = rev_parse_cli(p, "HEAD");

    // topic stays AT A (no extra commits) -> A..topic is empty.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch -c topic",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit_file_via_cli(p, "b.txt", "b\n", "B");
    let b = rev_parse_cli(p, "main");
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");

    let topic_before = rev_parse_cli(p, "topic");
    let output = run_libra_command(&["--json", "rebase", "--onto", &b, &a], p);
    assert_cli_success(&output, "rebase --onto B A (empty range)");
    let json = parse_json_stdout(&output);
    assert!(
        matches!(
            json["data"]["status"].as_str(),
            Some("no-commits") | Some("already-up-to-date")
        ),
        "empty range must not replay, status: {}",
        json["data"]["status"]
    );
    assert_eq!(json["data"]["onto"].as_str().unwrap(), b);
    assert_eq!(
        rev_parse_cli(p, "topic"),
        topic_before,
        "an empty --onto range must not move the branch"
    );
}

#[test]
fn test_rebase_onto_conflict_then_continue() {
    let repo = tempdir().expect("failed to create temp repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    commit_file_via_cli(p, "conflict.txt", "base\n", "base");
    commit_file_via_cli(p, "a.txt", "a\n", "A");
    let a = rev_parse_cli(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch -c topic",
    );
    commit_file_via_cli(p, "conflict.txt", "topic\n", "T edits conflict");

    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    commit_file_via_cli(p, "conflict.txt", "newbase\n", "B edits conflict");

    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");

    // Replaying T (base->topic) onto B (conflict=newbase) conflicts.
    let output = run_libra_command(&["rebase", "--onto", "main", &a], p);
    assert_eq!(
        output.status.code(),
        Some(128),
        "expected a replay conflict"
    );
    let conflicted = fs::read_to_string(p.join("conflict.txt")).unwrap();
    assert!(
        conflicted.contains("<<<<<<<"),
        "expected conflict markers: {conflicted}"
    );

    // Resolve and continue.
    fs::write(p.join("conflict.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "stage resolution",
    );
    let cont = run_libra_command(&["--json", "rebase", "--continue"], p);
    assert_cli_success(&cont, "rebase --continue after onto conflict");

    // topic landed on B: base -> A -> B -> T' (HEAD-first).
    let msgs = log_messages_cli(p);
    assert_eq!(
        &msgs[..4],
        &["T edits conflict", "B edits conflict", "A", "base"],
        "continued rebase must land on the newbase chain, got: {msgs:?}"
    );
}

#[test]
fn test_rebase_onto_with_branch_positional_switches_first() {
    let (repo, a, _b) = create_cli_rebase_onto_repo();
    let p = repo.path();

    // Move off topic, then name it as the third positional.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let output = run_libra_command(&["--json", "rebase", "--onto", "main", &a, "topic"], p);
    assert_cli_success(&output, "rebase --onto main A topic");

    let current = run_libra_command(&["branch", "--show-current"], p);
    assert_eq!(
        String::from_utf8_lossy(&current.stdout).trim(),
        "topic",
        "the named <branch> must be checked out"
    );
    let msgs = log_messages_cli(p);
    assert_eq!(
        &msgs[..5],
        &["T2", "T1", "B", "A", "base"],
        "history: {msgs:?}"
    );
}

#[test]
fn test_rebase_onto_nonexistent_branch_fails() {
    let (repo, a, _b) = create_cli_rebase_onto_repo();
    let output = run_libra_command(
        &["rebase", "--onto", "main", &a, "no-such-branch"],
        repo.path(),
    );
    assert_ne!(
        output.status.code(),
        Some(0),
        "a missing <branch> must fail rather than silently rebase the current branch"
    );
}

#[test]
fn test_rebase_onto_unresolvable_newbase_fails() {
    let (repo, a, _b) = create_cli_rebase_onto_repo();
    let output = run_libra_command(&["rebase", "--onto", "does-not-exist", &a], repo.path());
    assert_ne!(
        output.status.code(),
        Some(0),
        "unresolvable --onto must fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does-not-exist"),
        "error should name the bad --onto target, got: {stderr}"
    );
}

#[test]
fn test_rebase_help_lists_onto_and_examples() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["rebase", "--help"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("--onto"),
        "rebase --help must list --onto: {stdout}"
    );
    assert!(
        stdout.contains("EXAMPLES:"),
        "rebase --help must render the EXAMPLES banner: {stdout}"
    );
}

#[test]
fn test_rebase_keep_empty_is_accepted_noop_and_preserves_empty_commit() {
    // Libra's rebase keeps empty commits by default, so `--keep-empty` (which
    // explicitly requests that default) is an accepted no-op: it must not error,
    // and the empty commit must survive the rebase.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // dev branch: an empty commit followed by a real one.
    assert_cli_success(&run_libra_command(&["branch", "dev"], p), "branch dev");
    assert_cli_success(&run_libra_command(&["checkout", "dev"], p), "checkout dev");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "empty-commit",
                "--no-verify",
            ],
            p,
        ),
        "empty commit",
    );
    fs::write(p.join("dev.txt"), "dev\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev.txt"], p), "add dev.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "real-dev", "--no-verify"], p),
        "real dev commit",
    );

    // Advance main.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    fs::write(p.join("main.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-advance", "--no-verify"], p),
        "main advance",
    );

    // Rebase dev onto main with --keep-empty: accepted, succeeds, empty commit kept.
    assert_cli_success(
        &run_libra_command(&["checkout", "dev"], p),
        "checkout dev again",
    );
    let out = run_libra_command(&["rebase", "--keep-empty", "main"], p);
    assert_cli_success(&out, "rebase --keep-empty");
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        log.contains("empty-commit"),
        "--keep-empty must preserve the empty commit through the rebase:\n{log}"
    );
    assert!(
        log.contains("real-dev") && log.contains("main-advance"),
        "rebase should have replayed dev onto the advanced main:\n{log}"
    );
}

#[test]
fn test_rebase_no_keep_empty_drops_start_empty_commits() {
    // `--no-keep-empty` drops commits that are already empty in the source history
    // (no change vs their parent), while a real commit is still replayed. The
    // default (and `--keep-empty`) keeps the empty commit.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // dev: an empty commit followed by a real one.
    assert_cli_success(&run_libra_command(&["branch", "dev"], p), "branch dev");
    assert_cli_success(&run_libra_command(&["checkout", "dev"], p), "checkout dev");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "empty-commit",
                "--no-verify",
            ],
            p,
        ),
        "empty commit",
    );
    std::fs::write(p.join("dev.txt"), "dev\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "dev.txt"], p), "add dev.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "real-dev", "--no-verify"], p),
        "real dev commit",
    );

    // Advance main so the rebase actually replays.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    std::fs::write(p.join("main.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-advance", "--no-verify"], p),
        "main advance",
    );

    // rebase --no-keep-empty: the empty commit is dropped, the real one replayed.
    assert_cli_success(
        &run_libra_command(&["checkout", "dev"], p),
        "checkout dev again",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--no-keep-empty", "main"], p),
        "rebase --no-keep-empty",
    );
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        !log.contains("empty-commit"),
        "--no-keep-empty must drop the start-empty commit:\n{log}"
    );
    assert!(
        log.contains("real-dev") && log.contains("main-advance"),
        "the real commit is still replayed onto the advanced main:\n{log}"
    );
}

#[test]
fn test_rebase_no_keep_empty_all_empty_range_moves_branch_to_base() {
    // When `--no-keep-empty` drops EVERY commit in the range (all start-empty),
    // the branch must still be rebased onto the advanced upstream — not left at
    // its old tip with the empty commits silently retained.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // dev: only empty commits.
    assert_cli_success(&run_libra_command(&["branch", "dev"], p), "branch dev");
    assert_cli_success(&run_libra_command(&["checkout", "dev"], p), "checkout dev");
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "empty-1", "--no-verify"],
            p,
        ),
        "empty-1",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--allow-empty", "-m", "empty-2", "--no-verify"],
            p,
        ),
        "empty-2",
    );

    // Advance main.
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    std::fs::write(p.join("main.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main-advance", "--no-verify"], p),
        "main advance",
    );
    let main_tip = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout)
        .trim()
        .to_string();

    // rebase --no-keep-empty: all commits dropped, dev moves to main's tip.
    assert_cli_success(
        &run_libra_command(&["checkout", "dev"], p),
        "checkout dev again",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--no-keep-empty", "main"], p),
        "rebase --no-keep-empty (all empty)",
    );
    let dev_tip = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_eq!(
        dev_tip, main_tip,
        "dev with only empty commits must rebase onto main's tip, not stay put"
    );
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        !log.contains("empty-1") && !log.contains("empty-2"),
        "all start-empty commits must be dropped:\n{log}"
    );
}

/// Build a repo where `topic` has a commit that BECOMES empty when rebased onto
/// `main` (both add the identical change) plus a genuinely new commit. Leaves
/// HEAD on `topic`, with `main` as the rebase upstream.
fn build_become_empty_rebase_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "branch topic",
    );
    std::fs::write(p.join("shared.txt"), "X\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add topic X");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic adds X", "--no-verify"], p),
        "commit topic X",
    );
    std::fs::write(p.join("shared.txt"), "X\nY\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add topic Y");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic adds Y", "--no-verify"], p),
        "commit topic Y",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "X\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main X");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main adds X", "--no-verify"], p),
        "commit main X",
    );
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
    repo
}

/// `--empty=drop` skips a commit that becomes empty after replay (its change is
/// already on the new base), reporting the git-style `dropping … upstream`
/// notice, while still replaying the genuinely-new commit.
#[test]
fn test_rebase_empty_drop_skips_become_empty_commit() {
    let repo = build_become_empty_rebase_repo();
    let p = repo.path();
    let out = run_libra_command(&["rebase", "--empty=drop", "main"], p);
    assert_cli_success(&out, "rebase --empty=drop");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("dropping")
            && stdout.contains("topic adds X")
            && stdout.contains("already upstream"),
        "--empty=drop reports the dropped become-empty commit:\n{stdout}"
    );
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        log.contains("topic adds Y"),
        "the new commit is replayed:\n{log}"
    );
    assert!(
        !log.contains("topic adds X"),
        "the become-empty commit was dropped:\n{log}"
    );
    assert!(log.contains("main adds X"), "main's commit remains:\n{log}");
}

/// Without `--empty` (Libra's default) the become-empty commit is KEPT — an
/// intentional divergence from Git, which drops it.
#[test]
fn test_rebase_empty_default_keeps_become_empty_commit() {
    let repo = build_become_empty_rebase_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["rebase", "main"], p),
        "rebase (default keep)",
    );
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        log.contains("topic adds X") && log.contains("topic adds Y"),
        "default rebase keeps the become-empty commit:\n{log}"
    );
}

/// `--empty=stop`/`--empty=ask` (valid Git modes Libra does not support) and any
/// unknown value are usage errors (exit 129) naming `--empty`.
#[test]
fn test_rebase_empty_invalid_mode_rejected() {
    let repo = build_become_empty_rebase_repo();
    let p = repo.path();
    for mode in ["stop", "ask", "bogus"] {
        let out = run_libra_command(&["rebase", &format!("--empty={mode}"), "main"], p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "--empty={mode} is a usage error: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--empty"),
            "--empty={mode} error names --empty"
        );
    }
}

/// `--empty=drop` survives a conflict + `--continue`: the mode round-trips
/// through `RebaseState`, so a LATER commit that becomes empty is dropped when
/// the resume reaches it (not replayed as an empty commit).
#[test]
fn test_rebase_empty_drop_survives_conflict_resume() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // topic: f1 conflicts on conflict.txt; f2 adds shared.txt=S (will become empty).
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "branch topic",
    );
    std::fs::write(p.join("conflict.txt"), "topic-line\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add f1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic f1", "--no-verify"], p),
        "commit f1",
    );
    std::fs::write(p.join("shared.txt"), "S\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic f2 adds S", "--no-verify"], p),
        "commit f2",
    );
    // main: conflicting edit to conflict.txt AND already add the identical shared.txt.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("conflict.txt"), "main-line\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "add main edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main edits conflict", "--no-verify"], p),
        "commit main edit",
    );
    std::fs::write(p.join("shared.txt"), "S\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main S");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main adds S", "--no-verify"], p),
        "commit main S",
    );
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");

    // Start rebase --empty=drop: f1 conflicts and stops with resumable state.
    let start = run_libra_command(&["rebase", "--empty=drop", "main"], p);
    assert_eq!(
        start.status.code(),
        Some(128),
        "f1 conflict stops the rebase"
    );
    assert!(
        String::from_utf8_lossy(&start.stderr).contains("--continue"),
        "the conflict stop points at --continue (resumable state): {}",
        String::from_utf8_lossy(&start.stderr)
    );

    // Resolve f1 and continue; the resume reaches f2 (become-empty) and, because
    // --empty=drop round-tripped through the state, drops it.
    std::fs::write(p.join("conflict.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "stage resolution",
    );
    let cont = run_libra_command(&["rebase", "--continue"], p);
    assert_cli_success(&cont, "--continue drops the redundant f2 and finishes");
    let cont_out = String::from_utf8_lossy(&cont.stdout);
    assert!(
        cont_out.contains("dropping")
            && cont_out.contains("topic f2 adds S")
            && cont_out.contains("already upstream"),
        "the resumed become-empty f2 is reported as dropped:\n{cont_out}"
    );
    let log =
        String::from_utf8_lossy(&run_libra_command(&["log", "--pretty=%s"], p).stdout).into_owned();
    assert!(
        log.contains("topic f1"),
        "f1 (resolved) is replayed:\n{log}"
    );
    assert!(
        !log.contains("topic f2 adds S"),
        "the become-empty f2 was dropped on resume:\n{log}"
    );
    // State cleared (sequence complete): another --continue errors with no rebase.
    let after = run_libra_command(&["rebase", "--continue"], p);
    assert_ne!(
        after.status.code(),
        Some(0),
        "no rebase in progress after completion"
    );
    assert!(
        String::from_utf8_lossy(&after.stderr).contains("no rebase in progress"),
        "state cleared after the sequence completes: {}",
        String::from_utf8_lossy(&after.stderr)
    );
}

/// Regression: every replayed commit was built with `Commit::from_tree_id`,
/// which hardcodes `mega <admin@mega.org>` as author AND committer. A rebase
/// rewrites history's shape, not its authorship, so the original author must
/// survive while the committer becomes whoever ran the rebase.
#[test]
fn test_rebase_preserves_original_author_and_stamps_current_committer() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");

    // Author the feature commit as somebody other than the configured identity.
    fs::write(repo_path.join("feature.txt"), "feature\n").expect("write feature file");
    assert_cli_success(
        &run_libra_command(&["add", "feature.txt"], repo_path),
        "stage feature file",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "Feature adds file",
                "--author",
                "Original Author <orig@example.com>",
                "--no-verify",
            ],
            repo_path,
        ),
        "commit as a different author",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch back to feature");

    assert_cli_success(
        &run_libra_command(&["rebase", "main"], repo_path),
        "rebase feature onto main",
    );

    let output = run_libra_command(&["log", "-n", "1", "--format=%an|%ae|%cn|%ce"], repo_path);
    assert_cli_success(&output, "log replayed commit");
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(
        line, "Original Author|orig@example.com|Test User|test@example.com",
        "rebase must preserve the author and stamp the running user as committer"
    );
    assert!(
        !line.contains("mega") && !line.contains("admin@mega.org"),
        "replayed commit must not carry the hardcoded placeholder identity: {line}"
    );
}

/// `fixup`/`squash`/`amend` fold into an earlier commit, so the result keeps
/// *that* commit's author (Git: the author of the first commit in the group) —
/// not the folded commit's, and not a hardcoded placeholder.
#[test]
fn test_rebase_autosquash_keeps_target_author_and_current_committer() {
    let repo = tempdir().expect("failed to create temp repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);

    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let output = run_libra_command(&["switch", "-c", "feature"], repo_path);
    assert_cli_success(&output, "failed to create feature branch");

    // Target commit is authored by "Target Author"; the fixup by someone else.
    fs::write(repo_path.join("feature.txt"), "feature\n").expect("write feature file");
    assert_cli_success(
        &run_libra_command(&["add", "feature.txt"], repo_path),
        "stage feature file",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "Feature adds file",
                "--author",
                "Target Author <target@example.com>",
                "--no-verify",
            ],
            repo_path,
        ),
        "commit target as Target Author",
    );

    fs::write(repo_path.join("feature.txt"), "feature\nfixup\n").expect("write fixup");
    assert_cli_success(
        &run_libra_command(&["add", "feature.txt"], repo_path),
        "stage fixup",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "fixup! Feature adds file",
                "--author",
                "Fixup Author <fixup@example.com>",
                "--no-verify",
            ],
            repo_path,
        ),
        "commit fixup as Fixup Author",
    );

    let output = run_libra_command(&["switch", "main"], repo_path);
    assert_cli_success(&output, "failed to switch to main");
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");

    let output = run_libra_command(&["switch", "feature"], repo_path);
    assert_cli_success(&output, "failed to switch back to feature");

    assert_cli_success(
        &run_libra_command(&["rebase", "--autosquash", "main"], repo_path),
        "autosquash rebase",
    );

    let output = run_libra_command(&["log", "-n", "1", "--format=%an|%ae|%cn|%ce"], repo_path);
    assert_cli_success(&output, "log folded commit");
    let line = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert_eq!(
        line, "Target Author|target@example.com|Test User|test@example.com",
        "a fold keeps the target commit's author and stamps the running user as committer"
    );
}

/// FM-02 (M-MAT2 U5): rebasing a rewrite that clears the execute bit
/// materializes a non-executable file (the set direction is pinned by
/// `test_rebase_preserves_executable_mode_in_rewritten_commit`).
#[cfg(unix)]
#[test]
fn test_rebase_clears_executable_bit_in_rewritten_commit() {
    use std::os::unix::fs::PermissionsExt;

    let repo = tempdir().expect("repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);
    commit_file_via_cli(repo_path, "base.txt", "base\n", "Base");

    let script = repo_path.join("script.sh");
    fs::write(&script, "#!/bin/sh\necho v1\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "script.sh"], repo_path),
        "stage executable",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "executable", "--no-verify"], repo_path),
        "commit executable",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], repo_path),
        "create feature",
    );
    fs::write(&script, "#!/bin/sh\necho v2\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o644)).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "script.sh"], repo_path),
        "stage non-executable",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "non-executable", "--no-verify"],
            repo_path,
        ),
        "commit non-executable",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], repo_path),
        "switch main",
    );
    commit_file_via_cli(repo_path, "main.txt", "main\n", "Main adds file");
    assert_cli_success(
        &run_libra_command(&["switch", "feature"], repo_path),
        "switch feature",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "main"], repo_path),
        "rebase onto main",
    );
    assert_eq!(
        fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "rebase must materialize the cleared execute bit"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_rebase_unrelated_histories_replays_from_root() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _guard = ChangeDirGuard::new(p);
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&current, "show current branch");
    let cur = String::from_utf8_lossy(&current.stdout).trim().to_string();

    // Create an unrelated root commit on an orphan branch.
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan"], p),
        "orphan checkout",
    );
    fs::write(p.join("orphan.txt"), "orphan").expect("write orphan file");
    assert_cli_success(
        &run_libra_command(&["add", "orphan.txt"], p),
        "add orphan file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "orphan", "--no-verify"], p),
        "orphan commit",
    );
    assert_cli_success(&run_libra_command(&["switch", &cur], p), "switch back");

    // Rebase the current branch onto the unrelated orphan branch: no common
    // ancestor, so the local history is replayed from the root (ADR-HP-08).
    let out = run_libra_command(&["rebase", "orphan"], p);
    assert_cli_success(&out, "rebase onto unrelated orphan branch");
    let stdout = String::from_utf8_lossy(&out.stdout);
    // The rebase must replay (not fast-forward) the unrelated history.
    assert!(
        stdout.contains("Rebasing")
            || stdout.contains("Applied")
            || stdout.contains("Successfully rebased"),
        "B1: unrelated-histories rebase should replay, got: {stdout}"
    );
}

// ---------------------------------------------------------------------------
// issue #523: backend flags, `-x`, and `--signoff`.
// ---------------------------------------------------------------------------

/// A diverged history: `main` (c1 → main2) and `topic` (c1 → topic1), so a
/// rebase actually replays a commit.
fn diverged_rebase_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("a.txt"), "a\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1"], root),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], root),
        "create topic",
    );
    fs::write(root.join("t.txt"), "t\n").expect("write t");
    assert_cli_success(&run_libra_command(&["add", "t.txt"], root), "stage t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic1"], root),
        "commit topic1",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "back to main",
    );
    fs::write(root.join("b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "stage b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main2"], root),
        "commit main2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "topic"], root),
        "back to topic",
    );
    repo
}

/// #523 scenarios 3 and 5: `--merge` / `-m` select the merge backend, which is
/// the only backend Libra has, so they are accepted no-ops that still rebase.
#[test]
fn rebase_merge_backend_flags_are_accepted() {
    for flag in ["--merge", "-m"] {
        let repo = diverged_rebase_repo();
        let out = run_libra_command(&["rebase", flag, "main"], repo.path());
        assert_cli_success(&out, &format!("rebase {flag} main"));
        let subjects = run_libra_command(&["log", "--format=%s"], repo.path());
        assert!(
            String::from_utf8_lossy(&subjects.stdout).contains("topic1"),
            "rebase {flag} must replay the topic commit: {}",
            String::from_utf8_lossy(&subjects.stdout)
        );
    }
}

/// `LSD-27`: `--apply` executes apply-compatible commit replay while rejecting
/// merge-only backend options (`-i`, `-r`, `-s`, `-X`, `-x`, `--update-refs`,
/// `--autosquash`, `--empty`) with Git's exit 128 diagnostics.
#[test]
fn rebase_apply_backend_is_diagnosed() {
    let repo = diverged_rebase_repo();
    let before = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    for (args, expected_needle) in [
        (
            vec!["rebase", "--apply", "-i", "main"],
            "apply options and merge options cannot be used together",
        ),
        (
            vec!["rebase", "--apply", "-r", "main"],
            "--rebase-merges requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "-s", "ort", "main"],
            "--strategy requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "-X", "ours", "main"],
            "--strategy requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "-x", "true", "main"],
            "--exec requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "--update-refs", "main"],
            "--update-refs requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "--autosquash", "main"],
            "--autosquash requires the merge backend",
        ),
        (
            vec!["rebase", "--apply", "--empty=keep", "main"],
            "--empty requires the merge backend",
        ),
    ] {
        let out = run_libra_command(&args, repo.path());
        assert_eq!(
            out.status.code(),
            Some(128),
            "rebase {args:?} must exit 128: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_needle),
            "rebase {args:?} stderr mismatch: {stderr}"
        );
    }
    let after_rejected = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&before.stdout),
        String::from_utf8_lossy(&after_rejected.stdout),
        "rejected apply+merge flag combinations must not move the branch"
    );

    // Plain `rebase --apply main` succeeds and replays commits cleanly.
    let ok = run_libra_command(&["rebase", "--apply", "main"], repo.path());
    assert_cli_success(&ok, "rebase --apply main");
    let after = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_ne!(
        String::from_utf8_lossy(&before.stdout),
        String::from_utf8_lossy(&after.stdout),
        "rebase --apply must replay commits onto main"
    );
}

/// #523 scenario 4: `-x` is `--exec`.
#[test]
fn rebase_exec_short_alias_runs_each_command() {
    let repo = diverged_rebase_repo();
    let root = repo.path();
    for marker in ["EXEC_SHORT", "EXEC_LONG"] {
        let _ = fs::remove_file(root.join(marker));
    }
    let out = run_libra_command(
        &[
            "rebase",
            "-x",
            "touch EXEC_SHORT",
            "--exec",
            "touch EXEC_LONG",
            "main",
        ],
        root,
    );
    assert_cli_success(&out, "rebase -x/--exec");
    assert!(
        root.join("EXEC_SHORT").exists(),
        "-x must run after the replayed commit"
    );
    assert!(
        root.join("EXEC_LONG").exists(),
        "--exec must keep working alongside -x"
    );
}

/// #523 scenario 6: `--signoff` appends `Signed-off-by:` to replayed commits
/// (and to nothing else), and re-running it does not duplicate the trailer.
#[test]
fn rebase_signoff_appends_the_trailer_once() {
    let repo = diverged_rebase_repo();
    let root = repo.path();
    let original = run_libra_command(&["log", "-1", "--format=%B"], root);
    assert!(
        !String::from_utf8_lossy(&original.stdout).contains("Signed-off-by"),
        "the fixture commit must start unsigned"
    );

    let out = run_libra_command(&["rebase", "--signoff", "main"], root);
    assert_cli_success(&out, "rebase --signoff main");
    let message = run_libra_command(&["log", "-1", "--format=%B"], root);
    let text = String::from_utf8_lossy(&message.stdout);
    assert!(
        text.contains("Signed-off-by:"),
        "the replayed commit must be signed off: {text}"
    );
    assert_eq!(
        text.matches("Signed-off-by:").count(),
        1,
        "exactly one trailer: {text}"
    );

    // A second replayed pass over the same commit must not duplicate it.
    let again = run_libra_command(&["rebase", "--signoff", "HEAD~1"], root);
    assert_cli_success(&again, "second rebase --signoff");
    let message = run_libra_command(&["log", "-1", "--format=%B"], root);
    let text = String::from_utf8_lossy(&message.stdout);
    assert!(
        text.matches("Signed-off-by:").count() <= 1,
        "the trailer must not be duplicated: {text}"
    );
}

#[test]
fn i1062_consumer_rebase_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_rebase_accepts_clean_representation_and_preserves_real_edits(false);
}

#[test]
fn i861_consumer_rebase_accepts_clean_representation_and_preserves_real_edits() {
    eol_consumer_rebase_accepts_clean_representation_and_preserves_real_edits(true);
}

fn eol_consumer_rebase_accepts_clean_representation_and_preserves_real_edits(auto: bool) {
    use super::{
        add_test::{i1062_ok, i1062_run},
        status_test::i1062_fast_forward_scripts,
    };
    for dirty in [false, true] {
        let (temp, tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let repo = temp.path().join("repo");
        if dirty {
            std::fs::write(repo.join("probe.ps1"), b"real change\r\n").unwrap();
        }
        let before = i1062_ok(&repo, &["rev-parse", "HEAD"]);
        let bytes = std::fs::read(repo.join("probe.ps1")).unwrap();
        let output = i1062_run(&repo, &["rebase", "upstream"]);
        assert_eq!(output.status.success(), !dirty, "{output:?}");
        if dirty {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), before);
            assert_eq!(std::fs::read(repo.join("probe.ps1")).unwrap(), bytes);
        } else {
            assert_eq!(i1062_ok(&repo, &["rev-parse", "HEAD"]), tip);
            assert!(repo.join("upstream.txt").is_file());
        }
    }
}

fn rebase_signing_env(home: &std::path::Path) -> Vec<(String, String)> {
    #[cfg_attr(not(windows), allow(unused_mut))]
    let mut env = vec![
        ("HOME".to_string(), home.display().to_string()),
        (
            "LIBRA_CONFIG_GLOBAL_DB".to_string(),
            home.join("global.db").display().to_string(),
        ),
        (
            "LIBRA_CONFIG_SYSTEM_DB".to_string(),
            home.join("system.db").display().to_string(),
        ),
        ("GIT_AUTHOR_NAME".to_string(), "t".to_string()),
        ("GIT_AUTHOR_EMAIL".to_string(), "t@t".to_string()),
        ("GIT_COMMITTER_NAME".to_string(), "t".to_string()),
        ("GIT_COMMITTER_EMAIL".to_string(), "t@t".to_string()),
    ];
    #[cfg(windows)]
    {
        // The common CLI harness isolates PATH to Unix test directories;
        // retain that isolation while adding Windows' standard OpenSSH client
        // so SSH commit signing can execute `ssh-keygen` here and in CI.
        let system_root = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"));
        let openssh = system_root.join("System32").join("OpenSSH");
        env.push((
            "PATH".to_string(),
            format!("/usr/bin:/bin:/usr/sbin:/sbin;{}", openssh.display()),
        ));
        if let Some(program_data) = std::env::var_os("PROGRAMDATA") {
            env.push((
                "PROGRAMDATA".to_string(),
                program_data.to_string_lossy().into_owned(),
            ));
        }
    }
    env
}

fn run_with_env(repo: &std::path::Path, args: &[&str], env: &[(String, String)]) -> Output {
    let pairs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    run_libra_command_with_env(args, repo, &pairs)
}

fn signing_rebase_fixture(
    default_vault: bool,
    signed_before: bool,
    env: &[(String, String)],
) -> (tempfile::TempDir, String) {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    let init = if default_vault {
        vec!["init", "-q", "."]
    } else {
        vec!["init", "-q", "--vault", "false", "."]
    };
    assert_cli_success(&run_with_env(p, &init, env), "init");
    assert_cli_success(&run_with_env(p, &["config", "user.name", "t"], env), "name");
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "t@t"], env),
        "email",
    );
    let signing = if signed_before { "true" } else { "false" };
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", signing], env),
        "gpgSign",
    );
    for (name, body) in [("f.txt", "f\n"), ("g.txt", "g\n"), ("h.txt", "h\n")] {
        std::fs::write(p.join(name), body).unwrap();
    }
    assert_cli_success(&run_with_env(p, &["add", "."], env), "add base");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "B", "--no-verify"], env),
        "base",
    );
    assert_cli_success(&run_with_env(p, &["switch", "-c", "topic"], env), "topic");
    std::fs::write(p.join("f.txt"), "f2\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f.txt"], env), "add T");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "T", "--no-verify"], env),
        "T",
    );
    assert_cli_success(&run_with_env(p, &["switch", "main"], env), "main");
    std::fs::write(p.join("u.txt"), "u\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "u.txt"], env), "add U");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "U", "--no-verify"], env),
        "U",
    );
    assert_cli_success(&run_with_env(p, &["switch", "topic"], env), "back");
    (repo, "main".to_string())
}

fn rebased_has_gpgsig(repo: &std::path::Path, env: &[(String, String)]) -> bool {
    let out = run_with_env(repo, &["cat-file", "-p", "HEAD"], env);
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line.starts_with("gpgsig"))
}

/// SA-08a AC1: `commit.gpgSign=false` keeps a replayed pick unsigned.
#[test]
fn rebase_pick_signing_disabled_drops_gpgsig() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(false, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "off",
    );
    assert_cli_success(&run_with_env(p, &["rebase", &upstream], &env), "rebase");
    assert!(!rebased_has_gpgsig(p, &env), "AC1 unsigned replay");
}

/// SA-08a AC2: a vault-signed replay verifies with `--verify-signatures`.
#[test]
fn rebase_pick_vault_signing_verifies() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, true, &env);
    let p = repo.path();
    assert_cli_success(&run_with_env(p, &["rebase", &upstream], &env), "rebase");
    assert!(rebased_has_gpgsig(p, &env), "AC2 replay is signed");
    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "verify", &upstream], &env),
        "verify branch",
    );
    let merged = run_with_env(
        p,
        &["merge", "--ff-only", "--verify-signatures", "topic"],
        &env,
    );
    assert_cli_success(&merged, "AC2 verify-signatures merge");
}

/// SA-08a AC5: with neither setting, the replay is unsigned.
#[test]
fn rebase_pick_default_no_signing() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, true, &env);
    let p = repo.path();
    // DEP-SA-01 (`REL-CS-00`) is not merged yet, so `libra init` still writes
    // `vault.signing=true`; clear both keys to exercise the intended default.
    for key in ["commit.gpgSign", "vault.signing"] {
        let _ = run_with_env(p, &["config", "unset", key], &env);
    }
    // Neither `commit.gpgSign` nor `vault.signing` is configured.
    for key in ["commit.gpgSign", "vault.signing"] {
        let out = run_with_env(p, &["config", "get", key], &env);
        assert!(!out.status.success(), "AC5 {key} unset");
    }
    assert_cli_success(&run_with_env(p, &["rebase", &upstream], &env), "rebase");
    assert!(!rebased_has_gpgsig(p, &env), "AC5 unsigned");
}

/// SA-08a AC6: unset `commit.gpgSign` + `vault.signing=true` signs the replay.
#[test]
fn rebase_pick_inherit_vault_signing_verifies() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "unset", "commit.gpgSign"], &env),
        "unset gpgSign",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "vault.signing", "true"], &env),
        "vault signing",
    );
    assert_cli_success(&run_with_env(p, &["rebase", &upstream], &env), "rebase");
    assert!(rebased_has_gpgsig(p, &env), "AC6 signed");
    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "verify", &upstream], &env),
        "verify branch",
    );
    let merged = run_with_env(
        p,
        &["merge", "--ff-only", "--verify-signatures", "topic"],
        &env,
    );
    assert_cli_success(&merged, "AC6 verify-signatures merge");
}

/// SA-08a AC7: `commit.gpgSign=false` wins over `vault.signing=true`.
#[test]
fn rebase_pick_commit_config_wins_over_vault() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "vault.signing", "true"], &env),
        "vault signing",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "off",
    );
    assert_cli_success(&run_with_env(p, &["rebase", &upstream], &env), "rebase");
    assert!(!rebased_has_gpgsig(p, &env), "AC7 unsigned");
}

#[cfg(unix)]
fn signing_action_repo(
    env: &[(String, String)],
    fold: Option<&str>,
) -> (tempfile::TempDir, String) {
    use std::os::unix::fs::PermissionsExt;
    let repo = tempdir().expect("repo");
    let p = repo.path();
    assert_cli_success(&run_with_env(p, &["init", "-q", "."], env), "init");
    assert_cli_success(&run_with_env(p, &["config", "user.name", "t"], env), "name");
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "t@t"], env),
        "email",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], env),
        "sign",
    );
    for (name, body) in [("f.txt", "f\n"), ("g.txt", "g\n"), ("h.txt", "h\n")] {
        std::fs::write(p.join(name), body).unwrap();
    }
    assert_cli_success(&run_with_env(p, &["add", "."], env), "add base");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "B", "--no-verify"], env),
        "B",
    );
    assert_cli_success(&run_with_env(p, &["switch", "-c", "topic"], env), "topic");
    std::fs::write(p.join("f.txt"), "f2\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f.txt"], env), "add T");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "T", "--no-verify"], env),
        "T",
    );
    if let Some(prefix) = fold {
        std::fs::write(p.join("f.txt"), "f3\n").unwrap();
        assert_cli_success(&run_with_env(p, &["add", "f.txt"], env), "add F");
        assert_cli_success(
            &run_with_env(
                p,
                &["commit", "-m", &format!("{prefix} T"), "--no-verify"],
                env,
            ),
            "F",
        );
    }
    assert_cli_success(&run_with_env(p, &["switch", "main"], env), "main");
    std::fs::write(p.join("u.txt"), "u\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "u.txt"], env), "add U");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "U", "--no-verify"], env),
        "U",
    );
    assert_cli_success(&run_with_env(p, &["switch", "topic"], env), "back");
    let script = p.join(".editor.sh");
    std::fs::write(&script, "#!/bin/sh\nsed -i 's/^pick /reword /' \"$1\"\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    (repo, "main".to_string())
}

#[cfg(unix)]
fn run_replay_action(
    repo: &std::path::Path,
    action: &str,
    upstream: &str,
    env: &[(String, String)],
) {
    use std::os::unix::fs::PermissionsExt;
    let mut all = env.to_vec();
    match action {
        "reword" | "edit" | "fixup -C" | "fixup -c" => {
            let verb = action;
            let script = repo.join(format!(".{}-todo.sh", action.replace(' ', "_")));
            let sed = if action.starts_with("fixup") {
                format!("2s/^pick /{verb} /")
            } else {
                format!("s/^pick /{verb} /")
            };
            std::fs::write(&script, format!("#!/bin/sh\nsed -i '{sed}' \"$1\"\n")).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            all.push((
                "GIT_SEQUENCE_EDITOR".to_string(),
                script.display().to_string(),
            ));
            all.push(("GIT_EDITOR".to_string(), "true".to_string()));
            let out = run_with_env(repo, &["rebase", "-i", upstream], &all);
            assert_cli_success(&out, action);
            if action == "edit" {
                let cont = run_with_env(repo, &["rebase", "--continue"], &all);
                let stderr = String::from_utf8_lossy(&cont.stderr);
                // A trailing `edit` may already have concluded; only an actual
                // stop needs `--continue`.
                if !stderr.contains("no rebase in progress") {
                    assert_cli_success(&cont, "edit continue");
                }
            }
        }
        _ => {
            let out = run_with_env(repo, &["rebase", "--autosquash", upstream], &all);
            assert_cli_success(&out, "autosquash");
        }
    }
}

fn assert_signed_tip(repo: &std::path::Path, upstream: &str, env: &[(String, String)]) {
    assert_cli_success(
        &run_with_env(repo, &["switch", "-c", "verify", upstream], env),
        "verify branch",
    );
    assert_cli_success(
        &run_with_env(
            repo,
            &["merge", "--ff-only", "--verify-signatures", "topic"],
            env,
        ),
        "verify signatures",
    );
}

/// SA-08b AC1/AC2: unsigned `reword`/`edit` replays drop stale signatures.
#[cfg(unix)]
#[test]
fn rebase_replay_reword_edit_unsigned_strip_stale_gpgsig() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for action in ["reword", "edit"] {
        let (repo, upstream) = signing_action_repo(&env, None);
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
            "off",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(!rebased_has_gpgsig(p, &env), "AC unsigned {action}");
    }
}

/// SA-08b AC3/AC4: unsigned `fixup`/`squash` folds drop stale signatures.
#[cfg(unix)]
#[test]
fn rebase_replay_fixup_squash_unsigned_strip_stale_gpgsig() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for (action, prefix) in [("fixup", "fixup!"), ("squash", "squash!")] {
        let (repo, upstream) = signing_action_repo(&env, Some(prefix));
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
            "off",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(!rebased_has_gpgsig(p, &env), "AC unsigned {action}");
    }
}

/// SA-08b AC5/AC6: signed `reword`/`edit` replays carry a valid signature.
#[cfg(unix)]
#[test]
fn rebase_replay_reword_edit_signs_openpgp() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for action in ["reword", "edit"] {
        let (repo, upstream) = signing_action_repo(&env, None);
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
            "on",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(rebased_has_gpgsig(p, &env), "AC signed {action}");
        assert_signed_tip(p, &upstream, &env);
    }
}

/// SA-08b AC7/AC8: signed `fixup`/`squash` folds carry a valid signature.
#[cfg(unix)]
#[test]
fn rebase_replay_fixup_squash_signs_openpgp() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for (action, prefix) in [("fixup", "fixup!"), ("squash", "squash!")] {
        let (repo, upstream) = signing_action_repo(&env, Some(prefix));
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
            "on",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(rebased_has_gpgsig(p, &env), "AC signed {action}");
        assert_signed_tip(p, &upstream, &env);
    }
}

/// SA-08m AC1–AC3: unsigned `amend!`/`fixup -C`/`fixup -c` folds drop stale
/// signatures.
#[cfg(unix)]
#[test]
fn rebase_replay_amend_fixup_keep_unsigned_strip_stale_gpgsig() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for (action, spec) in [
        ("amend", Some("amend! T\n\nA amended")),
        ("fixup -C", Some("fixup! T")),
        ("fixup -c", Some("fixup! T")),
    ] {
        let (repo, upstream) = signing_action_repo(&env, spec);
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
            "off",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(!rebased_has_gpgsig(p, &env), "AC unsigned {action}");
    }
}

/// SA-08m AC4–AC6: signed `amend!`/`fixup -C`/`fixup -c` folds carry a valid
/// signature.
#[cfg(unix)]
#[test]
fn rebase_replay_amend_fixup_keep_signs_openpgp() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    for (action, spec) in [
        ("amend", Some("amend! T\n\nA amended")),
        ("fixup -C", Some("fixup! T")),
        ("fixup -c", Some("fixup! T")),
    ] {
        let (repo, upstream) = signing_action_repo(&env, spec);
        let p = repo.path();
        assert_cli_success(
            &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
            "on",
        );
        run_replay_action(p, action, &upstream, &env);
        assert!(rebased_has_gpgsig(p, &env), "AC signed {action}");
        assert_signed_tip(p, &upstream, &env);
    }
}

/// SA-08 AC1–AC4 (`t7510#2` / `TC-0911`): `libra rebase -f HEAD^^` forces
/// replay of an already-up-to-date branch through the vault OpenPGP signing
/// exit, producing signed commits whose trees match `sixth` and `seventh`.
#[test]
fn rebase_force_rebase_signed_openpgp_tc0911() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let repo = tempdir().expect("repo");
    let p = repo.path();

    assert_cli_success(&run_with_env(p, &["init", "-q", "."], &env), "init");
    assert_cli_success(
        &run_with_env(p, &["config", "user.name", "t"], &env),
        "name",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "t@t"], &env),
        "email",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "disable signing",
    );

    // Base commit (will become HEAD^^).
    std::fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "base.txt"], &env), "add base");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "base", "--no-verify"], &env),
        "commit base",
    );

    // `sixth` (unsigned).
    std::fs::write(p.join("sixth.txt"), "sixth\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "sixth.txt"], &env), "add sixth");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "sixth", "--no-verify"], &env),
        "commit sixth",
    );
    let sixth_orig = String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD"], &env).stdout)
        .trim()
        .to_string();
    let sixth_tree =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD^{tree}"], &env).stdout)
            .trim()
            .to_string();

    // `seventh` (unsigned).
    std::fs::write(p.join("seventh.txt"), "seventh\n").unwrap();
    assert_cli_success(
        &run_with_env(p, &["add", "seventh.txt"], &env),
        "add seventh",
    );
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "seventh", "--no-verify"], &env),
        "commit seventh",
    );
    let seventh_orig =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD"], &env).stdout)
            .trim()
            .to_string();
    let seventh_tree =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD^{tree}"], &env).stdout)
            .trim()
            .to_string();

    // Turn signing on and force-rebase the two unsigned commits.
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "enable signing",
    );
    let rebase_out = run_with_env(p, &["rebase", "-f", "HEAD^^"], &env);
    assert_eq!(
        rebase_out.status.code(),
        Some(0),
        "AC1: rebase -f HEAD^^ failed: {}",
        String::from_utf8_lossy(&rebase_out.stderr)
    );

    // AC2: `rev-list --reverse HEAD^^..HEAD` tree sequence equals [sixth_tree, seventh_tree].
    let rev_list_out = run_with_env(p, &["rev-list", "--reverse", "HEAD^^..HEAD"], &env);
    assert_cli_success(&rev_list_out, "rev-list --reverse HEAD^^..HEAD");
    let commits: Vec<String> = String::from_utf8_lossy(&rev_list_out.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    assert_eq!(commits.len(), 2, "AC2: expected 2 replayed commits");
    let replayed_trees: Vec<String> = commits
        .iter()
        .map(|oid| {
            let t = run_with_env(p, &["rev-parse", &format!("{oid}^{{tree}}")], &env);
            assert_cli_success(&t, "rev-parse tree");
            String::from_utf8_lossy(&t.stdout).trim().to_string()
        })
        .collect();
    assert_eq!(replayed_trees, vec![sixth_tree, seventh_tree], "AC2 trees");
    assert_ne!(commits[0], sixth_orig, "sixth was replayed");
    assert_ne!(commits[1], seventh_orig, "seventh was replayed");

    // AC3: verify `HEAD^` (sixth-signed) via `merge --ff-only --verify-signatures`.
    let base_oid = String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD^^"], &env).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "verify-sixth", &base_oid], &env),
        "switch verify-sixth",
    );
    let verify_sixth = run_with_env(
        p,
        &["merge", "--ff-only", "--verify-signatures", &commits[0]],
        &env,
    );
    assert_eq!(
        verify_sixth.status.code(),
        Some(0),
        "AC3: verify sixth-signed failed: {}",
        String::from_utf8_lossy(&verify_sixth.stderr)
    );

    // AC4: verify `HEAD` (seventh-signed) via `merge --ff-only --verify-signatures`.
    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "verify-seventh", &commits[0]], &env),
        "switch verify-seventh",
    );
    let verify_seventh = run_with_env(
        p,
        &["merge", "--ff-only", "--verify-signatures", &commits[1]],
        &env,
    );
    assert_eq!(
        verify_seventh.status.code(),
        Some(0),
        "AC4: verify seventh-signed failed: {}",
        String::from_utf8_lossy(&verify_seventh.stderr)
    );
}

/// SA-08 AC5–AC8: long form `libra rebase --force-rebase <upstream>` forces
/// replay of an already-up-to-date branch, producing new commit OIDs with
/// matching tree sequence and a single-parent linear chain from `<upstream>`.
#[test]
fn rebase_force_rebase_long_form_replays_up_to_date_branch() {
    let home = tempdir().expect("home");
    let mut env_initial = rebase_signing_env(home.path());
    env_initial.push((
        "GIT_COMMITTER_DATE".to_string(),
        "2020-01-01T00:00:00Z".to_string(),
    ));
    env_initial.push((
        "GIT_AUTHOR_DATE".to_string(),
        "2020-01-01T00:00:00Z".to_string(),
    ));
    let mut env_rebase = rebase_signing_env(home.path());
    env_rebase.push((
        "GIT_COMMITTER_DATE".to_string(),
        "2020-01-02T00:00:00Z".to_string(),
    ));

    let repo = tempdir().expect("repo");
    let p = repo.path();

    assert_cli_success(
        &run_with_env(p, &["init", "-q", "--vault", "false", "."], &env_initial),
        "init",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "user.name", "t"], &env_initial),
        "name",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "t@t"], &env_initial),
        "email",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env_initial),
        "disable signing",
    );

    // Upstream commit on `main`.
    std::fs::write(p.join("base.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_with_env(p, &["add", "base.txt"], &env_initial),
        "add base",
    );
    assert_cli_success(
        &run_with_env(
            p,
            &["commit", "-m", "upstream", "--no-verify"],
            &env_initial,
        ),
        "commit upstream",
    );
    let upstream_oid =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD"], &env_initial).stdout)
            .trim()
            .to_string();

    // Branch `topic` ahead of `main` by F1 and F2 (already a descendant of `main`).
    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "topic"], &env_initial),
        "switch -c topic",
    );
    std::fs::write(p.join("f1.txt"), "f1\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f1.txt"], &env_initial), "add F1");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "F1", "--no-verify"], &env_initial),
        "commit F1",
    );
    let orig_f1 =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD"], &env_initial).stdout)
            .trim()
            .to_string();
    let f1_tree = String::from_utf8_lossy(
        &run_with_env(p, &["rev-parse", "HEAD^{tree}"], &env_initial).stdout,
    )
    .trim()
    .to_string();

    std::fs::write(p.join("f2.txt"), "f2\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f2.txt"], &env_initial), "add F2");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "F2", "--no-verify"], &env_initial),
        "commit F2",
    );
    let orig_f2 =
        String::from_utf8_lossy(&run_with_env(p, &["rev-parse", "HEAD"], &env_initial).stdout)
            .trim()
            .to_string();
    let f2_tree = String::from_utf8_lossy(
        &run_with_env(p, &["rev-parse", "HEAD^{tree}"], &env_initial).stdout,
    )
    .trim()
    .to_string();

    // AC5: long form `libra rebase --force-rebase main` exits 0.
    let out = run_with_env(p, &["rebase", "--force-rebase", "main"], &env_rebase);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC5: rebase --force-rebase main failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // AC6: every replayed commit OID differs from the original at the same position.
    let rev_list = run_with_env(p, &["rev-list", "--reverse", "main..HEAD"], &env_rebase);
    assert_cli_success(&rev_list, "rev-list --reverse main..HEAD");
    let replayed: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();
    assert_eq!(replayed.len(), 2, "AC7: expected 2 commits");
    assert_ne!(replayed[0], orig_f1, "AC6: F1 OID must change");
    assert_ne!(replayed[1], orig_f2, "AC6: F2 OID must change");

    // AC7: tree sequence equals [f1_tree, f2_tree].
    let trees: Vec<String> = replayed
        .iter()
        .map(|oid| {
            let t = run_with_env(p, &["rev-parse", &format!("{oid}^{{tree}}")], &env_rebase);
            assert_cli_success(&t, "rev-parse tree");
            String::from_utf8_lossy(&t.stdout).trim().to_string()
        })
        .collect();
    assert_eq!(trees, vec![f1_tree, f2_tree], "AC7: tree sequence");

    // AC8: single-parent linear chain starting from `<upstream>`.
    let parents_of = |oid: &str| -> Vec<String> {
        let cat = run_with_env(p, &["cat-file", "-p", oid], &env_rebase);
        assert_cli_success(&cat, "cat-file -p");
        String::from_utf8_lossy(&cat.stdout)
            .lines()
            .take_while(|line| !line.is_empty())
            .filter_map(|line| line.strip_prefix("parent "))
            .map(ToString::to_string)
            .collect()
    };
    assert_eq!(
        parents_of(&replayed[0]),
        vec![upstream_oid],
        "AC8: first commit parent is upstream"
    );
    assert_eq!(
        parents_of(&replayed[1]),
        vec![replayed[0].clone()],
        "AC8: second commit parent is first replayed commit"
    );
}

// ============================================================================
// SA-08g: `rebase` replay signing with `gpg.format=ssh`
// ============================================================================

fn verify_ssh_signed_commit(
    repo: &std::path::Path,
    env: &[(String, String)],
    allowed_signers: &std::path::Path,
) {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };

    let cat = run_with_env(repo, &["cat-file", "-p", "HEAD"], env);
    assert_cli_success(&cat, "cat-file -p HEAD");
    let raw = String::from_utf8(cat.stdout).expect("commit UTF-8");

    let mut sig_lines = Vec::new();
    let mut payload = String::new();
    let mut in_sig = false;
    let mut found_sig = false;

    for chunk in raw.split_inclusive('\n') {
        if !found_sig && let Some(rest) = chunk.strip_prefix("gpgsig ") {
            in_sig = true;
            found_sig = true;
            sig_lines.push(rest);
        } else if in_sig {
            if let Some(rest) = chunk.strip_prefix(' ') {
                sig_lines.push(rest);
            } else {
                in_sig = false;
                payload.push_str(chunk);
            }
        } else {
            payload.push_str(chunk);
        }
    }
    assert!(found_sig, "expected gpgsig header in commit:\n{raw}");
    let sig_content: String = sig_lines.concat();
    assert!(
        sig_content.contains("-----BEGIN SSH SIGNATURE-----"),
        "expected SSH signature block:\n{sig_content}"
    );

    let sig_dir = tempdir().expect("sig_dir");
    let sig_path = sig_dir.path().join("commit.sig");
    std::fs::write(&sig_path, &sig_content).expect("write sig");

    let run_verify = |input: &[u8]| -> std::process::Output {
        let mut child = Command::new("ssh-keygen")
            .args(["-Y", "verify", "-n", "git", "-f"])
            .arg(allowed_signers)
            .args(["-I", "test@example.com", "-s"])
            .arg(&sig_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("ssh-keygen must be available");
        child
            .stdin
            .take()
            .expect("stdin")
            .write_all(input)
            .expect("write payload");
        child.wait_with_output().expect("wait ssh-keygen")
    };

    let ok = run_verify(payload.as_bytes());
    assert_eq!(
        ok.status.code(),
        Some(0),
        "ssh-keygen -Y verify must exit 0:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&ok.stdout),
        String::from_utf8_lossy(&ok.stderr)
    );

    let mut tampered = payload.into_bytes();
    assert!(!tampered.is_empty());
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    let bad = run_verify(&tampered);
    assert_ne!(
        bad.status.code(),
        Some(0),
        "ssh-keygen -Y verify must reject tampered payload"
    );
}

fn generate_ssh_signing_key() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let key_dir = tempdir().expect("key_dir");
    let priv_key = key_dir.path().join("id_ed25519");
    let out = std::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&priv_key)
        .output()
        .expect("ssh-keygen must be available");
    assert!(
        out.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pub_key_path = key_dir.path().join("id_ed25519.pub");
    let pub_key = std::fs::read_to_string(&pub_key_path).expect("read pubkey");
    let allowed = key_dir.path().join("allowed_signers");
    std::fs::write(&allowed, format!("test@example.com {}\n", pub_key.trim()))
        .expect("write allowed_signers");
    (key_dir, priv_key, allowed)
}

/// SA-08g AC1: `pick` replay with `gpg.format=ssh` produces a valid SSH signature.
#[test]
fn rebase_replay_pick_signs_ssh() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (_key_dir, priv_key, allowed_signers) = generate_ssh_signing_key();
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();

    assert_cli_success(
        &run_with_env(p, &["config", "gpg.format", "ssh"], &env),
        "gpg.format=ssh",
    );
    assert_cli_success(
        &run_with_env(
            p,
            &["config", "user.signingkey", &priv_key.display().to_string()],
            &env,
        ),
        "user.signingkey",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "commit.gpgSign=true",
    );
    assert_cli_success(
        &run_with_env(p, &["rebase", &upstream], &env),
        "rebase ssh pick",
    );
    verify_ssh_signed_commit(p, &env, &allowed_signers);
}

/// SA-08g AC2: `squash!` fold with `gpg.format=ssh` produces a valid SSH signature.
#[test]
fn rebase_replay_squash_signs_ssh() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (_key_dir, priv_key, allowed_signers) = generate_ssh_signing_key();
    let repo = tempdir().expect("repo");
    let p = repo.path();

    assert_cli_success(&run_with_env(p, &["init", "-q", "."], &env), "init");
    assert_cli_success(
        &run_with_env(p, &["config", "user.name", "t"], &env),
        "name",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "t@t"], &env),
        "email",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "gpgSign=false",
    );
    std::fs::write(p.join("f.txt"), "f\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f.txt"], &env), "add B");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "B", "--no-verify"], &env),
        "commit B",
    );
    assert_cli_success(&run_with_env(p, &["switch", "-c", "topic"], &env), "topic");
    std::fs::write(p.join("f.txt"), "f2\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f.txt"], &env), "add T");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "T", "--no-verify"], &env),
        "commit T",
    );
    std::fs::write(p.join("f.txt"), "f3\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "f.txt"], &env), "add squash");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "squash! T", "--no-verify"], &env),
        "commit squash! T",
    );
    assert_cli_success(&run_with_env(p, &["switch", "main"], &env), "main");
    std::fs::write(p.join("u.txt"), "u\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "u.txt"], &env), "add U");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "U", "--no-verify"], &env),
        "commit U",
    );
    assert_cli_success(&run_with_env(p, &["switch", "topic"], &env), "back topic");

    assert_cli_success(
        &run_with_env(p, &["config", "gpg.format", "ssh"], &env),
        "gpg.format=ssh",
    );
    assert_cli_success(
        &run_with_env(
            p,
            &["config", "user.signingkey", &priv_key.display().to_string()],
            &env,
        ),
        "user.signingkey",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "commit.gpgSign=true",
    );
    assert_cli_success(
        &run_with_env(p, &["rebase", "--autosquash", "main"], &env),
        "rebase --autosquash ssh",
    );
    verify_ssh_signed_commit(p, &env, &allowed_signers);
}

// ============================================================================
// SA-08h: Post-replay rewrites (`--signoff`, `reword` edit, `edit --continue`)
//         occur BEFORE signing through the single exit
// ============================================================================

/// SA-08h AC1: `commit.gpgSign=false` with `--signoff` strips any stale `gpgsig`.
#[test]
fn rebase_replay_signoff_unsigned_strips_stale_gpgsig() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, true, &env);
    let p = repo.path();
    assert!(rebased_has_gpgsig(p, &env), "fixture commit starts signed");
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "gpgSign=false",
    );
    assert_cli_success(
        &run_with_env(p, &["rebase", "--signoff", &upstream], &env),
        "rebase --signoff",
    );
    assert!(
        !rebased_has_gpgsig(p, &env),
        "SA-08h AC1 stale gpgsig must be stripped"
    );
}

/// SA-08h AC2 & AC3: `--signoff` appends `Signed-off-by:` BEFORE signing so the
/// signature verifies over the final signed-off commit.
#[test]
fn rebase_replay_signoff_then_sign_pick() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "gpgSign=true",
    );
    assert_cli_success(
        &run_with_env(p, &["rebase", "--signoff", &upstream], &env),
        "rebase --signoff",
    );
    let cat = run_with_env(p, &["cat-file", "-p", "HEAD"], &env);
    assert_cli_success(&cat, "cat-file -p HEAD");
    let body = String::from_utf8_lossy(&cat.stdout);
    let last_non_empty = body
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    assert!(
        last_non_empty.starts_with("Signed-off-by:"),
        "SA-08h AC2 expected trailing Signed-off-by line:\n{body}"
    );
    assert_signed_tip(p, &upstream, &env);
}

/// SA-08h AC4 & AC5: interactive `reword` rewriting the message via `GIT_EDITOR`
/// signs the newly written commit through `finalize_replayed_commit`.
#[cfg(unix)]
#[test]
fn rebase_replay_reword_editor_rewrite_signs() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "gpgSign=true",
    );

    let seq_script = home.path().join("seq-reword.sh");
    std::fs::write(
        &seq_script,
        "#!/bin/sh\nsed -i 's/^pick /reword /' \"$1\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&seq_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let msg_script = home.path().join("msg-reword.sh");
    std::fs::write(&msg_script, "#!/bin/sh\nprintf 'reworded\\n' > \"$1\"\n").unwrap();
    std::fs::set_permissions(&msg_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut all = env.clone();
    all.push((
        "GIT_SEQUENCE_EDITOR".to_string(),
        seq_script.display().to_string(),
    ));
    all.push(("GIT_EDITOR".to_string(), msg_script.display().to_string()));

    assert_cli_success(
        &run_with_env(p, &["rebase", "-i", &upstream], &all),
        "rebase -i reword",
    );

    let cat = run_with_env(p, &["cat-file", "-p", "HEAD"], &env);
    assert_cli_success(&cat, "cat-file -p HEAD");
    let body = String::from_utf8_lossy(&cat.stdout);
    let msg_body = body.split_once("\n\n").map(|(_, m)| m).unwrap_or("");
    let first_line = msg_body.lines().next().unwrap_or("");
    assert_eq!(
        first_line, "reworded",
        "SA-08h AC4 message first line:\n{body}"
    );
    assert_signed_tip(p, &upstream, &env);
}

/// SA-08h AC6 & AC7: interactive `edit` absorbing staged changes during
/// `--continue` signs the amended commit through `finalize_replayed_commit`.
#[cfg(unix)]
#[test]
fn rebase_replay_edit_amend_continue_signs() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let (repo, upstream) = signing_rebase_fixture(true, false, &env);
    let p = repo.path();
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], &env),
        "gpgSign=true",
    );

    let seq_script = home.path().join("seq-edit.sh");
    std::fs::write(&seq_script, "#!/bin/sh\nsed -i 's/^pick /edit /' \"$1\"\n").unwrap();
    std::fs::set_permissions(&seq_script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut all = env.clone();
    all.push((
        "GIT_SEQUENCE_EDITOR".to_string(),
        seq_script.display().to_string(),
    ));
    all.push(("GIT_EDITOR".to_string(), "true".to_string()));

    assert_cli_success(
        &run_with_env(p, &["rebase", "-i", &upstream], &all),
        "rebase -i edit stop",
    );

    std::fs::write(p.join("f.txt"), "edited\n").unwrap();
    assert_cli_success(
        &run_with_env(p, &["add", "f.txt"], &env),
        "add edited f.txt",
    );
    assert_cli_success(
        &run_with_env(p, &["rebase", "--continue"], &all),
        "rebase --continue after edit",
    );

    let blob_rev = run_with_env(p, &["rev-parse", "topic:f.txt"], &env);
    assert_cli_success(&blob_rev, "rev-parse topic:f.txt");
    let expected_blob = run_libra_command_with_stdin(&["hash-object", "--stdin"], p, "edited\n");
    assert_cli_success(&expected_blob, "hash-object");
    assert_eq!(
        String::from_utf8_lossy(&blob_rev.stdout).trim(),
        String::from_utf8_lossy(&expected_blob.stdout).trim(),
        "SA-08h AC6 staged edit must be absorbed"
    );
    assert_signed_tip(p, &upstream, &env);
}

// ============================================================================
// SA-08j (EX-SA-01): replay signing failure -> conflict-isomorphic stop,
// retry, `--continue`, `--abort`, real missing-key failure, failpoint inertness
// ============================================================================

struct Sa08jSnap {
    head: String,
    show_ref: String,
    ls_files_stage: String,
    workdir_paths: std::collections::BTreeSet<String>,
    workdir_hashes: std::collections::BTreeMap<String, String>,
    rebase_state: Option<libra::storage::RebaseStateRecord>,
}

struct Sa08jFixture {
    repo: tempfile::TempDir,
    upstream: String,
    commits: Vec<String>,
    pre_snap: Sa08jSnap,
    notes_hash: String,
}

fn sa08j_read_rebase_state_row(
    repo: &std::path::Path,
) -> Option<libra::storage::RebaseStateRecord> {
    let storage = repo.join(".libra");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime for rebase_state check");
    rt.block_on(async move {
        let store = libra::storage::runtime::open_git_state_store_read_only(&storage)
            .await
            .expect("open git_state_store");
        store
            .get_rebase_state("")
            .await
            .expect("read rebase_state row")
    })
}

fn sa08j_workdir_map(
    repo: &std::path::Path,
    env: &[(String, String)],
) -> std::collections::BTreeMap<String, String> {
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        env: &[(String, String)],
        out: &mut std::collections::BTreeMap<String, String>,
    ) {
        for entry in std::fs::read_dir(dir).expect("read workdir") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".libra" || name_str == ".libra-test-home" {
                continue;
            }
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, env, out);
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .expect("rel path")
                    .to_string_lossy()
                    .replace('\\', "/");
                let h = run_with_env(base, &["hash-object", &rel], env);
                assert_cli_success(&h, &format!("hash-object {rel}"));
                out.insert(rel, String::from_utf8_lossy(&h.stdout).trim().to_string());
            }
        }
    }
    let mut map = std::collections::BTreeMap::new();
    walk(repo, repo, env, &mut map);
    map
}

fn sa08j_capture_snap(repo: &std::path::Path, env: &[(String, String)]) -> Sa08jSnap {
    let head = run_with_env(repo, &["rev-parse", "HEAD"], env);
    assert_cli_success(&head, "rev-parse HEAD");
    let show_ref = run_with_env(repo, &["show-ref"], env);
    assert_cli_success(&show_ref, "show-ref");
    let stage = run_with_env(repo, &["ls-files", "--stage"], env);
    assert_cli_success(&stage, "ls-files --stage");
    let workdir_hashes = sa08j_workdir_map(repo, env);
    let workdir_paths = workdir_hashes.keys().cloned().collect();
    let rebase_state = sa08j_read_rebase_state_row(repo);
    Sa08jSnap {
        head: String::from_utf8_lossy(&head.stdout).trim().to_string(),
        show_ref: String::from_utf8_lossy(&show_ref.stdout).to_string(),
        ls_files_stage: String::from_utf8_lossy(&stage.stdout).to_string(),
        workdir_paths,
        workdir_hashes,
        rebase_state,
    }
}

fn sa08j_ls_tree_entries(
    repo: &std::path::Path,
    rev: &str,
    env: &[(String, String)],
) -> std::collections::BTreeSet<(String, String, String)> {
    let out = run_with_env(repo, &["ls-tree", "-r", rev], env);
    assert_cli_success(&out, &format!("ls-tree -r {rev}"));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| {
            let (meta, path) = line.split_once('\t').expect("ls-tree tab");
            let parts: Vec<&str> = meta.split_whitespace().collect();
            (parts[0].to_string(), parts[2].to_string(), path.to_string())
        })
        .collect()
}

fn sa08j_merged_tree(
    repo: &std::path::Path,
    commit_oid: &str,
    upstream_oid: &str,
    env: &[(String, String)],
) -> std::collections::BTreeSet<(String, String, String)> {
    let mut entries = sa08j_ls_tree_entries(repo, commit_oid, env);
    let up_entries = sa08j_ls_tree_entries(repo, upstream_oid, env);
    let u_entry = up_entries
        .into_iter()
        .find(|(_, _, path)| path == "u.txt")
        .expect("upstream tree must contain u.txt");
    entries.insert(u_entry);
    entries
}

fn sa08j_assert_index_and_workdir_match(
    repo: &std::path::Path,
    expected_tree: &std::collections::BTreeSet<(String, String, String)>,
    notes_hash: &str,
    env: &[(String, String)],
    label: &str,
) {
    let stage = run_with_env(repo, &["ls-files", "--stage"], env);
    assert_cli_success(&stage, &format!("{label}: ls-files --stage"));
    let actual_stage: std::collections::BTreeSet<(String, String, String, String)> =
        String::from_utf8_lossy(&stage.stdout)
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|line| {
                let (meta, path) = line.split_once('\t').expect("ls-files tab");
                let parts: Vec<&str> = meta.split_whitespace().collect();
                (
                    parts[0].to_string(),
                    parts[1].to_string(),
                    parts[2].to_string(),
                    path.to_string(),
                )
            })
            .collect();
    let expected_stage: std::collections::BTreeSet<(String, String, String, String)> =
        expected_tree
            .iter()
            .map(|(mode, oid, path)| (mode.clone(), oid.clone(), "0".to_string(), path.clone()))
            .collect();
    assert_eq!(
        actual_stage, expected_stage,
        "{label}: index must equal M(c)"
    );

    let workdir_hashes = sa08j_workdir_map(repo, env);
    let actual_paths: std::collections::BTreeSet<String> = workdir_hashes.keys().cloned().collect();
    let mut expected_paths: std::collections::BTreeSet<String> =
        expected_tree.iter().map(|(_, _, p)| p.clone()).collect();
    expected_paths.insert("notes.txt".to_string());
    assert_eq!(
        actual_paths, expected_paths,
        "{label}: workdir path set must match index + notes.txt"
    );

    let mut expected_hashes: std::collections::BTreeMap<String, String> = expected_tree
        .iter()
        .map(|(_, oid, p)| (p.clone(), oid.clone()))
        .collect();
    expected_hashes.insert("notes.txt".to_string(), notes_hash.to_string());
    assert_eq!(
        workdir_hashes, expected_hashes,
        "{label}: workdir content hashes must match index + notes.txt"
    );
}

fn sa08j_commit_author_and_message(
    repo: &std::path::Path,
    oid: &str,
    env: &[(String, String)],
) -> (String, String, Vec<String>) {
    let cat = run_with_env(repo, &["cat-file", "-p", oid], env);
    assert_cli_success(&cat, &format!("cat-file -p {oid}"));
    let raw = String::from_utf8_lossy(&cat.stdout);
    let (headers, body) = raw.split_once("\n\n").expect("commit header/body split");
    let author = headers
        .lines()
        .find(|l| l.starts_with("author "))
        .expect("author header")
        .to_string();
    let parents: Vec<String> = headers
        .lines()
        .filter_map(|l| l.strip_prefix("parent ").map(str::to_string))
        .collect();
    let message = body.trim_end_matches('\n').to_string();
    (author, message, parents)
}

fn sa08j_verify_replayed_signatures(
    repo: &std::path::Path,
    replayed: &[String],
    upstream: &str,
    env: &[(String, String)],
) {
    let mut parent = upstream.to_string();
    for (idx, oid) in replayed.iter().enumerate() {
        let verify_branch = format!("sa08j-verify-{idx}");
        assert_cli_success(
            &run_with_env(repo, &["switch", "-c", &verify_branch, &parent], env),
            &format!("switch -c {verify_branch}"),
        );
        assert_cli_success(
            &run_with_env(
                repo,
                &["merge", "--ff-only", "--verify-signatures", oid],
                env,
            ),
            &format!("verify signature of {oid}"),
        );
        parent = oid.clone();
    }
    assert_cli_success(
        &run_with_env(repo, &["switch", "topic"], env),
        "switch back to topic",
    );
}

fn sa08j_setup_fixture(vault_enabled: bool, fold: bool, env: &[(String, String)]) -> Sa08jFixture {
    let repo = tempdir().expect("sa08j repo");
    let p = repo.path();
    let init_args: &[&str] = if vault_enabled {
        &["init"]
    } else {
        &["init", "--vault", "false"]
    };
    assert_cli_success(&run_with_env(p, init_args, env), "init");
    assert_cli_success(
        &run_with_env(p, &["config", "user.name", "Committer"], env),
        "user.name",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "user.email", "committer@example.com"], env),
        "user.email",
    );
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], env),
        "gpgSign=false",
    );

    // Base commit B on main
    std::fs::write(p.join("f.txt"), "base-f\n").unwrap();
    std::fs::write(p.join("g.txt"), "base-g\n").unwrap();
    std::fs::write(p.join("h.txt"), "base-h\n").unwrap();
    std::fs::write(p.join("k.txt"), "base-k\n").unwrap();
    assert_cli_success(
        &run_with_env(p, &["add", "f.txt", "g.txt", "h.txt", "k.txt"], env),
        "add base",
    );
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "base", "--no-verify"], env),
        "commit base",
    );

    assert_cli_success(
        &run_with_env(p, &["switch", "-c", "topic"], env),
        "switch -c topic",
    );

    let mut commits = Vec::new();
    let make_commit = |file: &str, content: &str, msg: &str, author: &str, date: &str| -> String {
        std::fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_with_env(p, &["add", file], env), "add");
        assert_cli_success(
            &run_with_env(
                p,
                &[
                    "commit",
                    "-m",
                    msg,
                    "--author",
                    author,
                    "--date",
                    date,
                    "--no-verify",
                ],
                env,
            ),
            &format!("commit {msg}"),
        );
        let h = run_with_env(p, &["rev-parse", "HEAD"], env);
        assert_cli_success(&h, "rev-parse HEAD");
        String::from_utf8_lossy(&h.stdout).trim().to_string()
    };

    if !fold {
        commits.push(make_commit(
            "f.txt",
            "t1-f\n",
            "t1",
            "One <one@example.com>",
            "1700000100 +0800",
        ));
        commits.push(make_commit(
            "g.txt",
            "t2-g\n",
            "t2",
            "Two <two@example.com>",
            "1700000200 +0800",
        ));
        commits.push(make_commit(
            "h.txt",
            "t3-h\n",
            "t3",
            "Three <three@example.com>",
            "1700000300 +0800",
        ));
    } else {
        commits.push(make_commit(
            "f.txt",
            "one-f\n",
            "one",
            "One <one@example.com>",
            "1700000100 +0800",
        ));
        commits.push(make_commit(
            "g.txt",
            "squash-g\n",
            "squash! one",
            "Two <two@example.com>",
            "1700000200 +0800",
        ));
        commits.push(make_commit(
            "h.txt",
            "fixup-h\n",
            "fixup! one",
            "Three <three@example.com>",
            "1700000300 +0800",
        ));
        commits.push(make_commit(
            "k.txt",
            "four-k\n",
            "four",
            "Four <four@example.com>",
            "1700000400 +0800",
        ));
    }

    assert_cli_success(&run_with_env(p, &["switch", "main"], env), "switch main");
    std::fs::write(p.join("u.txt"), "upstream-u\n").unwrap();
    assert_cli_success(&run_with_env(p, &["add", "u.txt"], env), "add u.txt");
    assert_cli_success(
        &run_with_env(p, &["commit", "-m", "upstream", "--no-verify"], env),
        "commit upstream",
    );
    let up_out = run_with_env(p, &["rev-parse", "HEAD"], env);
    assert_cli_success(&up_out, "rev-parse upstream");
    let upstream = String::from_utf8_lossy(&up_out.stdout).trim().to_string();

    assert_cli_success(&run_with_env(p, &["switch", "topic"], env), "switch topic");
    std::fs::write(p.join("notes.txt"), "untracked-user-notes-sa08j\n").unwrap();
    let notes_h = run_with_env(p, &["hash-object", "notes.txt"], env);
    assert_cli_success(&notes_h, "hash-object notes.txt");
    let notes_hash = String::from_utf8_lossy(&notes_h.stdout).trim().to_string();

    let pre_snap = sa08j_capture_snap(p, env);
    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "true"], env),
        "gpgSign=true",
    );

    Sa08jFixture {
        repo,
        upstream,
        commits,
        pre_snap,
        notes_hash,
    }
}

fn sa08j_env_with_failpoint(env: &[(String, String)], target_oid: &str) -> Vec<(String, String)> {
    let mut out = env.to_vec();
    out.push(("LIBRA_TEST".to_string(), "1".to_string()));
    out.push((
        "LIBRA_TEST_REBASE_SIGN_FAIL".to_string(),
        target_oid.to_string(),
    ));
    out
}

/// SA-08j Gate G1 (AC1–AC28, AC111–AC112): multi-pick mid-replay signing
/// failure stop, retry failure preserving stop snapshot, successful continue,
/// plus `--json` and `--machine` representative error envelopes.
#[test]
fn rebase_sign_failure_mid_replay_multi_pick_continue() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, false, &env);
    let p = fx.repo.path();
    let (t1, t2, t3) = (&fx.commits[0], &fx.commits[1], &fx.commits[2]);
    let m_t1 = sa08j_merged_tree(p, t1, &fx.upstream, &env);
    let m_t2 = sa08j_merged_tree(p, t2, &fx.upstream, &env);
    let m_t3 = sa08j_merged_tree(p, t3, &fx.upstream, &env);
    let (t1_author, t1_msg, _) = sa08j_commit_author_and_message(p, t1, &env);
    let (t2_author, t2_msg, _) = sa08j_commit_author_and_message(p, t2, &env);
    let (t3_author, t3_msg, _) = sa08j_commit_author_and_message(p, t3, &env);

    // AC1–AC9: inject T2 signing failure during rebase.
    let fail_t2 = sa08j_env_with_failpoint(&env, t2);
    let stop_out = run_with_env(p, &["rebase", &fx.upstream], &fail_t2);
    assert_eq!(stop_out.status.code(), Some(128), "AC1 exit 128");
    let stop_err = String::from_utf8_lossy(&stop_out.stderr);
    assert!(
        stop_err.contains("test-injected rebase signing failure"),
        "AC2 stderr={stop_err}"
    );
    let stop_snap = sa08j_capture_snap(p, &env);
    assert_eq!(
        stop_snap.show_ref, fx.pre_snap.show_ref,
        "AC3 show-ref unchanged"
    );
    assert_eq!(
        stop_snap
            .rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(t2.as_str()),
        "AC4 stopped_sha == T2"
    );
    assert_eq!(
        sa08j_ls_tree_entries(p, "HEAD", &env),
        m_t1,
        "AC5 HEAD tree == M(T1)"
    );
    sa08j_assert_index_and_workdir_match(p, &m_t2, &fx.notes_hash, &env, "AC6-AC8");
    let status_out = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_out, "status during stop");
    assert!(
        String::from_utf8_lossy(&status_out.stdout).contains("rebase in progress"),
        "AC9 status shows rebase in progress"
    );

    // AC10–AC16: retry `--continue` with failpoint still active -> stop snapshot unchanged.
    let retry_out = run_with_env(p, &["rebase", "--continue"], &fail_t2);
    let (_, retry_report) = parse_cli_error_stderr(&retry_out.stderr);
    assert_eq!(retry_report.error_code, "LBR-AUTH-001", "AC10 LBR-AUTH-001");
    let after_retry = sa08j_capture_snap(p, &env);
    assert_eq!(after_retry.head, stop_snap.head, "AC11 HEAD unchanged");
    assert_eq!(
        after_retry.show_ref, stop_snap.show_ref,
        "AC12 show-ref unchanged"
    );
    assert_eq!(
        after_retry.ls_files_stage, stop_snap.ls_files_stage,
        "AC13 index unchanged"
    );
    assert_eq!(
        after_retry.workdir_paths, stop_snap.workdir_paths,
        "AC14 workdir paths unchanged"
    );
    assert_eq!(
        after_retry.workdir_hashes, stop_snap.workdir_hashes,
        "AC15 workdir hashes unchanged"
    );
    assert_eq!(
        after_retry.rebase_state, stop_snap.rebase_state,
        "AC16 rebase_state row unchanged"
    );

    // AC17–AC28: remove failpoint and `--continue` completes rebase.
    let cont_out = run_with_env(p, &["rebase", "--continue"], &env);
    assert_cli_success(&cont_out, "AC17 rebase --continue");
    let rev_list = run_with_env(
        p,
        &["rev-list", "--reverse", &format!("{}..topic", fx.upstream)],
        &env,
    );
    assert_cli_success(&rev_list, "rev-list replayed");
    let replayed: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(replayed.len(), 3, "AC18 3 replayed commits");

    let (a0, m0, p0) = sa08j_commit_author_and_message(p, &replayed[0], &env);
    let (a1, m1, p1) = sa08j_commit_author_and_message(p, &replayed[1], &env);
    let (a2, m2, p2) = sa08j_commit_author_and_message(p, &replayed[2], &env);
    assert_eq!(p0, vec![fx.upstream.clone()], "AC19 parent 0");
    assert_eq!(p1, vec![replayed[0].clone()], "AC19 parent 1");
    assert_eq!(p2, vec![replayed[1].clone()], "AC19 parent 2");
    assert_eq!(
        vec![
            sa08j_ls_tree_entries(p, &replayed[0], &env),
            sa08j_ls_tree_entries(p, &replayed[1], &env),
            sa08j_ls_tree_entries(p, &replayed[2], &env),
        ],
        vec![m_t1, m_t2, m_t3.clone()],
        "AC20 trees"
    );
    assert_eq!(
        vec![a0, a1, a2],
        vec![t1_author, t2_author, t3_author],
        "AC21 authors"
    );
    assert_eq!(
        vec![m0, m1, m2],
        vec![t1_msg, t2_msg, t3_msg],
        "AC22 messages"
    );

    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC23 on topic"
    );
    let status_done = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_done, "status done");
    assert!(
        !String::from_utf8_lossy(&status_done.stdout).contains("rebase in progress"),
        "AC24 status clean"
    );
    sa08j_assert_index_and_workdir_match(p, &m_t3, &fx.notes_hash, &env, "AC26-AC28");
    sa08j_verify_replayed_signatures(p, &replayed, &fx.upstream, &env);

    // AC111: representative `--json` envelope on independent copy of G1 fixture.
    let home_json = tempdir().expect("home_json");
    let env_json = rebase_signing_env(home_json.path());
    let fx_json = sa08j_setup_fixture(true, false, &env_json);
    let fail_json = sa08j_env_with_failpoint(&env_json, &fx_json.commits[1]);
    let out_json = run_with_env(
        fx_json.repo.path(),
        &["--json", "rebase", &fx_json.upstream],
        &fail_json,
    );
    let json_val: serde_json::Value =
        serde_json::from_slice(&out_json.stderr).unwrap_or_else(|e| {
            panic!(
                "AC111 --json stderr must parse as single JSON object ({e}): {}",
                String::from_utf8_lossy(&out_json.stderr)
            )
        });
    assert_eq!(
        (
            out_json.status.code(),
            (
                json_val["ok"].as_bool(),
                json_val["error_code"].as_str(),
                json_val["exit_code"].as_i64(),
            )
        ),
        (Some(128), (Some(false), Some("LBR-AUTH-001"), Some(128))),
        "AC111 --json tuple"
    );

    // AC112: representative `--machine` envelope on independent copy of G1 fixture.
    let home_mach = tempdir().expect("home_mach");
    let env_mach = rebase_signing_env(home_mach.path());
    let fx_mach = sa08j_setup_fixture(true, false, &env_mach);
    let fail_mach = sa08j_env_with_failpoint(&env_mach, &fx_mach.commits[1]);
    let out_mach = run_with_env(
        fx_mach.repo.path(),
        &["--machine", "rebase", &fx_mach.upstream],
        &fail_mach,
    );
    let mach_stderr = String::from_utf8_lossy(&out_mach.stderr);
    let mach_tuples: Vec<(Option<bool>, Option<String>, Option<i64>)> = mach_stderr
        .lines()
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("AC112 --machine line must be JSON ({e}): {line}"));
            (
                v["ok"].as_bool(),
                v["error_code"].as_str().map(str::to_string),
                v["exit_code"].as_i64(),
            )
        })
        .collect();
    assert_eq!(
        (out_mach.status.code(), mach_tuples),
        (
            Some(128),
            vec![(Some(false), Some("LBR-AUTH-001".to_string()), Some(128))]
        ),
        "AC112 --machine tuple"
    );
}

/// SA-08j Gate G2 (AC29–AC43): multi-pick first-step signing failure stop and `--abort`.
#[test]
fn rebase_sign_failure_mid_replay_multi_pick_abort() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, false, &env);
    let p = fx.repo.path();
    let t1 = &fx.commits[0];
    let m_t1 = sa08j_merged_tree(p, t1, &fx.upstream, &env);

    let fail_t1 = sa08j_env_with_failpoint(&env, t1);
    let stop_out = run_with_env(p, &["rebase", &fx.upstream], &fail_t1);
    let (stop_err, report) = parse_cli_error_stderr(&stop_out.stderr);
    assert_eq!(report.error_code, "LBR-AUTH-001", "AC29 LBR-AUTH-001");
    assert!(
        stop_err.contains("test-injected rebase signing failure"),
        "AC30 stderr={stop_err}"
    );
    let stop_snap = sa08j_capture_snap(p, &env);
    assert_eq!(
        stop_snap.show_ref, fx.pre_snap.show_ref,
        "AC31 show-ref unchanged"
    );
    assert_eq!(
        stop_snap
            .rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(t1.as_str()),
        "AC32 stopped_sha == T1"
    );
    assert_eq!(stop_snap.head, fx.upstream, "AC33 HEAD == upstream");
    sa08j_assert_index_and_workdir_match(p, &m_t1, &fx.notes_hash, &env, "AC34-AC36");

    let abort_out = run_with_env(p, &["rebase", "--abort"], &env);
    assert_cli_success(&abort_out, "AC37 rebase --abort");
    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC38 on topic"
    );
    let after_abort = sa08j_capture_snap(p, &env);
    assert_eq!(
        after_abort.show_ref, fx.pre_snap.show_ref,
        "AC39 show-ref restored"
    );
    assert_eq!(
        after_abort.ls_files_stage, fx.pre_snap.ls_files_stage,
        "AC40 index restored"
    );
    assert_eq!(
        after_abort.workdir_paths, fx.pre_snap.workdir_paths,
        "AC41 workdir paths restored"
    );
    assert_eq!(
        after_abort.workdir_hashes, fx.pre_snap.workdir_hashes,
        "AC42 workdir hashes restored"
    );
    let status_out = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_out, "status after abort");
    assert!(
        !String::from_utf8_lossy(&status_out.stdout).contains("rebase in progress"),
        "AC43 status clean"
    );
}

/// SA-08j Gate G3 (AC44–AC71): fold (`squash`/`fixup`) signing failures twice then `--continue`.
#[test]
fn rebase_sign_failure_mid_replay_fold_continue() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, true, &env);
    let p = fx.repo.path();
    let (t1, s, x, t4) = (
        &fx.commits[0],
        &fx.commits[1],
        &fx.commits[2],
        &fx.commits[3],
    );
    let m_t1 = sa08j_merged_tree(p, t1, &fx.upstream, &env);
    let m_s = sa08j_merged_tree(p, s, &fx.upstream, &env);
    let m_x = sa08j_merged_tree(p, x, &fx.upstream, &env);
    let m_t4 = sa08j_merged_tree(p, t4, &fx.upstream, &env);
    let (t1_author, _, _) = sa08j_commit_author_and_message(p, t1, &env);
    let (t4_author, t4_msg, _) = sa08j_commit_author_and_message(p, t4, &env);

    // AC44–AC51: squash step S fails signing.
    let fail_s = sa08j_env_with_failpoint(&env, s);
    let stop1 = run_with_env(p, &["rebase", "--autosquash", &fx.upstream], &fail_s);
    let (err1, rep1) = parse_cli_error_stderr(&stop1.stderr);
    assert_eq!(rep1.error_code, "LBR-AUTH-001", "AC44 LBR-AUTH-001");
    assert!(
        err1.contains("test-injected rebase signing failure"),
        "AC45 stderr={err1}"
    );
    let snap1 = sa08j_capture_snap(p, &env);
    assert_eq!(
        snap1.show_ref, fx.pre_snap.show_ref,
        "AC46 show-ref unchanged"
    );
    assert_eq!(
        snap1
            .rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(s.as_str()),
        "AC47 stopped_sha == S"
    );
    assert_eq!(
        sa08j_ls_tree_entries(p, "HEAD", &env),
        m_t1,
        "AC48 HEAD tree == M(T1)"
    );
    sa08j_assert_index_and_workdir_match(p, &m_s, &fx.notes_hash, &env, "AC49-AC51");

    // AC52–AC59: continue with failpoint on X -> S completes, fixup X stops.
    let fail_x = sa08j_env_with_failpoint(&env, x);
    let stop2 = run_with_env(p, &["rebase", "--continue"], &fail_x);
    let (err2, rep2) = parse_cli_error_stderr(&stop2.stderr);
    assert_eq!(rep2.error_code, "LBR-AUTH-001", "AC52 LBR-AUTH-001");
    assert!(
        err2.contains("test-injected rebase signing failure"),
        "AC53 stderr={err2}"
    );
    let snap2 = sa08j_capture_snap(p, &env);
    assert_eq!(
        snap2
            .rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(x.as_str()),
        "AC54 stopped_sha == X"
    );
    assert_eq!(
        sa08j_ls_tree_entries(p, "HEAD", &env),
        m_s,
        "AC55 HEAD tree == M(S)"
    );
    sa08j_assert_index_and_workdir_match(p, &m_x, &fx.notes_hash, &env, "AC56-AC58");
    assert_eq!(
        snap2.show_ref, fx.pre_snap.show_ref,
        "AC59 show-ref unchanged"
    );

    // AC60–AC71: remove failpoint and continue completes fold rebase.
    let done = run_with_env(p, &["rebase", "--continue"], &env);
    assert_cli_success(&done, "AC60 rebase --continue");
    let rev_list = run_with_env(
        p,
        &["rev-list", "--reverse", &format!("{}..topic", fx.upstream)],
        &env,
    );
    assert_cli_success(&rev_list, "rev-list");
    let replayed: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(replayed.len(), 2, "AC61 2 replayed commits");

    let (a0, m0, p0) = sa08j_commit_author_and_message(p, &replayed[0], &env);
    let (a1, m1, p1) = sa08j_commit_author_and_message(p, &replayed[1], &env);
    assert_eq!(p0, vec![fx.upstream.clone()], "AC62 parent 0");
    assert_eq!(p1, vec![replayed[0].clone()], "AC62 parent 1");
    assert_eq!(
        vec![
            sa08j_ls_tree_entries(p, &replayed[0], &env),
            sa08j_ls_tree_entries(p, &replayed[1], &env),
        ],
        vec![m_x, m_t4.clone()],
        "AC63 trees"
    );
    assert_eq!(vec![a0, a1], vec![t1_author, t4_author], "AC64 authors");
    assert_eq!(
        vec![m0, m1],
        vec!["one\n\nsquash! one".to_string(), t4_msg],
        "AC65 messages"
    );

    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC66 on topic"
    );
    let status_done = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_done, "status done");
    assert!(
        !String::from_utf8_lossy(&status_done.stdout).contains("rebase in progress"),
        "AC67 status clean"
    );
    sa08j_assert_index_and_workdir_match(p, &m_t4, &fx.notes_hash, &env, "AC69-AC71");
    sa08j_verify_replayed_signatures(p, &replayed, &fx.upstream, &env);
}

/// SA-08j Gate G4 (AC72–AC86): fold (`fixup`) signing failure stop and `--abort`.
#[test]
fn rebase_sign_failure_mid_replay_fold_abort() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, true, &env);
    let p = fx.repo.path();
    let (s, x) = (&fx.commits[1], &fx.commits[2]);
    let m_s = sa08j_merged_tree(p, s, &fx.upstream, &env);
    let m_x = sa08j_merged_tree(p, x, &fx.upstream, &env);

    let fail_x = sa08j_env_with_failpoint(&env, x);
    let stop_out = run_with_env(p, &["rebase", "--autosquash", &fx.upstream], &fail_x);
    let (stop_err, rep) = parse_cli_error_stderr(&stop_out.stderr);
    assert_eq!(rep.error_code, "LBR-AUTH-001", "AC72 LBR-AUTH-001");
    assert!(
        stop_err.contains("test-injected rebase signing failure"),
        "AC73 stderr={stop_err}"
    );
    let snap = sa08j_capture_snap(p, &env);
    assert_eq!(
        snap.show_ref, fx.pre_snap.show_ref,
        "AC74 show-ref unchanged"
    );
    assert_eq!(
        snap.rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(x.as_str()),
        "AC75 stopped_sha == X"
    );
    assert_eq!(
        sa08j_ls_tree_entries(p, "HEAD", &env),
        m_s,
        "AC76 HEAD tree == M(S)"
    );
    sa08j_assert_index_and_workdir_match(p, &m_x, &fx.notes_hash, &env, "AC77-AC79");

    let abort_out = run_with_env(p, &["rebase", "--abort"], &env);
    assert_cli_success(&abort_out, "AC80 rebase --abort");
    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC81 on topic"
    );
    let after_abort = sa08j_capture_snap(p, &env);
    assert_eq!(
        after_abort.show_ref, fx.pre_snap.show_ref,
        "AC82 show-ref restored"
    );
    assert_eq!(
        after_abort.ls_files_stage, fx.pre_snap.ls_files_stage,
        "AC83 index restored"
    );
    assert_eq!(
        after_abort.workdir_paths, fx.pre_snap.workdir_paths,
        "AC84 workdir paths restored"
    );
    assert_eq!(
        after_abort.workdir_hashes, fx.pre_snap.workdir_hashes,
        "AC85 workdir hashes restored"
    );
    let status_out = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_out, "status after abort");
    assert!(
        !String::from_utf8_lossy(&status_out.stdout).contains("rebase in progress"),
        "AC86 status clean"
    );
}

/// SA-08j Gate G5 (AC87–AC102): real signing unavailable (`--vault false` +
/// `commit.gpgSign=true`, no failpoint) stops at step 1, then `--continue`
/// succeeds after disabling signing.
#[test]
fn rebase_sign_unavailable_stops_then_continue_after_config_fix() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(false, false, &env);
    let p = fx.repo.path();
    let (t1, t2, t3) = (&fx.commits[0], &fx.commits[1], &fx.commits[2]);
    let m_t1 = sa08j_merged_tree(p, t1, &fx.upstream, &env);
    let m_t2 = sa08j_merged_tree(p, t2, &fx.upstream, &env);
    let m_t3 = sa08j_merged_tree(p, t3, &fx.upstream, &env);

    let stop_out = run_with_env(p, &["rebase", &fx.upstream], &env);
    let (stop_err, rep) = parse_cli_error_stderr(&stop_out.stderr);
    assert_eq!(rep.error_code, "LBR-AUTH-001", "AC87 LBR-AUTH-001");
    assert!(
        stop_err.contains("vault signing enabled but no unseal key found"),
        "AC88 stderr={stop_err}"
    );
    let snap = sa08j_capture_snap(p, &env);
    assert_eq!(
        snap.show_ref, fx.pre_snap.show_ref,
        "AC89 show-ref unchanged"
    );
    assert_eq!(
        snap.rebase_state
            .as_ref()
            .and_then(|r| r.stopped_sha.as_deref()),
        Some(t1.as_str()),
        "AC90 stopped_sha == T1"
    );
    assert_eq!(snap.head, fx.upstream, "AC91 HEAD == upstream");
    sa08j_assert_index_and_workdir_match(p, &m_t1, &fx.notes_hash, &env, "AC92-AC94");

    assert_cli_success(
        &run_with_env(p, &["config", "commit.gpgSign", "false"], &env),
        "disable commit.gpgSign",
    );
    let cont_out = run_with_env(p, &["rebase", "--continue"], &env);
    assert_cli_success(&cont_out, "AC95 rebase --continue");

    let rev_list = run_with_env(
        p,
        &["rev-list", "--reverse", &format!("{}..topic", fx.upstream)],
        &env,
    );
    assert_cli_success(&rev_list, "rev-list");
    let replayed: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        vec![
            sa08j_ls_tree_entries(p, &replayed[0], &env),
            sa08j_ls_tree_entries(p, &replayed[1], &env),
            sa08j_ls_tree_entries(p, &replayed[2], &env),
        ],
        vec![m_t1, m_t2, m_t3.clone()],
        "AC96 trees"
    );
    for oid in &replayed {
        let cat = run_with_env(p, &["cat-file", "-p", oid], &env);
        assert_cli_success(&cat, "cat-file");
        assert!(
            !String::from_utf8_lossy(&cat.stdout)
                .lines()
                .any(|l| l.starts_with("gpgsig ")),
            "AC97 commit {oid} must not carry gpgsig"
        );
    }

    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC98 on topic"
    );
    let status_done = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_done, "status done");
    assert!(
        !String::from_utf8_lossy(&status_done.stdout).contains("rebase in progress"),
        "AC99 status clean"
    );
    sa08j_assert_index_and_workdir_match(p, &m_t3, &fx.notes_hash, &env, "AC100-AC102");
}

/// SA-08j Gate G6 (AC103–AC110): `LIBRA_TEST_REBASE_SIGN_FAIL` is completely
/// inert when `LIBRA_TEST` is not set in the process environment.
#[test]
fn rebase_sign_failpoint_inert_without_libra_test() {
    let home = tempdir().expect("home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, false, &env);
    let p = fx.repo.path();
    let (t1, t2, t3) = (&fx.commits[0], &fx.commits[1], &fx.commits[2]);
    let m_t1 = sa08j_merged_tree(p, t1, &fx.upstream, &env);
    let m_t2 = sa08j_merged_tree(p, t2, &fx.upstream, &env);
    let m_t3 = sa08j_merged_tree(p, t3, &fx.upstream, &env);

    // Spawn libra directly with LIBRA_TEST explicitly absent, setting only the failpoint var.
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.env_clear();
    #[cfg(windows)]
    {
        for key in ["SystemRoot", "WINDIR", "COMSPEC", "PATHEXT", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(key) {
                cmd.env(key, value);
            }
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        cmd.env("PATH", path);
    }
    for (k, v) in &env {
        cmd.env(k, v);
    }
    cmd.env_remove("LIBRA_TEST");
    cmd.env("LIBRA_TEST_REBASE_SIGN_FAIL", t2);
    cmd.current_dir(p).args(["rebase", &fx.upstream]);
    let out = cmd.output().expect("run libra rebase without LIBRA_TEST");
    assert_cli_success(&out, "AC103 failpoint inert without LIBRA_TEST");

    let rev_list = run_with_env(
        p,
        &["rev-list", "--reverse", &format!("{}..topic", fx.upstream)],
        &env,
    );
    assert_cli_success(&rev_list, "rev-list");
    let replayed: Vec<String> = String::from_utf8_lossy(&rev_list.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(
        vec![
            sa08j_ls_tree_entries(p, &replayed[0], &env),
            sa08j_ls_tree_entries(p, &replayed[1], &env),
            sa08j_ls_tree_entries(p, &replayed[2], &env),
        ],
        vec![m_t1, m_t2, m_t3.clone()],
        "AC104 trees"
    );

    let abbrev = run_with_env(p, &["rev-parse", "--abbrev-ref", "HEAD"], &env);
    assert_cli_success(&abbrev, "abbrev HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "topic",
        "AC106 on topic"
    );
    let status_done = run_with_env(p, &["status"], &env);
    assert_cli_success(&status_done, "status done");
    assert!(
        !String::from_utf8_lossy(&status_done.stdout).contains("rebase in progress"),
        "AC107 status clean"
    );
    sa08j_assert_index_and_workdir_match(p, &m_t3, &fx.notes_hash, &env, "AC108-AC110");
    sa08j_verify_replayed_signatures(p, &replayed, &fx.upstream, &env);
}

/// I1041-06: `src/command/rebase.rs` routes production index publishing through `index_tx::publish`.
#[test]
fn rebase_routes_index_publish() {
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

    std::fs::write(p.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feat"], p),
        "switch feat",
    );
    std::fs::write(p.join("feat.txt"), "feat\n").expect("write feat");
    assert_cli_success(&run_libra_command(&["add", "feat.txt"], p), "add feat");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat", "--no-verify"], p),
        "commit feat",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("main.txt"), "main\n").expect("write main");
    assert_cli_success(&run_libra_command(&["add", "main.txt"], p), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "commit main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "feat"], p),
        "switch back feat",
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

    assert_cli_success(&run_libra_command(&["rebase", "main"], p), "rebase main");
    let after = read_epoch();
    assert!(
        after > before,
        "rebase must bump index-tx epoch (before={before}, after={after})"
    );
}

/// CSR2-10 (#720 / AC1 / `TC-2274`/`2275`/`2277`/`2278`/`2279` /
/// `t3416-rebase-onto-threedots.sh#2/#3/#5/#6/#7`):
/// - `rebase [-i] --onto main...topic <upstream>`
/// - `rebase [-i] --onto main... <upstream> <branch>` evaluating omitted
///   right-hand side against `<branch>` (not pre-switch HEAD)
/// - multi-base `<rev>...<rev>` / `<rev>...` failing with exit 128 and
///   `"need exactly one merge base"` without mutating HEAD or worktree.
#[test]
fn rebase_onto_threedot_and_multi_base_tc2274_tc2279() {
    let repo = tempdir().expect("csr2-10 rebase threedot tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // Build DAG:
    //   A - B - C (main)
    //        \
    //         D - E (topic)
    //          \
    //           F (side)
    commit_file_via_cli(p, "a.txt", "A\n", "A");
    commit_file_via_cli(p, "b.txt", "B\n", "B");
    let b_oid = rev_parse_cli(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], p),
        "branch topic",
    );
    commit_file_via_cli(p, "d.txt", "D\n", "D");
    let d_oid = rev_parse_cli(p, "HEAD");

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], p),
        "branch side",
    );
    commit_file_via_cli(p, "f.txt", "F\n", "F");

    assert_cli_success(
        &run_libra_command(&["checkout", "topic"], p),
        "checkout topic",
    );
    commit_file_via_cli(p, "e.txt", "E\n", "E");

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file_via_cli(p, "c.txt", "C\n", "C");

    // Helper to list commit subjects from HEAD back to root.
    let subjects = |dir: &std::path::Path| -> Vec<String> {
        let out = run_libra_command(&["log", "--format=%s"], dir);
        assert_cli_success(&out, "log --format=%s");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    };

    // TC-2274 (t3416#2): `rebase --onto main...topic D` while on `test2` (at `side`).
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "test2", "side"], p),
        "setup test2",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--onto", "main...topic", &d_oid], p),
        "TC-2274 rebase --onto main...topic D",
    );
    assert_eq!(subjects(p), vec!["F", "B", "A"]);
    assert_eq!(rev_parse_cli(p, "HEAD^"), b_oid);

    // TC-2275 (t3416#3): `rebase --onto main... D test3` while currently on `main`!
    // Omitted right-hand side of `main...` evaluates against `test3` (merge-base = B),
    // NOT pre-switch HEAD `main` (which would have been C).
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "test3", "side"], p),
        "setup test3",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "switch to main",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--onto", "main...", &d_oid, "test3"], p),
        "TC-2275 rebase --onto main... D test3",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout).trim(),
        "test3"
    );
    assert_eq!(subjects(p), vec!["F", "B", "A"]);
    assert_eq!(rev_parse_cli(p, "HEAD^"), b_oid);

    // TC-2277 (t3416#5): interactive `rebase -i --onto main...topic D`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "test5", "side"], p),
        "setup test5",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["rebase", "-i", "--onto", "main...topic", &d_oid],
            p,
            &[("GIT_SEQUENCE_EDITOR", "true")],
        ),
        "TC-2277 rebase -i --onto main...topic D",
    );
    assert_eq!(subjects(p), vec!["F", "B", "A"]);
    assert_eq!(rev_parse_cli(p, "HEAD^"), b_oid);

    // TC-2278 (t3416#6): interactive `rebase -i --onto main... D test6` from `main`!
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "test6", "side"], p),
        "setup test6",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "switch main for test6",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["rebase", "-i", "--onto", "main...", &d_oid, "test6"],
            p,
            &[("GIT_SEQUENCE_EDITOR", "true")],
        ),
        "TC-2278 rebase -i --onto main... D test6",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout).trim(),
        "test6"
    );
    assert_eq!(subjects(p), vec!["F", "B", "A"]);
    assert_eq!(rev_parse_cli(p, "HEAD^"), b_oid);

    // TC-2279 (t3416#7): criss-cross multiple merge bases -> exit 128 + "need exactly one merge base".
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "cc1", "main~2"], p),
        "cc1",
    );
    commit_file_via_cli(p, "x1.txt", "x1\n", "x1");
    let x1_oid = rev_parse_cli(p, "HEAD");
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "cc2", "main~2"], p),
        "cc2",
    );
    commit_file_via_cli(p, "y1.txt", "y1\n", "y1");
    assert_cli_success(&run_libra_command(&["checkout", "cc1"], p), "checkout cc1");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "merge y1 into cc1", "cc2"], p),
        "merge y1 into cc1",
    );
    assert_cli_success(&run_libra_command(&["checkout", "cc2"], p), "checkout cc2");
    assert_cli_success(
        &run_libra_command(&["merge", "--no-ff", "-m", "merge x1 into cc2", &x1_oid], p),
        "merge x1 into cc2",
    );

    let head_before = rev_parse_cli(p, "HEAD");
    for (label, args) in [
        (
            "non-interactive cc1...cc2",
            vec!["rebase", "--onto", "cc1...cc2", "HEAD~1"],
        ),
        (
            "non-interactive cc1...",
            vec!["rebase", "--onto", "cc1...", "HEAD~1"],
        ),
        (
            "interactive cc1...cc2",
            vec!["rebase", "-i", "--onto", "cc1...cc2", "HEAD~1"],
        ),
    ] {
        let out = run_libra_command_with_env(&args, p, &[("GIT_SEQUENCE_EDITOR", "true")]);
        assert_eq!(out.status.code(), Some(128), "{label} must exit 128");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("need exactly one merge base"),
            "{label} expected 'need exactly one merge base', got:\n{stderr}"
        );
        assert_eq!(
            rev_parse_cli(p, "HEAD"),
            head_before,
            "{label} must not mutate HEAD"
        );
    }

    // Also verify `rebase --onto cc1... cc2~1 cc2` from `main` evaluates `cc1...`
    // against `cc2` (2 bases -> fails before switching off `main`).
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main for 7d",
    );
    let out_branch = run_libra_command(&["rebase", "--onto", "cc1...", "cc2~1", "cc2"], p);
    assert_eq!(out_branch.status.code(), Some(128));
    let stderr_branch = String::from_utf8_lossy(&out_branch.stderr);
    assert!(
        stderr_branch.contains("need exactly one merge base"),
        "expected 'need exactly one merge base', got:\n{stderr_branch}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout).trim(),
        "main",
        "failed preflight must not switch away from main"
    );
}

/// CSR2-12 (#723 / AC3 / `TC-2388`/`2389`/`2457..2459`/`2477` / `t3437`):
/// `checkout --detach <other>` syncs the index cleanly with zero stale staged
/// diff, and same-commit `checkout --detach <same>` preserves staged changes.
#[test]
fn rebase_t3437_detach_sync_and_same_commit_preserve() {
    let repo = tempdir().expect("csr2-12 t3437 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    commit_file_via_cli(p, "a.txt", "A1\n", "A1");
    commit_file_via_cli(p, "a.txt", "A2\n", "A2");
    let a2 = rev_parse_cli(p, "HEAD");
    commit_file_via_cli(p, "a.txt", "A3\n", "A3");
    let a3 = rev_parse_cli(p, "HEAD");

    // 1. Cross-commit `checkout --detach A2` syncs index cleanly (TC-2388).
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &a2], p),
        "checkout --detach A2",
    );
    assert_eq!(rev_parse_cli(p, "HEAD"), a2);
    assert_eq!(std::fs::read_to_string(p.join("a.txt")).unwrap(), "A2\n");
    let st = String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
        .into_owned();
    assert!(
        st.trim().is_empty(),
        "cross-commit detach must leave clean status:\n{st}"
    );

    // 2. Stage a change matching A3 and detach to A3 -> absorbed cleanly.
    std::fs::write(p.join("a.txt"), "A3\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], p),
        "stage matching A3",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &a3], p),
        "checkout --detach A3 with matching staged content",
    );
    let st2 = String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
        .into_owned();
    assert!(
        st2.trim().is_empty(),
        "matching staged change must absorb cleanly:\n{st2}"
    );

    // 3. Same-commit `checkout --detach A3` with staged change preserves it (TC-2389/2457..2459/2477).
    std::fs::write(p.join("extra.txt"), "staged\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "extra.txt"], p),
        "stage extra.txt",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &a3], p),
        "same-commit checkout --detach A3 preserving staged extra.txt",
    );
    let st3 = String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
        .into_owned();
    assert!(
        st3.contains("A  extra.txt"),
        "staged extra.txt must survive:\n{st3}"
    );
}

/// CSR2-12 (#723 / AC4 / `TC-2463`/`2402..2406`/`2464..2473` / `t3424`):
/// rebase with `--empty=drop` (and `--abort`) leaves no stale staged `numbers`
/// entry in the index, and same-commit `checkout -B testing localmods` succeeds
/// preserving staged/unstaged state.
#[test]
fn rebase_t3424_empty_drop_and_same_commit_checkout_b() {
    let repo = tempdir().expect("csr2-12 t3424 tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    commit_file_via_cli(p, "numbers", "1\n2\n3\n", "base numbers");
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "localmods"], p),
        "branch localmods",
    );
    // Commit on localmods whose change will already be present on upstream.
    commit_file_via_cli(p, "numbers", "1\n2\n3\n4\n", "add 4");

    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file_via_cli(p, "numbers", "1\n2\n3\n4\n", "upstream add 4");
    commit_file_via_cli(p, "upstream.txt", "u\n", "upstream extra");
    let upstream_oid = rev_parse_cli(p, "HEAD");

    // Rebase testing (at localmods) onto main with `--empty=drop`: the duplicate
    // commit is dropped cleanly with NO stale staged `numbers` left in the index.
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "testing", "localmods"], p),
        "checkout -B testing localmods",
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--empty=drop", "main"], p),
        "rebase --empty=drop main",
    );
    assert_eq!(rev_parse_cli(p, "HEAD"), upstream_oid);
    let st = String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
        .into_owned();
    assert!(
        st.trim().is_empty(),
        "empty-drop rebase must leave zero stale staged entries, got:\n{st}"
    );

    // Same-commit `checkout -B testing localmods` with staged `numbers` preserves it
    // cleanly without LBR-REPO-003.
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "testing", "localmods"], p),
        "reset testing to localmods",
    );
    std::fs::write(p.join("numbers"), "1\n2\n3\n4\n5\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "numbers"], p), "stage numbers");
    assert_cli_success(
        &run_libra_command(&["checkout", "-B", "testing", "localmods"], p),
        "same-commit checkout -B testing localmods with staged numbers",
    );
    let st_after =
        String::from_utf8_lossy(&run_libra_command(&["status", "--porcelain"], p).stdout)
            .into_owned();
    assert!(
        st_after.contains("M  numbers"),
        "staged numbers must be preserved on same-commit checkout -B:\n{st_after}"
    );
}

// ============================================================================
// SAA-08 (#780): -r/--rebase-merges, -s/--strategy, -X/--strategy-option,
// --show-current-patch, SSH/GPG -f + verify-tag, DEFER-SA-08 signing recovery
// ============================================================================

/// SAA-08 AC1/AC2/AC4: CLI flag matrix — `-s`/`--strategy` (freeing `-s` from
/// `--signoff`), `-X`/`--strategy-option`, `-r`/`--rebase-merges`, `-f`/`--force-rebase`
/// in `--help`, `--show-current-patch` conflict/onto flow (`TC-2289` / `t3400#31`),
/// and deterministic `--apply` refusal (`LBR-UNSUPPORTED-001`).
#[test]
fn saa08_rebase_cli_flags_strategy_options_and_show_current_patch_t3400_31() {
    let repo = tempdir().expect("saa08 cli tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // 1. `--help` advertises `-f`/`--force-rebase`, `-s`/`--strategy`, `-X`/`--strategy-option`,
    //    `-r`/`--rebase-merges`, `--show-current-patch`, and `--signoff` is long-only.
    let help = run_libra_command(&["rebase", "--help"], p);
    assert_cli_success(&help, "rebase --help");
    let help_text = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_text.contains("-f, --force-rebase"),
        "help must advertise -f, --force-rebase:\n{help_text}"
    );
    assert!(
        help_text.contains("-s, --strategy"),
        "help must bind -s to --strategy:\n{help_text}"
    );
    assert!(
        !help_text.contains("-s, --signoff"),
        "--signoff must not steal -s:\n{help_text}"
    );
    assert!(
        help_text.contains("-X, --strategy-option")
            && help_text.contains("-r, --rebase-merges")
            && help_text.contains("--show-current-patch"),
        "help missing SAA-08 flags:\n{help_text}"
    );

    commit_file_via_cli(p, "f.txt", "init\n", "init");
    let init_oid = rev_parse_cli(p, "HEAD");
    commit_file_via_cli(p, "f.txt", "c1\n", "c1");
    commit_file_via_cli(p, "f.txt", "c2\n", "c2");
    let c2_oid = rev_parse_cli(p, "HEAD");

    // 2. Unknown `-s`, `-X`, `--rebase-merges=` fail closed with exit 129 (`LBR-CLI-002`).
    for (args, needle) in [
        (&["rebase", "-s", "bogus", "HEAD~1"][..], "bogus"),
        (&["rebase", "-X", "bogus", "HEAD~1"][..], "bogus"),
        (&["rebase", "--rebase-merges=bogus", "HEAD~1"][..], "bogus"),
    ] {
        let out = run_libra_command(args, p);
        assert_eq!(out.status.code(), Some(129), "bad option {args:?}");
        let (stderr, rep) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(rep.error_code, "LBR-CLI-002", "{args:?}: {stderr}");
        assert!(stderr.contains(needle), "{args:?}: {stderr}");
    }

    // 3. `--apply` rejects merge-only options (`-s`/`-r`) with exit 128.
    let apply_out = run_libra_command(
        &[
            "rebase", "--apply", "-s", "ort", "--onto", &init_oid, "HEAD^",
        ],
        p,
    );
    assert_eq!(apply_out.status.code(), Some(128));
    let (apply_stderr, apply_rep) = parse_cli_error_stderr(&apply_out.stderr);
    assert_eq!(apply_rep.error_code, "LBR-CLI-002");
    assert!(
        apply_stderr.contains("--strategy requires the merge backend"),
        "unexpected stderr: {apply_stderr}"
    );

    // 4. `--show-current-patch` fails with exit 128 when idle.
    let idle = run_libra_command(&["rebase", "--show-current-patch"], p);
    assert_eq!(idle.status.code(), Some(128), "idle show-current-patch");
    assert!(
        String::from_utf8_lossy(&idle.stderr).contains("no rebase in progress"),
        "idle stderr: {}",
        String::from_utf8_lossy(&idle.stderr)
    );

    // 5. TC-2289 (`t3400#31`): `rebase -f --onto init HEAD^` conflicts on c2,
    //    `--show-current-patch` renders c2's commit header + diff hunk.
    let conflict = run_libra_command(&["rebase", "-f", "--onto", &init_oid, "HEAD^"], p);
    assert!(!conflict.status.success(), "c2 onto init should conflict");

    let patch = run_libra_command(&["rebase", "--show-current-patch"], p);
    assert_cli_success(&patch, "rebase --show-current-patch during conflict");
    let patch_stdout = String::from_utf8_lossy(&patch.stdout);
    assert!(
        patch_stdout.contains(&c2_oid)
            && patch_stdout.contains("c2")
            && patch_stdout.contains("-c1")
            && patch_stdout.contains("+c2"),
        "unexpected --show-current-patch output:\n{patch_stdout}"
    );

    assert_cli_success(&run_libra_command(&["rebase", "--abort"], p), "abort");
    let after_abort = run_libra_command(&["rebase", "--show-current-patch"], p);
    assert_eq!(after_abort.status.code(), Some(128));

    // 6. `-X theirs` and `-X ours` resolution direction on linear rebase + persistence.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "feat", &init_oid], p),
        "branch feat",
    );
    commit_file_via_cli(p, "f.txt", "feat-val\n", "feat change");
    assert_cli_success(
        &run_libra_command(&["rebase", "-s", "recursive", "-X", "theirs", "main"], p),
        "rebase -s recursive -X theirs main",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).unwrap(),
        "feat-val\n",
        "-X theirs selects replayed commit"
    );

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "feat-ours", &init_oid], p),
        "branch feat-ours",
    );
    commit_file_via_cli(p, "f.txt", "feat-ours-val\n", "feat ours change");
    assert_cli_success(
        &run_libra_command(
            &["rebase", "-s", "ort", "-X", "theirs", "-X", "ours", "main"],
            p,
        ),
        "rebase -X theirs -X ours (last wins)",
    );
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).unwrap(),
        "c2\n",
        "-X ours (last wins) selects new base"
    );
}

/// SAA-08 AC1: non-interactive `-r`/`--rebase-merges` preserves merge commits,
/// pauses on conflict, supports `--show-current-patch` and `--continue`/`--abort`.
#[test]
fn saa08_rebase_merges_non_interactive_conflict_continue_and_abort() {
    let repo = tempdir().expect("saa08 -r tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    commit_file_via_cli(p, "f.txt", "base\n", "base");
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "side"], p),
        "checkout -b side",
    );
    commit_file_via_cli(p, "f.txt", "side-v1\n", "side1");
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    commit_file_via_cli(p, "f.txt", "main-v1\n", "main1");

    let m = run_libra_command(&["merge", "--no-ff", "side", "-m", "merge side"], p);
    if !m.status.success() {
        std::fs::write(p.join("f.txt"), "merged-v1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add f.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "merge side"], p),
            "commit merge side",
        );
    }
    let orig_head = rev_parse_cli(p, "HEAD");

    // 1. `rebase -f -r HEAD~1` pauses on the merge conflict, `--show-current-patch` works,
    //    and `--abort` restores `orig_head` cleanly.
    let stop = run_libra_command(&["rebase", "-f", "-r", "HEAD~1"], p);
    assert!(
        !stop.status.success(),
        "conflicting merge replay must pause"
    );
    let patch = run_libra_command(&["rebase", "--show-current-patch"], p);
    assert_cli_success(&patch, "show-current-patch on merge stop");
    assert!(
        String::from_utf8_lossy(&patch.stdout).contains(&orig_head),
        "patch should reference stopped merge commit"
    );
    assert_cli_success(&run_libra_command(&["rebase", "--abort"], p), "abort -r");
    assert_eq!(rev_parse_cli(p, "HEAD"), orig_head);

    // 2. `rebase -f -r HEAD~1`, resolve manually, `--continue` completes preserving 2 parents.
    let stop2 = run_libra_command(&["rebase", "-f", "-r", "HEAD~1"], p);
    assert!(
        !stop2.status.success(),
        "conflicting merge replay must pause"
    );
    std::fs::write(p.join("f.txt"), "resolved-after-r\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage resolved");
    assert_cli_success(
        &run_libra_command(&["rebase", "--continue"], p),
        "continue -r merge",
    );
    let parents = run_libra_command(&["rev-list", "--parents", "-n", "1", "HEAD"], p);
    assert_cli_success(&parents, "rev-list --parents");
    let tokens: Vec<&str> = String::from_utf8_lossy(&parents.stdout)
        .split_whitespace()
        .map(str::to_string)
        .collect::<Vec<_>>()
        .leak()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(tokens.len(), 3, "continued merge must keep 2 parents");
    assert_eq!(
        std::fs::read_to_string(p.join("f.txt")).unwrap(),
        "resolved-after-r\n"
    );
}

/// SAA-08 AC4 (`TC-0931` `t7528#1`, `TC-2972` `t7030#2`, `TC-2974` `t7031#1`):
/// `libra rebase -f HEAD^^` under both SSH signing (`gpg.format=ssh`) and vault
/// OpenPGP signing re-signs commits, produces verifiable `sixth-signed` and
/// `seventh-signed` tags via `libra verify-tag` and `libra log --show-signature`.
#[test]
fn saa08_rebase_force_ssh_and_openpgp_signed_tags_t7528_t7030_t7031() {
    // --- Part 1: SSH signing (`t7528#1` TC-0931 & `t7031#1` TC-2974) ---
    let home_ssh = tempdir().expect("ssh home");
    let env_ssh = rebase_signing_env(home_ssh.path());
    let (_key_dir, priv_key, allowed_signers) = generate_ssh_signing_key();
    let repo_ssh = tempdir().expect("ssh repo");
    let ps = repo_ssh.path();

    assert_cli_success(
        &run_with_env(ps, &["init", "-q", "."], &env_ssh),
        "init ssh",
    );
    assert_cli_success(
        &run_with_env(ps, &["config", "user.name", "Test User"], &env_ssh),
        "user.name",
    );
    assert_cli_success(
        &run_with_env(ps, &["config", "user.email", "test@example.com"], &env_ssh),
        "user.email",
    );
    assert_cli_success(
        &run_with_env(ps, &["config", "gpg.format", "ssh"], &env_ssh),
        "gpg.format=ssh",
    );
    assert_cli_success(
        &run_with_env(
            ps,
            &["config", "user.signingkey", &priv_key.display().to_string()],
            &env_ssh,
        ),
        "user.signingkey",
    );
    assert_cli_success(
        &run_with_env(
            ps,
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                &allowed_signers.display().to_string(),
            ],
            &env_ssh,
        ),
        "allowedSignersFile",
    );
    assert_cli_success(
        &run_with_env(ps, &["config", "commit.gpgSign", "false"], &env_ssh),
        "initial unsigned",
    );
    for (file, body, msg) in [
        ("a.txt", "1\n", "fifth"),
        ("b.txt", "2\n", "sixth"),
        ("c.txt", "3\n", "seventh"),
    ] {
        std::fs::write(ps.join(file), body).unwrap();
        assert_cli_success(&run_with_env(ps, &["add", file], &env_ssh), "add");
        assert_cli_success(
            &run_with_env(ps, &["commit", "-m", msg, "--no-verify"], &env_ssh),
            msg,
        );
    }
    let old_sixth =
        String::from_utf8_lossy(&run_with_env(ps, &["rev-parse", "HEAD^"], &env_ssh).stdout)
            .trim()
            .to_string();
    let old_seventh =
        String::from_utf8_lossy(&run_with_env(ps, &["rev-parse", "HEAD"], &env_ssh).stdout)
            .trim()
            .to_string();

    assert_cli_success(
        &run_with_env(ps, &["config", "commit.gpgSign", "true"], &env_ssh),
        "commit.gpgSign=true",
    );
    assert_cli_success(
        &run_with_env(ps, &["rebase", "-f", "HEAD^^"], &env_ssh),
        "ssh rebase -f HEAD^^",
    );
    let new_sixth =
        String::from_utf8_lossy(&run_with_env(ps, &["rev-parse", "HEAD^"], &env_ssh).stdout)
            .trim()
            .to_string();
    let new_seventh =
        String::from_utf8_lossy(&run_with_env(ps, &["rev-parse", "HEAD"], &env_ssh).stdout)
            .trim()
            .to_string();
    assert_ne!(new_sixth, old_sixth, "HEAD^ must be rewritten & SSH-signed");
    assert_ne!(
        new_seventh, old_seventh,
        "HEAD must be rewritten & SSH-signed"
    );
    verify_ssh_signed_commit(ps, &env_ssh, &allowed_signers);

    let log_sig = run_with_env(ps, &["log", "-n", "2", "--show-signature"], &env_ssh);
    assert_cli_success(&log_sig, "log --show-signature ssh");
    let log_sig_text = String::from_utf8_lossy(&log_sig.stdout);
    assert!(
        log_sig_text.contains("Good \"git\" signature"),
        "SSH log --show-signature should report valid signature:\n{log_sig_text}"
    );

    // Create & verify SSH-signed tags `sixth-signed` and `seventh-signed` (TC-0931 / TC-2974).
    assert_cli_success(
        &run_with_env(ps, &["verify-commit", "HEAD^", "HEAD"], &env_ssh),
        "verify-commit HEAD^ HEAD (ssh)",
    );
    assert_cli_success(
        &run_with_env(
            ps,
            &["tag", "-s", "sixth-signed", "-m", "sixth", "HEAD^"],
            &env_ssh,
        ),
        "tag -s sixth-signed",
    );
    assert_cli_success(
        &run_with_env(
            ps,
            &["tag", "-s", "seventh-signed", "-m", "seventh", "HEAD"],
            &env_ssh,
        ),
        "tag -s seventh-signed",
    );
    assert_cli_success(
        &run_with_env(ps, &["tag", "-v", "sixth-signed"], &env_ssh),
        "tag -v sixth-signed (ssh)",
    );
    assert_cli_success(
        &run_with_env(ps, &["tag", "-v", "seventh-signed"], &env_ssh),
        "tag -v seventh-signed (ssh)",
    );

    // --- Part 2: OpenPGP / vault signing (`t7510#2` TC-0911 & `t7030#2` TC-2972) ---
    let home_pgp = tempdir().expect("pgp home");
    let env_pgp = rebase_signing_env(home_pgp.path());
    let (repo_pgp, _upstream) = signing_rebase_fixture(true, false, &env_pgp);
    let pp = repo_pgp.path();
    std::fs::write(pp.join("extra.txt"), "extra\n").unwrap();
    assert_cli_success(
        &run_with_env(pp, &["add", "extra.txt"], &env_pgp),
        "add extra",
    );
    assert_cli_success(
        &run_with_env(pp, &["commit", "-m", "seventh", "--no-verify"], &env_pgp),
        "commit seventh",
    );
    assert_cli_success(
        &run_with_env(pp, &["config", "commit.gpgSign", "true"], &env_pgp),
        "gpgSign=true",
    );
    let old_head_pgp =
        String::from_utf8_lossy(&run_with_env(pp, &["rev-parse", "HEAD"], &env_pgp).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_with_env(pp, &["rebase", "-f", "HEAD^^"], &env_pgp),
        "pgp rebase -f HEAD^^",
    );
    let new_head_pgp =
        String::from_utf8_lossy(&run_with_env(pp, &["rev-parse", "HEAD"], &env_pgp).stdout)
            .trim()
            .to_string();
    assert_ne!(new_head_pgp, old_head_pgp);
    assert!(rebased_has_gpgsig(pp, &env_pgp));
    assert_cli_success(
        &run_with_env(pp, &["verify-commit", "HEAD^", "HEAD"], &env_pgp),
        "verify-commit HEAD^ HEAD (pgp)",
    );
    assert_cli_success(
        &run_with_env(
            pp,
            &["tag", "-s", "sixth-signed", "-m", "sixth", "HEAD^"],
            &env_pgp,
        ),
        "pgp tag -s sixth-signed",
    );
    assert_cli_success(
        &run_with_env(
            pp,
            &["tag", "-s", "seventh-signed", "-m", "seventh", "HEAD"],
            &env_pgp,
        ),
        "pgp tag -s seventh-signed",
    );
    assert_cli_success(
        &run_with_env(pp, &["tag", "-v", "sixth-signed"], &env_pgp),
        "tag -v sixth-signed (pgp)",
    );
    assert_cli_success(
        &run_with_env(pp, &["tag", "-v", "seventh-signed"], &env_pgp),
        "tag -v seventh-signed (pgp)",
    );
}

/// SAA-08 AC5 (`DEFER-SA-08`): `rebase --skip` from a `ReplayErrorKind::Sign`
/// stop state, plus signing-failure stop & `--continue`/`--skip`/`--abort`
/// recovery for `reword`, `edit`, `amend!`, `fixup -C`, and `fixup -c`.
#[cfg(unix)]
#[test]
fn saa08_rebase_sign_failure_skip_and_interactive_rewrite_recovery() {
    use std::os::unix::fs::PermissionsExt;

    // --- Part A: `--skip` from `ReplayErrorKind::Sign` stop ---
    let home = tempdir().expect("skip sign home");
    let env = rebase_signing_env(home.path());
    let fx = sa08j_setup_fixture(true, false, &env);
    let p = fx.repo.path();
    let (_t1, t2, _t3) = (&fx.commits[0], &fx.commits[1], &fx.commits[2]);
    let fail_t2 = sa08j_env_with_failpoint(&env, t2);
    let stop = run_with_env(p, &["rebase", &fx.upstream], &fail_t2);
    let (_, rep) = parse_cli_error_stderr(&stop.stderr);
    assert_eq!(rep.error_code, "LBR-AUTH-001", "Part A sign stop");

    let skipped = run_with_env(p, &["rebase", "--skip"], &env);
    assert_cli_success(&skipped, "Part A rebase --skip from Sign stop");
    let log = String::from_utf8_lossy(
        &run_with_env(
            p,
            &["log", "--format=%s", &format!("{}..HEAD", fx.upstream)],
            &env,
        )
        .stdout,
    )
    .into_owned();
    assert!(
        log.contains("t1") && !log.contains("t2") && log.contains("t3"),
        "Part A skipped t2, kept t1 & t3:\n{log}"
    );
    assert_eq!(
        std::fs::read_to_string(p.join("g.txt")).unwrap(),
        "base-g\n",
        "Part A skipped t2's tree must be rolled back"
    );
    assert!(rebased_has_gpgsig(p, &env), "Part A tip must be signed");

    // --- Part B: interactive `reword` signing failure -> `--continue` (without
    // reopening editor), `--skip`, and `--abort` ---
    let make_reword_env = |dir: &std::path::Path, base_env: &[(String, String)]| {
        let seq = dir.join("seq-reword.sh");
        std::fs::write(&seq, "#!/bin/sh\nsed -i '1s/^pick /reword /' \"$1\"\n").unwrap();
        std::fs::set_permissions(&seq, std::fs::Permissions::from_mode(0o755)).unwrap();
        let msg = dir.join("msg-reword.sh");
        std::fs::write(&msg, "#!/bin/sh\nprintf 'reworded-by-editor\\n' > \"$1\"\n").unwrap();
        std::fs::set_permissions(&msg, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut e = base_env.to_vec();
        e.push(("GIT_SEQUENCE_EDITOR".into(), seq.display().to_string()));
        e.push(("GIT_EDITOR".into(), msg.display().to_string()));
        e
    };

    // B1: reword sign-stop -> `--continue` preserves edited message with `GIT_EDITOR=false`.
    let home_b1 = tempdir().expect("b1");
    let env_b1 = rebase_signing_env(home_b1.path());
    let (repo_b1, up_b1) = signing_rebase_fixture(true, false, &env_b1);
    let pb1 = repo_b1.path();
    assert_cli_success(
        &run_with_env(pb1, &["config", "commit.gpgSign", "true"], &env_b1),
        "gpgSign=true",
    );
    let orig_b1 =
        String::from_utf8_lossy(&run_with_env(pb1, &["rev-parse", "HEAD"], &env_b1).stdout)
            .trim()
            .to_string();
    let e_b1 = sa08j_env_with_failpoint(&make_reword_env(home_b1.path(), &env_b1), &orig_b1);
    let stop_b1 = run_with_env(pb1, &["rebase", "-i", &up_b1], &e_b1);
    let (_, rep_b1) = parse_cli_error_stderr(&stop_b1.stderr);
    assert_eq!(rep_b1.error_code, "LBR-AUTH-001", "B1 reword sign stop");

    let mut cont_env_b1 = env_b1.clone();
    cont_env_b1.push(("GIT_EDITOR".into(), "false".into()));
    assert_cli_success(
        &run_with_env(pb1, &["rebase", "--continue"], &cont_env_b1),
        "B1 continue without re-opening editor",
    );
    let msg_b1 =
        String::from_utf8_lossy(&run_with_env(pb1, &["log", "-1", "--format=%s"], &env_b1).stdout)
            .trim()
            .to_string();
    assert_eq!(msg_b1, "reworded-by-editor", "B1 preserved edited message");
    assert_signed_tip(pb1, &up_b1, &env_b1);

    // B2: reword sign-stop -> `--skip` and `--abort`.
    let home_b2 = tempdir().expect("b2");
    let env_b2 = rebase_signing_env(home_b2.path());
    let (repo_b2, up_b2) = signing_rebase_fixture(true, false, &env_b2);
    let pb2 = repo_b2.path();
    assert_cli_success(
        &run_with_env(pb2, &["config", "commit.gpgSign", "true"], &env_b2),
        "gpgSign=true",
    );
    let orig_b2 =
        String::from_utf8_lossy(&run_with_env(pb2, &["rev-parse", "HEAD"], &env_b2).stdout)
            .trim()
            .to_string();
    let e_b2 = sa08j_env_with_failpoint(&make_reword_env(home_b2.path(), &env_b2), &orig_b2);
    let stop_b2 = run_with_env(pb2, &["rebase", "-i", &up_b2], &e_b2);
    let (_, rep_b2) = parse_cli_error_stderr(&stop_b2.stderr);
    assert_eq!(rep_b2.error_code, "LBR-AUTH-001", "B2 reword sign stop");
    assert_cli_success(
        &run_with_env(pb2, &["rebase", "--abort"], &env_b2),
        "B2 abort from reword sign stop",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_with_env(pb2, &["rev-parse", "HEAD"], &env_b2).stdout).trim(),
        orig_b2
    );
    let stop_b2_skip = run_with_env(pb2, &["rebase", "-i", &up_b2], &e_b2);
    let (_, rep_b2s) = parse_cli_error_stderr(&stop_b2_skip.stderr);
    assert_eq!(rep_b2s.error_code, "LBR-AUTH-001");
    assert_cli_success(
        &run_with_env(pb2, &["rebase", "--skip"], &env_b2),
        "B2 skip from reword sign stop",
    );
    let up_b2_oid =
        String::from_utf8_lossy(&run_with_env(pb2, &["rev-parse", &up_b2], &env_b2).stdout)
            .trim()
            .to_string();
    assert_eq!(
        String::from_utf8_lossy(&run_with_env(pb2, &["rev-parse", "HEAD"], &env_b2).stdout).trim(),
        up_b2_oid
    );

    // --- Part C: interactive `edit` staged-amend signing failure -> `--continue` & `--skip` ---
    let home_c = tempdir().expect("c");
    let env_c = rebase_signing_env(home_c.path());
    let (repo_c, up_c) = signing_rebase_fixture(true, false, &env_c);
    let pc = repo_c.path();
    assert_cli_success(
        &run_with_env(pc, &["config", "commit.gpgSign", "true"], &env_c),
        "gpgSign=true",
    );
    let orig_c = String::from_utf8_lossy(&run_with_env(pc, &["rev-parse", "HEAD"], &env_c).stdout)
        .trim()
        .to_string();
    let seq_edit = home_c.path().join("seq-edit.sh");
    std::fs::write(&seq_edit, "#!/bin/sh\nsed -i 's/^pick /edit /' \"$1\"\n").unwrap();
    std::fs::set_permissions(&seq_edit, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut e_c = env_c.clone();
    e_c.push(("GIT_SEQUENCE_EDITOR".into(), seq_edit.display().to_string()));
    assert_cli_success(
        &run_with_env(pc, &["rebase", "-i", &up_c], &e_c),
        "Part C edit pause",
    );
    std::fs::write(pc.join("f.txt"), "staged-edit-c\n").unwrap();
    assert_cli_success(&run_with_env(pc, &["add", "f.txt"], &env_c), "stage f.txt");
    let fail_c = sa08j_env_with_failpoint(&env_c, &orig_c);
    let stop_c = run_with_env(pc, &["rebase", "--continue"], &fail_c);
    let (_, rep_c) = parse_cli_error_stderr(&stop_c.stderr);
    assert_eq!(
        rep_c.error_code, "LBR-AUTH-001",
        "Part C edit amend sign stop"
    );
    assert_cli_success(
        &run_with_env(pc, &["rebase", "--continue"], &env_c),
        "Part C continue after sign fix",
    );
    assert_eq!(
        std::fs::read_to_string(pc.join("f.txt")).unwrap(),
        "staged-edit-c\n"
    );
    assert_signed_tip(pc, &up_c, &env_c);

    // --- Part D: `amend!`, `fixup -C`, and `fixup -c` signing failure -> `--continue` ---
    let home_d = tempdir().expect("d");
    let env_d = rebase_signing_env(home_d.path());
    let (repo_d, up_d) = signing_rebase_fixture(true, false, &env_d);
    let pd = repo_d.path();
    std::fs::write(pd.join("g.txt"), "amend-g\n").unwrap();
    assert_cli_success(&run_with_env(pd, &["add", "g.txt"], &env_d), "add g.txt");
    assert_cli_success(
        &run_with_env(
            pd,
            &["commit", "-m", "amend! T\n\namended-subject", "--no-verify"],
            &env_d,
        ),
        "commit amend! T",
    );
    let amend_oid =
        String::from_utf8_lossy(&run_with_env(pd, &["rev-parse", "HEAD"], &env_d).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_with_env(pd, &["config", "commit.gpgSign", "true"], &env_d),
        "gpgSign=true",
    );
    let fail_d = sa08j_env_with_failpoint(&env_d, &amend_oid);
    let stop_d = run_with_env(pd, &["rebase", "--autosquash", &up_d], &fail_d);
    let (_, rep_d) = parse_cli_error_stderr(&stop_d.stderr);
    assert_eq!(rep_d.error_code, "LBR-AUTH-001", "Part D amend! sign stop");
    assert_cli_success(
        &run_with_env(pd, &["rebase", "--continue"], &env_d),
        "Part D amend! continue",
    );
    let msg_d =
        String::from_utf8_lossy(&run_with_env(pd, &["log", "-1", "--format=%s"], &env_d).stdout)
            .trim()
            .to_string();
    assert_eq!(msg_d, "amended-subject");
    assert_signed_tip(pd, &up_d, &env_d);

    // Interactive `fixup -C` and `fixup -c` signing failure -> `--continue`.
    for (flag, expected_msg) in [("-C", "fixup-src-msg"), ("-c", "fixup-c-edited")] {
        let home_f = tempdir().expect("fixup-f");
        let env_f = rebase_signing_env(home_f.path());
        let (repo_f, up_f) = signing_rebase_fixture(true, false, &env_f);
        let pf = repo_f.path();
        std::fs::write(pf.join("g.txt"), "fix-g\n").unwrap();
        assert_cli_success(&run_with_env(pf, &["add", "g.txt"], &env_f), "add g.txt");
        assert_cli_success(
            &run_with_env(
                pf,
                &["commit", "-m", "fixup-src-msg", "--no-verify"],
                &env_f,
            ),
            "commit fixup-src-msg",
        );
        let fix_oid =
            String::from_utf8_lossy(&run_with_env(pf, &["rev-parse", "HEAD"], &env_f).stdout)
                .trim()
                .to_string();
        assert_cli_success(
            &run_with_env(pf, &["config", "commit.gpgSign", "true"], &env_f),
            "gpgSign=true",
        );
        let seq_f = home_f.path().join("seq-fix.sh");
        std::fs::write(
            &seq_f,
            format!("#!/bin/sh\nsed -i '2s/^pick /fixup {flag} /' \"$1\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&seq_f, std::fs::Permissions::from_mode(0o755)).unwrap();
        let msg_f = home_f.path().join("msg-fix.sh");
        std::fs::write(&msg_f, "#!/bin/sh\nprintf 'fixup-c-edited\\n' > \"$1\"\n").unwrap();
        std::fs::set_permissions(&msg_f, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut e_f = sa08j_env_with_failpoint(&env_f, &fix_oid);
        e_f.push(("GIT_SEQUENCE_EDITOR".into(), seq_f.display().to_string()));
        e_f.push(("GIT_EDITOR".into(), msg_f.display().to_string()));

        let stop_f = run_with_env(pf, &["rebase", "-i", &up_f], &e_f);
        let (_, rep_f) = parse_cli_error_stderr(&stop_f.stderr);
        assert_eq!(rep_f.error_code, "LBR-AUTH-001", "fixup {flag} sign stop");

        let mut cont_f = env_f.clone();
        cont_f.push(("GIT_EDITOR".into(), "false".into()));
        assert_cli_success(
            &run_with_env(pf, &["rebase", "--continue"], &cont_f),
            &format!("fixup {flag} continue"),
        );
        let got_msg = String::from_utf8_lossy(
            &run_with_env(pf, &["log", "-1", "--format=%s"], &env_f).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(got_msg, expected_msg, "fixup {flag} message");
        assert_signed_tip(pf, &up_f, &env_f);
    }
}

/// MP2-08 (`#994`): Standalone `rebase` and `rebase -m` emit Git-compatible
/// conflict diagnostics (`Auto-merging`, `CONFLICT (content)`, `error: could not apply`,
/// `hint:`) on human stderr while staying silent under `--json`.
#[test]
fn rebase_conflict_emits_git_diagnostics_mp208() {
    for mode in [vec!["rebase", "main"], vec!["rebase", "-m", "main"]] {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join("conflict.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic"], p),
            "switch topic",
        );
        fs::write(p.join("conflict.txt"), "topic\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add topic");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic edit", "--no-verify"], p),
            "commit topic",
        );

        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::write(p.join("conflict.txt"), "main\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "conflict.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main edit", "--no-verify"], p),
            "commit main",
        );

        assert_cli_success(&run_libra_command(&["switch", "topic"], p), "back topic");
        let out = run_libra_command(&mode, p);
        assert!(!out.status.success(), "{mode:?} must stop on conflict");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Auto-merging conflict.txt"),
            "{mode:?}:\n{stderr}"
        );
        assert!(
            stderr.contains("CONFLICT (content): Merge conflict in conflict.txt"),
            "{mode:?}:\n{stderr}"
        );
        assert!(
            stderr.contains("error: could not apply "),
            "{mode:?}:\n{stderr}"
        );
        assert!(stderr.contains("topic edit"), "{mode:?}:\n{stderr}");
        assert!(stderr.contains("hint:"), "{mode:?}:\n{stderr}");

        assert_cli_success(&run_libra_command(&["rebase", "--abort"], p), "abort");
    }
}

/// CSR2-14 (`t/t3433-rebase-across-mode-change.sh#2-#4`, TC-2449..2451):
/// `rebase side1`, `rebase -m side1`, and `rebase -m --exec "..." side1`
/// cleanly traverse directory -> symlink, symlink -> directory, and directory -> file
/// mode changes without EISDIR / ENOTDIR failures.
#[cfg(unix)]
#[test]
fn rebase_across_mode_change_dir_symlink_t3433_csr214() {
    let make_dir_to_symlink_repo = || {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);

        fs::create_dir_all(p.join("DS")).unwrap();
        fs::write(p.join("DS/file1"), "f1\n").unwrap();
        fs::write(p.join("DS/file2"), "f2\n").unwrap();
        fs::write(p.join("other.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
            "commit initial",
        );

        // side1: replace directory DS/ with symlink DS -> target.
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "side1"], p),
            "switch side1",
        );
        fs::remove_dir_all(p.join("DS")).unwrap();
        std::os::unix::fs::symlink("target", p.join("DS")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A"], p), "add DS symlink");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "DS dir to symlink", "--no-verify"], p),
            "commit side1",
        );

        // side2: branch from main, modify unrelated file.
        assert_cli_success(
            &run_libra_command(&["switch", "-c", "side2", "main"], p),
            "switch side2",
        );
        fs::write(p.join("other.txt"), "side2\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "other.txt"], p), "add other");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "side2 edit", "--no-verify"], p),
            "commit side2",
        );
        repo
    };

    for (label, args) in [
        ("t3433#2 plain rebase", vec!["rebase", "side1"]),
        ("t3433#3 rebase -m", vec!["rebase", "-m", "side1"]),
        (
            "t3433#4 rebase -m --exec",
            vec!["rebase", "-m", "--exec", "true", "side1"],
        ),
    ] {
        let repo = make_dir_to_symlink_repo();
        let p = repo.path();
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, label);
        let meta = fs::symlink_metadata(p.join("DS")).expect("lstat DS");
        assert!(
            meta.file_type().is_symlink(),
            "{label}: DS must be a symlink, got {:?}",
            meta.file_type()
        );
        assert_eq!(fs::read_link(p.join("DS")).unwrap(), Path::new("target"));
        assert_eq!(fs::read_to_string(p.join("other.txt")).unwrap(), "side2\n");
        assert!(
            run_libra_command(&["status", "--porcelain"], p)
                .stdout
                .is_empty(),
            "{label}: worktree must be clean"
        );
    }

    // Reverse: symlink -> directory AND directory -> regular file.
    for (label, replace_with_dir) in [("symlink->dir", true), ("dir->file", false)] {
        let repo = tempdir().expect("tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);

        if replace_with_dir {
            std::os::unix::fs::symlink("target", p.join("item")).unwrap();
        } else {
            fs::create_dir_all(p.join("item/sub")).unwrap();
            fs::write(p.join("item/sub/x"), "x\n").unwrap();
        }
        fs::write(p.join("note.txt"), "v0\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );

        assert_cli_success(&run_libra_command(&["switch", "-c", "up"], p), "switch up");
        if replace_with_dir {
            assert_cli_success(&run_libra_command(&["rm", "item"], p), "rm item");
            fs::create_dir_all(p.join("item/sub")).unwrap();
            fs::write(p.join("item/sub/x"), "restored\n").unwrap();
        } else {
            assert_cli_success(&run_libra_command(&["rm", "-r", "item"], p), "rm -r item");
            fs::write(p.join("item"), "plain file\n").unwrap();
        }
        assert_cli_success(&run_libra_command(&["add", "-A"], p), "add up");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "mode change", "--no-verify"], p),
            "commit up",
        );

        assert_cli_success(
            &run_libra_command(&["switch", "-c", "topic", "main"], p),
            "switch topic",
        );
        fs::write(p.join("note.txt"), "v1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "note.txt"], p), "add note");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "topic edit", "--no-verify"], p),
            "commit topic",
        );

        assert_cli_success(&run_libra_command(&["rebase", "-m", "up"], p), label);
        if replace_with_dir {
            assert!(fs::symlink_metadata(p.join("item")).unwrap().is_dir());
            assert_eq!(
                fs::read_to_string(p.join("item/sub/x")).unwrap(),
                "restored\n"
            );
        } else {
            assert!(fs::symlink_metadata(p.join("item")).unwrap().is_file());
            assert_eq!(fs::read_to_string(p.join("item")).unwrap(), "plain file\n");
        }
        assert_eq!(fs::read_to_string(p.join("note.txt")).unwrap(), "v1\n");
    }
}

/// LSD-27 (`#1040`, TC-2368/2395/2409) & GIC-07 (`TC-0421/0422`):
/// `rebase --apply` supports conflict -> `--continue` (recording `(pick)` in
/// HEAD reflog, unlike `--merge` which records `(continue)`), `--skip`, and
/// `--abort` with and without `GIT_REFLOG_ACTION`, and fires `post-checkout`
/// on both `--merge` and `--apply`.
#[test]
fn rebase_apply_continue_skip_abort_reflog() {
    let setup_conflict = || {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join("f.txt"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        assert_cli_success(&run_libra_command(&["switch", "-c", "topic"], p), "topic");
        fs::write(p.join("ok1.txt"), "ok1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "ok1.txt"], p), "add ok1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "pick-one", "--no-verify"], p),
            "commit pick-one",
        );
        fs::write(p.join("f.txt"), "topic-edit\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add conflict");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "conflict-commit", "--no-verify"], p),
            "commit conflict",
        );
        fs::write(p.join("ok2.txt"), "ok2\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "ok2.txt"], p), "add ok2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "pick-two", "--no-verify"], p),
            "commit pick-two",
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
        fs::write(p.join("f.txt"), "main-edit\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add main");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "main-change", "--no-verify"], p),
            "commit main",
        );
        assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
        dir
    };

    for action_env in [None, Some("my-reflog-action")] {
        let prefix = action_env.unwrap_or("rebase");
        let env_pairs: Vec<(&str, &str)> = action_env
            .into_iter()
            .map(|v| ("GIT_REFLOG_ACTION", v))
            .collect();

        // 1. --apply + conflict + --continue -> HEAD reflog uses `(pick)` for resolved commit
        {
            let repo = setup_conflict();
            let p = repo.path();
            let main_oid =
                String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout)
                    .trim()
                    .to_string();
            let orig_topic =
                String::from_utf8_lossy(&run_libra_command(&["rev-parse", "topic"], p).stdout)
                    .trim()
                    .to_string();

            let start = run_libra_command_with_env(&["rebase", "--apply", "main"], p, &env_pairs);
            assert!(!start.status.success(), "expected conflict on --apply");
            fs::write(p.join("f.txt"), "resolved\n").unwrap();
            assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage resolved");
            let cont = run_libra_command_with_env(&["rebase", "--continue"], p, &env_pairs);
            assert_cli_success(&cont, "rebase --apply --continue");

            let head_gs = run_libra_command(&["log", "-g", "--format=%gs", "-5"], p);
            assert_cli_success(&head_gs, "HEAD reflog after --apply continue");
            let head_lines: Vec<String> = String::from_utf8_lossy(&head_gs.stdout)
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                head_lines,
                vec![
                    format!("{prefix} (finish): returning to refs/heads/topic"),
                    format!("{prefix} (pick): pick-two"),
                    format!("{prefix} (pick): conflict-commit"),
                    format!("{prefix} (pick): pick-one"),
                    format!("{prefix} (start): checkout main"),
                ]
            );

            let br_gs = run_libra_command(&["log", "-g", "--format=%gs", "-2", "topic"], p);
            assert_cli_success(&br_gs, "topic reflog after --apply continue");
            let br_lines: Vec<String> = String::from_utf8_lossy(&br_gs.stdout)
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                br_lines,
                vec![
                    format!("{prefix} (finish): refs/heads/topic onto {main_oid}"),
                    "commit: pick-two".to_string(),
                ]
            );
            let prev_topic = run_libra_command(&["rev-parse", "topic@{1}"], p);
            assert_cli_success(&prev_topic, "topic@{1}");
            assert_eq!(
                String::from_utf8_lossy(&prev_topic.stdout).trim(),
                orig_topic
            );
        }

        // 2. --apply + conflict + --skip
        {
            let repo = setup_conflict();
            let p = repo.path();
            let main_oid =
                String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout)
                    .trim()
                    .to_string();
            let start = run_libra_command_with_env(&["rebase", "--apply", "main"], p, &env_pairs);
            assert!(!start.status.success(), "expected conflict on --apply");
            let skip = run_libra_command_with_env(&["rebase", "--skip"], p, &env_pairs);
            assert_cli_success(&skip, "rebase --apply --skip");

            let head_gs = run_libra_command(&["log", "-g", "--format=%gs", "-4"], p);
            assert_cli_success(&head_gs, "HEAD reflog after --apply skip");
            let head_lines: Vec<String> = String::from_utf8_lossy(&head_gs.stdout)
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                head_lines,
                vec![
                    format!("{prefix} (finish): returning to refs/heads/topic"),
                    format!("{prefix} (pick): pick-two"),
                    format!("{prefix} (pick): pick-one"),
                    format!("{prefix} (start): checkout main"),
                ]
            );
            let br_gs = run_libra_command(&["log", "-g", "--format=%gs", "-1", "topic"], p);
            assert_cli_success(&br_gs, "topic reflog after --apply skip");
            assert_eq!(
                String::from_utf8_lossy(&br_gs.stdout).trim(),
                format!("{prefix} (finish): refs/heads/topic onto {main_oid}")
            );
        }

        // 3. --apply + conflict + --abort (branch reflog untouched)
        {
            let repo = setup_conflict();
            let p = repo.path();
            let br_before = String::from_utf8_lossy(
                &run_libra_command(&["log", "-g", "--format=%gs", "topic"], p).stdout,
            )
            .to_string();
            let start = run_libra_command_with_env(&["rebase", "--apply", "main"], p, &env_pairs);
            assert!(!start.status.success(), "expected conflict on --apply");
            let abort = run_libra_command_with_env(&["rebase", "--abort"], p, &env_pairs);
            assert_cli_success(&abort, "rebase --apply --abort");

            let head_gs = run_libra_command(&["log", "-g", "--format=%gs", "-3"], p);
            assert_cli_success(&head_gs, "HEAD reflog after --apply abort");
            let head_lines: Vec<String> = String::from_utf8_lossy(&head_gs.stdout)
                .lines()
                .map(str::to_string)
                .collect();
            assert_eq!(
                head_lines,
                vec![
                    format!("{prefix} (abort): returning to refs/heads/topic"),
                    format!("{prefix} (pick): pick-one"),
                    format!("{prefix} (start): checkout main"),
                ]
            );
            let br_after = String::from_utf8_lossy(
                &run_libra_command(&["log", "-g", "--format=%gs", "topic"], p).stdout,
            )
            .to_string();
            assert_eq!(
                br_before, br_after,
                "abort must not append to branch reflog"
            );
        }
    }

    // 4. GIC-07 (`TC-0421/#0422`): post-checkout hook fires on both `--merge` and `--apply`.
    #[cfg(unix)]
    for mode in ["--merge", "--apply"] {
        use std::os::unix::fs::PermissionsExt;

        let repo = tempdir().expect("hook tempdir");
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join("a.txt"), "1\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
            "c1",
        );
        assert_cli_success(&run_libra_command(&["switch", "-c", "topic"], p), "topic");
        fs::write(p.join("b.txt"), "2\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
            "c2",
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], p), "main");
        fs::write(p.join("c.txt"), "3\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add c");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
            "c3",
        );
        assert_cli_success(&run_libra_command(&["switch", "topic"], p), "topic");

        let hooks_dir = p.join(".libra/hooks");
        fs::create_dir_all(&hooks_dir).unwrap();
        let hook_log = p.join("post-checkout.log");
        let hook_path = hooks_dir.join("post-checkout");
        fs::write(
            &hook_path,
            format!(
                "#!/bin/sh\necho \"$1 $2 $3\" >> \"{}\"\n",
                hook_log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).unwrap();

        let old_head =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
                .trim()
                .to_string();
        let onto_oid =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], p).stdout)
                .trim()
                .to_string();

        assert_cli_success(
            &run_libra_command(&["rebase", mode, "main"], p),
            &format!("rebase {mode} main with post-checkout hook"),
        );
        let recorded = fs::read_to_string(&hook_log).expect("post-checkout hook must run");
        assert_eq!(
            recorded.trim(),
            format!("{old_head} {onto_oid} 1"),
            "post-checkout args for rebase {mode}"
        );
    }
}

/// CSN-04 (#762 / TC-2333, `t/t3434-rebase-i18n.sh` #4/#5/#6):
/// rebasing ISO-8859-1 commits cleanly and across conflicts + `rebase --continue`
/// preserves `encoding ISO-8859-1` under `i18n.commitEncoding=ISO-8859-1` and
/// transcodes cleanly to UTF-8 when `i18n.commitEncoding` is unset.
#[test]
fn csn04_tc2333_rebase_i18n_encoding_preservation_and_conflict_continue() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("f.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Create feature branch with an ISO-8859-1 encoded commit.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], p),
        "switch topic",
    );
    fs::write(p.join("f.txt"), "topic-change\n").expect("write topic");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add topic");
    let iso_msg = p.join("iso-msg.txt");
    fs::write(&iso_msg, b"caf\xe9 topic change\n").expect("write iso-msg");
    assert_cli_success(
        &run_libra_command(
            &[
                "-c",
                "i18n.commitEncoding=ISO-8859-1",
                "commit",
                "--no-verify",
                "-F",
                iso_msg.to_str().expect("utf8"),
            ],
            p,
        ),
        "commit ISO-8859-1 on topic",
    );
    fs::remove_file(&iso_msg).expect("remove temp msg file");

    // Advance `main` with a non-conflicting file first for clean rebase.
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("other.txt"), "main-only\n").expect("write other");
    assert_cli_success(&run_libra_command(&["add", "other.txt"], p), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main clean", "--no-verify"], p),
        "commit main clean",
    );

    // 1. Clean rebase with `i18n.commitEncoding=ISO-8859-1`: keeps `encoding ISO-8859-1` + raw byte 0xE9.
    assert_cli_success(
        &run_libra_command(&["switch", "topic"], p),
        "switch back topic",
    );
    assert_cli_success(
        &run_libra_command(
            &["-c", "i18n.commitEncoding=ISO-8859-1", "rebase", "main"],
            p,
        ),
        "clean rebase preserving ISO-8859-1",
    );
    let cat_iso = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&cat_iso, "cat-file -p HEAD after ISO rebase");
    assert!(
        cat_iso
            .stdout
            .windows(b"\nencoding ISO-8859-1\n".len())
            .any(|w| w == b"\nencoding ISO-8859-1\n"),
        "rebased commit must preserve encoding ISO-8859-1:\n{}",
        String::from_utf8_lossy(&cat_iso.stdout)
    );
    assert!(
        cat_iso
            .stdout
            .windows(b"caf\xe9 topic change".len())
            .any(|w| w == b"caf\xe9 topic change"),
        "rebased commit must preserve raw ISO-8859-1 bytes"
    );

    // 2. Conflict on `f.txt` + `rebase --continue` under default UTF-8 transcodes cleanly to UTF-8.
    assert_cli_success(
        &run_libra_command(&["switch", "main"], p),
        "switch main for conflict",
    );
    fs::write(p.join("f.txt"), "main-conflict\n").expect("write main conflict");
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], p),
        "add main conflict",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main conflict", "--no-verify"], p),
        "commit main conflict",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "topic"], p),
        "switch topic for conflict",
    );
    let conflict = run_libra_command(&["rebase", "main"], p);
    assert!(
        !conflict.status.success(),
        "expected rebase conflict on f.txt"
    );
    fs::write(p.join("f.txt"), "resolved\n").expect("resolve f.txt");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "stage resolved");
    let cont = run_libra_command_with_env(&["rebase", "--continue"], p, &[("GIT_EDITOR", "true")]);
    assert_cli_success(&cont, "rebase --continue under default UTF-8");

    let cat_utf8 = run_libra_command(&["cat-file", "-p", "HEAD"], p);
    assert_cli_success(&cat_utf8, "cat-file -p HEAD after UTF-8 rebase --continue");
    let utf8_text = String::from_utf8(cat_utf8.stdout).expect("UTF-8 commit after rebase");
    assert!(
        !utf8_text.contains("\nencoding "),
        "UTF-8 rebased commit must omit redundant encoding header:\n{utf8_text}"
    );
    assert!(
        utf8_text.contains("caf\u{00e9} topic change"),
        "UTF-8 rebased commit must decode ISO-8859-1 subject cleanly:\n{utf8_text}"
    );
}
