//! Tests reset command modes (soft/mixed/hard) and resulting state changes.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

#[cfg(unix)]
use libra::utils::error::StableErrorCode;
use libra::{
    command::{
        branch::{self, BranchArgs},
        remove::{self, RemoveArgs},
        reset::{self, ResetArgs},
        status::{changes_to_be_committed, changes_to_be_staged},
    },
    internal::{
        branch::{Branch as InternalBranch, TRACES_BRANCH},
        config::ConfigKv,
    },
    utils::test::setup_with_new_libra_in,
};

use super::*;

async fn setup_reset_user_identity() {
    ConfigKv::set("user.name", "Test User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "test@example.com", false)
        .await
        .unwrap();
}

#[test]
fn test_reset_cli_outside_repository_returns_fatal_128() {
    let temp = tempdir().unwrap();
    let output = run_libra_command(&["reset", "HEAD"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_reset_unborn_head_returns_repo_state_error() {
    fn copy_dir_recursive(from: &std::path::Path, to: &std::path::Path) {
        fs::create_dir_all(to).expect("failed to create destination directory");
        for entry in fs::read_dir(from).expect("failed to read source directory") {
            let entry = entry.expect("failed to read source entry");
            let source_path = entry.path();
            let destination_path = to.join(entry.file_name());
            if entry
                .file_type()
                .expect("failed to read source file type")
                .is_dir()
            {
                copy_dir_recursive(&source_path, &destination_path);
            } else {
                fs::copy(&source_path, &destination_path)
                    .expect("failed to copy object into unborn repository");
            }
        }
    }

    let source_repo = create_committed_repo_via_cli();
    let source_head = run_libra_command(&["show-ref", "--heads", "main"], source_repo.path());
    assert_cli_success(&source_head, "show-ref --heads main");
    let commit_hash = String::from_utf8_lossy(&source_head.stdout)
        .split_whitespace()
        .next()
        .expect("show-ref should return the main commit hash")
        .to_string();

    let target_repo = tempdir().unwrap();
    init_repo_via_cli(target_repo.path());
    copy_dir_recursive(
        &source_repo.path().join(".libra/objects"),
        &target_repo.path().join(".libra/objects"),
    );

    let output = run_libra_command(&["reset", "--hard", &commit_hash], target_repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        stderr.contains("HEAD is unborn"),
        "expected unborn HEAD message, got: {stderr}"
    );
}

#[test]
fn test_reset_json_output_reports_target_commit() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nsecond\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );
    let commit_output = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert!(
        commit_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_output.stderr)
    );

    let output = run_libra_command(&["--json", "reset", "--hard", "HEAD~1"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reset");
    assert_eq!(json["data"]["mode"], "hard");
    assert_eq!(json["data"]["subject"], "base");
    assert_eq!(json["data"]["files_restored"], 1);
}

#[test]
fn test_reset_json_hard_head_clean_repo_reports_zero_restores() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "reset", "--hard", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["mode"], "hard");
    assert_eq!(json["data"]["files_restored"], 0);
}

#[test]
fn test_reset_json_hard_head_reports_actual_restored_files() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();

    let output = run_libra_command(&["--json", "reset", "--hard", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["mode"], "hard");
    assert_eq!(json["data"]["files_restored"], 1);
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

#[test]
fn test_reset_onto_locked_branch_rejects_intent() {
    // Libra refuses to `reset` onto its managed AI branches
    // (`intent`, `traces`, `agent-traces`) — see
    // crates/libra-core/src/internal/branch.rs::is_ai_managed_revision and
    // the early guard in src/command/reset.rs::run_reset. Locked-target
    // rejection maps to CliInvalidTarget (LBR-CLI-003, exit 129); no
    // integration test exercised it before this patch, so a regression that
    // removed the guard could have shipped silently.
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["reset", "intent"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("intent"),
        "expected the locked branch name in the message, got: {stderr}"
    );
}

/// opencode.md OC-Phase 3 acceptance criterion 5 requires that
/// `reset` refuse to land user work on `traces`, the same way
/// the existing `intent` guard does. Functionally
/// `is_locked_revision` already covers both branches, but missing
/// integration coverage means a regression that pulled
/// `TRACES_BRANCH` out of `is_locked_branch` would ship
/// silently. This test pins the contract end-to-end.
#[test]
fn test_reset_onto_locked_branch_rejects_traces() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["reset", "traces"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("traces"),
        "expected the traces branch name in the message, got: {stderr}"
    );
}

/// Revision suffixes (`traces~1`, `traces^`) must also
/// be refused. `is_locked_revision` strips revision modifiers
/// before checking the locked list; without this regression a
/// user-typed `reset traces~2` would escape the guard.
#[test]
fn test_reset_onto_locked_branch_rejects_traces_suffix() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["reset", "traces~1"], repo.path());
    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_refuses_ai_managed_current_branch() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        Head::update_result(Head::Branch(TRACES_BRANCH.to_string()), None)
            .await
            .expect("point HEAD at traces");
    }

    let output = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        stderr.contains("refusing to reset locked current branch 'traces'"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_reset_json_pathspec_omits_previous_commit() {
    // Pathspec resets do not move HEAD, so the JSON schema documented in
    // docs/commands/reset.md (line 130: "previous_commit is null for
    // pathspec-only resets") must emit `null`. Code historically captured
    // current HEAD into this field even for pathspec resets, contradicting
    // the user contract; this test pins the documented behavior.
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let output = run_libra_command(
        &["--json", "reset", "HEAD", "--", "tracked.txt"],
        repo.path(),
    );
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "reset");
    assert_eq!(json["data"]["mode"], "mixed");
    assert!(
        json["data"]["previous_commit"].is_null(),
        "pathspec resets must emit previous_commit=null, got: {}",
        json["data"]["previous_commit"]
    );
    assert_eq!(json["data"]["files_unstaged"], 1);
    assert_eq!(json["data"]["files_restored"], 0);
    let pathspecs = json["data"]["pathspecs"]
        .as_array()
        .expect("pathspecs should be an array");
    assert_eq!(pathspecs.len(), 1);
    assert_eq!(pathspecs[0], "tracked.txt");
}

#[test]
fn reset_bare_pathspec_unstages_file_like_git() {
    // Given: a tracked file is modified and staged.
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n").unwrap();
    let add_output = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert_cli_success(&add_output, "stage tracked.txt");

    // When: reset receives the file as a bare positional, matching `git reset <path>`.
    let output = run_libra_command(&["reset", "tracked.txt"], repo.path());

    // Then: the file is unstaged but the worktree modification remains.
    assert_cli_success(&output, "reset tracked.txt");
    let status = run_libra_command(&["status", "--short"], repo.path());
    assert_cli_success(&status, "status --short");
    assert_eq!(String::from_utf8_lossy(&status.stdout), " M tracked.txt\n");
}

#[test]
fn reset_double_dash_pathspec_unstages_file_named_like_revision() {
    // Given: a tracked file is literally named HEAD and has staged content.
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("HEAD"), "head file\n").unwrap();
    let add = run_libra_command(&["add", "HEAD"], repo.path());
    assert_cli_success(&add, "add HEAD file");
    let commit = run_libra_command(
        &["commit", "-m", "add head file", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit HEAD file");
    fs::write(repo.path().join("HEAD"), "head file\nupdated\n").unwrap();
    let add = run_libra_command(&["add", "HEAD"], repo.path());
    assert_cli_success(&add, "stage HEAD file update");

    // When: `--` explicitly marks the following token as a pathspec.
    let output = run_libra_command(&["reset", "--", "HEAD"], repo.path());

    // Then: the revision-like filename is treated as a path and unstaged.
    assert_cli_success(&output, "reset -- HEAD");
    let status = run_libra_command(&["status", "--short"], repo.path());
    assert_cli_success(&status, "status --short");
    assert_eq!(String::from_utf8_lossy(&status.stdout), " M HEAD\n");
}

#[test]
fn reset_double_dash_preserves_dash_prefixed_pathspecs() {
    // Given: tracked files have names that would otherwise parse as flags.
    let repo = create_committed_repo_via_cli();
    for name in ["-h", "--help"] {
        fs::write(repo.path().join(name), format!("{name}\n")).unwrap();
        let add = run_libra_command(&["add", "--", name], repo.path());
        assert_cli_success(&add, "add dash-prefixed file");
    }
    let commit = run_libra_command(
        &["commit", "-m", "add dash-prefixed files", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit dash-prefixed files");

    for name in ["-h", "--help"] {
        fs::write(repo.path().join(name), format!("{name}\nupdated\n")).unwrap();
        let add = run_libra_command(&["add", "--", name], repo.path());
        assert_cli_success(&add, "stage dash-prefixed file update");

        // When: `--` marks the dash-prefixed token as a pathspec.
        let output = run_libra_command(&["reset", "--", name], repo.path());

        // Then: reset treats the token as a filename instead of a reset/help flag.
        assert_cli_success(&output, "reset dash-prefixed pathspec");
        let status = run_libra_command(&["status", "--short"], repo.path());
        assert_cli_success(&status, "status --short");
        let stdout = String::from_utf8_lossy(&status.stdout);
        assert!(
            stdout.contains(&format!(" M {name}\n")),
            "expected {name} to be unstaged, got: {stdout}",
        );
    }
}

#[test]
fn reset_bare_revision_path_ambiguity_errors_like_git() {
    // Given: a token names both a branch and a tracked path.
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("feature"), "branch/path collision\n").unwrap();
    let add = run_libra_command(&["add", "feature"], repo.path());
    assert_cli_success(&add, "add feature file");
    let commit = run_libra_command(
        &["commit", "-m", "add feature file", "--no-verify"],
        repo.path(),
    );
    assert_cli_success(&commit, "commit feature file");
    let branch = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&branch, "create feature branch");
    fs::write(
        repo.path().join("feature"),
        "branch/path collision\nupdated\n",
    )
    .unwrap();
    let add = run_libra_command(&["add", "feature"], repo.path());
    assert_cli_success(&add, "stage feature file update");

    // When: reset receives the ambiguous token without `--`.
    let output = run_libra_command(&["reset", "feature"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    // Then: it refuses to guess between revision and pathspec.
    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        stderr.contains("ambiguous argument 'feature': both revision and filename"),
        "unexpected stderr: {stderr}"
    );
    let status = run_libra_command(&["status", "--short"], repo.path());
    assert_cli_success(&status, "status --short");
    assert_eq!(String::from_utf8_lossy(&status.stdout), "M  feature\n");
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_corrupt_head_reference_returns_repo_corrupt() {
    let repo = create_committed_repo_via_cli();
    let target_commit = {
        let _guard = ChangeDirGuard::new(repo.path());
        // Migrated from lossy `InternalBranch::find_branch` per docs/development/commands/branch.md —
        // storage errors no longer collapse into "main branch should exist".
        InternalBranch::find_branch_result("main", None)
            .await
            .expect("failed to query main branch")
            .expect("main branch should exist")
            .commit
            .to_string()
    };
    {
        let _guard = ChangeDirGuard::new(repo.path());
        InternalBranch::update_branch("main", "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["reset", &target_commit], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("stored HEAD reference is corrupt"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("stored branch reference 'main' is corrupt"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !stderr.contains("HEAD is unborn"),
        "reset should not misreport corrupt HEAD as unborn: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_corrupt_target_branch_returns_repo_corrupt() {
    // Use a separate non-AI branch as the target. Libra refuses to `reset`
    // onto AI-managed branches (`intent`, `traces`, `agent-traces`) — see
    // `crates/libra-core/src/internal/branch.rs::is_ai_managed_revision` and
    // the early check in `src/command/reset.rs::run_reset`. Creating a
    // `feature-corrupt-target` branch and corrupting that branch's commit lets
    // `reset` reach the `CommitBaseError::CorruptReference` →
    // `ResetError::RevisionCorrupt` mapping without touching `main`.
    const TARGET_BRANCH: &str = "feature-corrupt-target";

    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        // Seed the branch with the current main tip so reset would
        // otherwise be a no-op happy path, then corrupt it.
        InternalBranch::update_branch(TARGET_BRANCH, "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["reset", TARGET_BRANCH], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    let resolve_msg = format!("failed to resolve branch '{TARGET_BRANCH}'");
    let corrupt_msg = format!("stored branch reference '{TARGET_BRANCH}' is corrupt");
    assert!(stderr.contains(&resolve_msg), "unexpected stderr: {stderr}");
    assert!(stderr.contains(&corrupt_msg), "unexpected stderr: {stderr}");
    assert!(
        !stderr.contains("invalid reference"),
        "reset should not misclassify corrupt branch storage as invalid target: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_pathspec_surfaces_subtree_corruption_as_repo_corrupt() {
    let repo = create_committed_repo_via_cli();
    fs::create_dir_all(repo.path().join("dir")).unwrap();
    fs::write(repo.path().join("dir").join("nested.txt"), "nested\n").unwrap();

    let add = run_libra_command(&["add", "dir/nested.txt"], repo.path());
    assert_cli_success(&add, "add dir/nested.txt");

    let commit = run_libra_command(&["commit", "-m", "nested", "--no-verify"], repo.path());
    assert_cli_success(&commit, "commit nested");

    {
        let _guard = ChangeDirGuard::new(repo.path());
        // Migrated from lossy `InternalBranch::find_branch` per docs/development/commands/branch.md.
        let head = InternalBranch::find_branch_result("main", None)
            .await
            .expect("failed to query main branch")
            .expect("main branch should exist")
            .commit;
        let commit: Commit = load_object(&head).expect("load HEAD commit");
        let tree: Tree = load_object(&commit.tree_id).expect("load root tree");
        let dir_item = tree
            .tree_items
            .iter()
            .find(|item| item.name == "dir")
            .expect("expected dir subtree");
        let dir_hash = dir_item.id.to_string();
        let object_path = repo
            .path()
            .join(".libra")
            .join("objects")
            .join(&dir_hash[..2])
            .join(&dir_hash[2..]);
        fs::write(object_path, b"corrupt subtree").unwrap();
    }

    let output = run_libra_command(&["reset", "HEAD", "--", "dir/nested.txt"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to load tree"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_reset_hard_io_failure_rolls_back_index_and_keeps_head() {
    if skip_permission_denied_test_if_root(
        "test_reset_hard_io_failure_rolls_back_index_and_keeps_head",
    ) {
        return;
    }

    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());
    setup_with_new_libra_in(temp_path.path()).await;
    setup_reset_user_identity().await;

    fs::write("base.txt", "base\n").unwrap();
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
        message: Some("base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
        message: Some("add tracked".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    let head_before = Head::current_commit().await.unwrap();
    let original_mode = fs::metadata(temp_path.path()).unwrap().permissions().mode();
    fs::set_permissions(temp_path.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

    let result = reset::execute_safe(
        ResetArgs {
            target: Some("HEAD~1".to_string()),
            soft: false,
            mixed: false,
            hard: true,
            merge: false,
            keep: false,
            pathspecs: vec![],
            pathspec_separator: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            refresh: false,
            no_refresh: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
            recover: false,
            list: false,
            confirm: None,
            intent_to_add: false,
            unified: None,
            inter_hunk_context: None,
            recurse_submodules: false,
            no_recurse_submodules: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await;

    fs::set_permissions(
        temp_path.path(),
        std::fs::Permissions::from_mode(original_mode),
    )
    .unwrap();

    let error = result.expect_err("hard reset should fail when tracked file removal is denied");
    assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
    assert_eq!(Head::current_commit().await.unwrap(), head_before);
    assert!(temp_path.path().join("tracked.txt").exists());
    assert!(
        changes_to_be_committed().await.is_empty(),
        "failed hard reset should restore the index to match HEAD"
    );
    assert!(
        changes_to_be_staged().unwrap().modified.is_empty()
            && changes_to_be_staged().unwrap().deleted.is_empty()
            && changes_to_be_staged().unwrap().new.is_empty(),
        "failed hard reset should restore the working tree to match HEAD"
    );
}

/// Setup a standard test repository with 4 commits and branches
async fn setup_standard_repo(
    temp_path: &std::path::Path,
) -> (ObjectHash, ObjectHash, ObjectHash, ObjectHash) {
    test::setup_with_new_libra_in(temp_path).await;

    fs::write("1.txt", "content 1").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["1.txt".to_string()],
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
        message: Some("commit 1: add 1.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit1 = Head::current_commit().await.unwrap();
    branch::execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("1".to_string()),
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: false,
        all: false,
        contains: vec![],
        no_contains: vec![],
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        column: None,
        verbose: 0,
        ..Default::default()
    })
    .await;

    fs::write("2.txt", "content 2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["2.txt".to_string()],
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
        message: Some("commit 2: add 2.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit2 = Head::current_commit().await.unwrap();
    branch::execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("2".to_string()),
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: false,
        all: false,
        contains: vec![],
        no_contains: vec![],
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        column: None,
        verbose: 0,
        ..Default::default()
    })
    .await;

    fs::write("3.txt", "content 3").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["3.txt".to_string()],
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
        message: Some("commit 3: add 3.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit3 = Head::current_commit().await.unwrap();
    branch::execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("3".to_string()),
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: false,
        all: false,
        contains: vec![],
        no_contains: vec![],
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        column: None,
        verbose: 0,
        ..Default::default()
    })
    .await;

    fs::write("4.txt", "content 4").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["4.txt".to_string()],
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
        message: Some("commit 4: add 4.txt".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let commit4 = Head::current_commit().await.unwrap();
    branch::execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("4".to_string()),
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: false,
        rename: vec![],
        copy: vec![],
        copy_force: vec![],
        remotes: false,
        all: false,
        contains: vec![],
        no_contains: vec![],
        points_at: None,
        merged: None,
        no_merged: None,
        sort: None,
        ignore_case: false,
        column: None,
        verbose: 0,
        ..Default::default()
    })
    .await;

    (commit1, commit2, commit3, commit4)
}

/// Setup the standard test state: modify files and stage some changes
async fn setup_test_state() {
    fs::write("3.txt", "content 3\nnew line").unwrap();
    fs::write("4.txt", "content 4\nnew line").unwrap();

    fs::write("5.txt", "new line").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["3.txt".to_string()],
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
}

#[tokio::test]
#[serial(cwd)]
/// Tests soft reset: only moves HEAD pointer, preserves index and working directory
async fn test_reset_soft() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());

    let (commit1, _, _, _) = setup_standard_repo(temp_path.path()).await;
    setup_test_state().await;

    // Perform soft reset to commit 1
    reset::execute(ResetArgs {
        target: Some("1".to_string()), // Reset to branch 1
        soft: true,
        mixed: false,
        hard: false,
        merge: false,
        keep: false,
        pathspecs: vec![],
        pathspec_separator: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        refresh: false,
        no_refresh: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
        recover: false,
        list: false,
        confirm: None,
        intent_to_add: false,
        unified: None,
        inter_hunk_context: None,
        recurse_submodules: false,
        no_recurse_submodules: false,
    })
    .await;

    // Verify HEAD moved to commit 1
    let current_commit = Head::current_commit().await.unwrap();
    assert_eq!(current_commit, commit1);

    // Verify all files still exist in working directory
    assert!(fs::metadata("1.txt").is_ok());
    assert!(fs::metadata("2.txt").is_ok());
    assert!(fs::metadata("3.txt").is_ok());
    assert!(fs::metadata("4.txt").is_ok());
    assert!(fs::metadata("5.txt").is_ok());

    // Verify file contents are preserved (including modifications)
    assert_eq!(fs::read_to_string("3.txt").unwrap(), "content 3\nnew line");
    assert_eq!(fs::read_to_string("4.txt").unwrap(), "content 4\nnew line");
    assert_eq!(fs::read_to_string("5.txt").unwrap(), "new line");

    // Verify index still has staged changes (3.txt should be staged)
    let staged = libra::command::status::changes_to_be_committed().await;
    assert!(
        !staged.is_empty(),
        "Staged changes should be preserved in soft reset"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests mixed reset: moves HEAD and resets index, preserves working directory
async fn test_reset_mixed() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());

    let (commit1, _, _, _) = setup_standard_repo(temp_path.path()).await;
    setup_test_state().await;

    // Perform mixed reset (default) to commit 1
    reset::execute(ResetArgs {
        target: Some("1".to_string()), // Reset to branch 1
        soft: false,
        mixed: false, // false means default (mixed)
        hard: false,
        merge: false,
        keep: false,
        pathspecs: vec![],
        pathspec_separator: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        refresh: false,
        no_refresh: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
        recover: false,
        list: false,
        confirm: None,
        intent_to_add: false,
        unified: None,
        inter_hunk_context: None,
        recurse_submodules: false,
        no_recurse_submodules: false,
    })
    .await;

    // Verify HEAD moved to commit 1
    let current_commit = Head::current_commit().await.unwrap();
    assert_eq!(current_commit, commit1);

    // Verify all files still exist in working directory
    assert!(fs::metadata("1.txt").is_ok());
    assert!(fs::metadata("2.txt").is_ok());
    assert!(fs::metadata("3.txt").is_ok());
    assert!(fs::metadata("4.txt").is_ok());
    assert!(fs::metadata("5.txt").is_ok());

    // Verify file contents are preserved (including modifications)
    assert_eq!(fs::read_to_string("3.txt").unwrap(), "content 3\nnew line");
    assert_eq!(fs::read_to_string("4.txt").unwrap(), "content 4\nnew line");
    assert_eq!(fs::read_to_string("5.txt").unwrap(), "new line");

    // Verify index was reset (no staged changes)
    let staged = libra::command::status::changes_to_be_committed().await;
    assert!(staged.is_empty(), "Index should be reset in mixed reset");

    // Verify unstaged changes exist (2.txt, 3.txt, 4.txt should be untracked/modified)
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        !unstaged.new.is_empty() || !unstaged.modified.is_empty(),
        "Should have unstaged changes after mixed reset"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests hard reset: moves HEAD, resets index and working directory
async fn test_reset_hard() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());

    let (commit1, _, _, _) = setup_standard_repo(temp_path.path()).await;
    setup_test_state().await;

    // Perform hard reset to commit 1
    reset::execute(ResetArgs {
        target: Some("1".to_string()), // Reset to branch 1
        soft: false,
        mixed: false,
        hard: true,
        merge: false,
        keep: false,
        pathspecs: vec![],
        pathspec_separator: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        refresh: false,
        no_refresh: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
        recover: false,
        list: false,
        confirm: None,
        intent_to_add: false,
        unified: None,
        inter_hunk_context: None,
        recurse_submodules: false,
        no_recurse_submodules: false,
    })
    .await;

    // Verify HEAD moved to commit 1
    let current_commit = Head::current_commit().await.unwrap();
    assert_eq!(current_commit, commit1);

    // Verify working directory was reset - only 1.txt should exist from commit 1
    assert!(fs::metadata("1.txt").is_ok());
    assert!(
        fs::metadata("2.txt").is_err(),
        "2.txt should be removed by hard reset"
    );
    assert!(
        fs::metadata("3.txt").is_err(),
        "3.txt should be removed by hard reset"
    );
    assert!(
        fs::metadata("4.txt").is_err(),
        "4.txt should be removed by hard reset"
    );

    // Untracked files should remain
    assert!(
        fs::metadata("5.txt").is_ok(),
        "Untracked files should remain after hard reset"
    );

    // Verify file content was restored to commit 1 state
    assert_eq!(fs::read_to_string("1.txt").unwrap(), "content 1");
    assert_eq!(fs::read_to_string("5.txt").unwrap(), "new line");

    // Verify index was reset
    let staged = libra::command::status::changes_to_be_committed().await;
    assert!(staged.is_empty(), "Index should be reset in hard reset");

    // Verify only untracked files remain
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        !unstaged.new.is_empty(),
        "Should have untracked files (5.txt)"
    );
    assert!(
        unstaged.modified.is_empty(),
        "Should have no modified files"
    );
    assert!(unstaged.deleted.is_empty(), "Should have no deleted files");
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_mixed_same_target_resets_index_without_moving_head() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());
    setup_with_new_libra_in(temp_path.path()).await;
    setup_reset_user_identity().await;

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
        message: Some("base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;
    let head_before = Head::current_commit().await.unwrap();

    fs::write("tracked.txt", "tracked\nstaged\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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

    reset::execute_safe(
        ResetArgs {
            target: Some("HEAD".to_string()),
            soft: false,
            mixed: true,
            hard: false,
            merge: false,
            keep: false,
            pathspecs: vec![],
            pathspec_separator: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            refresh: false,
            no_refresh: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
            recover: false,
            list: false,
            confirm: None,
            intent_to_add: false,
            unified: None,
            inter_hunk_context: None,
            recurse_submodules: false,
            no_recurse_submodules: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("mixed reset to HEAD should succeed");

    assert_eq!(Head::current_commit().await.unwrap(), head_before);
    assert!(
        changes_to_be_committed().await.is_empty(),
        "mixed reset to HEAD should unstage tracked changes"
    );
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        unstaged
            .modified
            .iter()
            .any(|path| path.file_name().and_then(|name| name.to_str()) == Some("tracked.txt")),
        "tracked.txt should remain modified in the worktree after mixed reset"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_hard_same_target_restores_worktree_and_removes_staged_additions() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());
    setup_with_new_libra_in(temp_path.path()).await;
    setup_reset_user_identity().await;

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
        message: Some("base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write("tracked.txt", "tracked\nmodified\n").unwrap();
    fs::write("new.txt", "new\n").unwrap();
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

    reset::execute_safe(
        ResetArgs {
            target: Some("HEAD".to_string()),
            soft: false,
            mixed: false,
            hard: true,
            merge: false,
            keep: false,
            pathspecs: vec![],
            pathspec_separator: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            refresh: false,
            no_refresh: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
            recover: false,
            list: false,
            confirm: None,
            intent_to_add: false,
            unified: None,
            inter_hunk_context: None,
            recurse_submodules: false,
            no_recurse_submodules: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("hard reset to HEAD should succeed");

    assert_eq!(fs::read_to_string("tracked.txt").unwrap(), "tracked\n");
    assert!(
        fs::metadata("new.txt").is_err(),
        "hard reset to HEAD should remove staged additions not present in the target tree"
    );
    assert!(
        changes_to_be_committed().await.is_empty(),
        "hard reset to HEAD should clear staged changes"
    );
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        unstaged.modified.is_empty(),
        "tracked changes should be restored"
    );
    assert!(
        unstaged.deleted.is_empty(),
        "tracked deletions should be cleared"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_reset_hard_removes_paths_tracked_only_by_head_tree() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());
    setup_with_new_libra_in(temp_path.path()).await;
    setup_reset_user_identity().await;

    fs::write("base.txt", "base\n").unwrap();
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
        message: Some("base".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    fs::write("tracked.txt", "tracked\n").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["tracked.txt".to_string()],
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
        message: Some("add tracked".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    remove::execute(RemoveArgs {
        pathspec: vec!["tracked.txt".to_string()],
        cached: true,
        recursive: false,
        force: false,
        dry_run: false,
        ignore_unmatch: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        sparse: false,
    })
    .await;
    fs::write("tracked.txt", "tracked\nstill here\n").unwrap();

    reset::execute_safe(
        ResetArgs {
            target: Some("HEAD~1".to_string()),
            soft: false,
            mixed: false,
            hard: true,
            merge: false,
            keep: false,
            pathspecs: vec![],
            pathspec_separator: false,
            pathspec_from_file: None,
            pathspec_file_nul: false,
            refresh: false,
            no_refresh: false,
            patch: false,
            auto_advance: false,
            no_auto_advance: false,
            recover: false,
            list: false,
            confirm: None,
            intent_to_add: false,
            unified: None,
            inter_hunk_context: None,
            recurse_submodules: false,
            no_recurse_submodules: false,
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect("hard reset should remove files tracked by HEAD even when absent from the index");

    assert!(
        fs::metadata("tracked.txt").is_err(),
        "hard reset should remove tracked.txt because the target commit does not contain it"
    );
    assert!(
        changes_to_be_committed().await.is_empty(),
        "hard reset should clear staged deletions"
    );
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        unstaged.deleted.is_empty(),
        "hard reset should not leave tracked.txt as a deleted path"
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests reset with HEAD~ syntax
async fn test_reset_with_head_reference() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());

    let (_, _, _, _) = setup_standard_repo(temp_path.path()).await;
    let second_commit = Head::current_commit().await.unwrap();

    // Reset using HEAD~ syntax
    reset::execute(ResetArgs {
        target: Some("HEAD~1".to_string()),
        soft: false,
        mixed: true,
        hard: false,
        merge: false,
        keep: false,
        pathspecs: vec![],
        pathspec_separator: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        refresh: false,
        no_refresh: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
        recover: false,
        list: false,
        confirm: None,
        intent_to_add: false,
        unified: None,
        inter_hunk_context: None,
        recurse_submodules: false,
        no_recurse_submodules: false,
    })
    .await;

    // Verify HEAD moved back one commit
    let current_commit = Head::current_commit().await.unwrap();
    assert_ne!(current_commit, second_commit);

    // Verify working directory still has files
    assert!(fs::metadata("1.txt").is_ok());
    assert!(fs::metadata("4.txt").is_ok());

    // Verify index was reset (4.txt should be untracked)
    let unstaged = changes_to_be_staged().unwrap();
    assert!(
        unstaged
            .new
            .iter()
            .any(|path| path.file_name().unwrap() == "4.txt")
    );
}

#[tokio::test]
#[serial(cwd)]
/// Tests reset on a branch (should move branch pointer, not create detached HEAD)
async fn test_reset_on_branch() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());

    let (commit1, _, _, _) = setup_standard_repo(temp_path.path()).await;

    // Verify we're on a branch before reset
    let head_before = Head::current().await;
    match head_before {
        Head::Branch(branch_name) => {
            assert_eq!(branch_name, "main"); // Default branch name

            // Perform reset
            reset::execute(ResetArgs {
                target: Some(commit1.to_string()),
                soft: true,
                mixed: false,
                hard: false,
                merge: false,
                keep: false,
                pathspecs: vec![],
                pathspec_separator: false,
                pathspec_from_file: None,
                pathspec_file_nul: false,
                refresh: false,
                no_refresh: false,
                patch: false,
                auto_advance: false,
                no_auto_advance: false,
                recover: false,
                list: false,
                confirm: None,
                intent_to_add: false,
                unified: None,
                inter_hunk_context: None,
                recurse_submodules: false,
                no_recurse_submodules: false,
            })
            .await;

            // Verify we're still on the same branch after reset
            let head_after = Head::current().await;
            match head_after {
                Head::Branch(branch_name_after) => {
                    assert_eq!(branch_name_after, branch_name);
                }
                Head::Detached(_) => {
                    panic!("Reset should not create detached HEAD when on a branch");
                }
            }

            // Verify the branch pointer moved
            let current_commit = Head::current_commit().await.unwrap();
            assert_eq!(current_commit, commit1);
        }
        Head::Detached(_) => {
            panic!("Should be on a branch initially");
        }
    }
}

#[tokio::test]
#[serial(cwd)]
/// Tests reset --hard skips and preserves ignored directories and their contents
async fn test_reset_hard_skips_ignored_directories() {
    let temp_path = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp_path.path());
    setup_with_new_libra_in(temp_path.path()).await;
    setup_reset_user_identity().await;

    fs::write("file1.txt", "initial content\n").unwrap();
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
        message: Some("first commit".to_string()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    })
    .await;

    // Create .libraignore ignoring a directory
    fs::write(".libraignore", "ignored_dir/\n").unwrap();

    // Create the ignored directory and a file in it
    let ignored_dir = temp_path.path().join("ignored_dir");
    fs::create_dir_all(&ignored_dir).unwrap();
    let ignored_file = ignored_dir.join("file2.txt");
    fs::write(&ignored_file, "ignored file content\n").unwrap();

    // Modify the tracked file
    fs::write("file1.txt", "modified content\n").unwrap();

    // Perform hard reset
    reset::execute(ResetArgs {
        target: Some("HEAD".to_string()),
        soft: false,
        mixed: false,
        hard: true,
        merge: false,
        keep: false,
        pathspecs: vec![],
        pathspec_separator: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        refresh: false,
        no_refresh: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
        recover: false,
        list: false,
        confirm: None,
        intent_to_add: false,
        unified: None,
        inter_hunk_context: None,
        recurse_submodules: false,
        no_recurse_submodules: false,
    })
    .await;

    // Verify tracked file is restored
    assert_eq!(
        fs::read_to_string("file1.txt").unwrap(),
        "initial content\n"
    );

    // Verify ignored directory and file are preserved and not deleted
    assert!(ignored_dir.exists());
    assert!(ignored_file.exists());
    assert_eq!(
        fs::read_to_string(&ignored_file).unwrap(),
        "ignored file content\n"
    );
}

// ---------------------------------------------------------------------------
// `--pathspec-from-file` / `--pathspec-file-nul` / `--no-refresh` (Git-compat
// bulk pathspec input). These exercise the black-box CLI surface end to end.
// ---------------------------------------------------------------------------

/// Build a committed repo, then create and stage `a.txt` and `b.txt` (neither
/// present in HEAD), so a pathspec reset can selectively unstage them.
fn repo_with_two_staged_files() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("a.txt"), "a\n").unwrap();
    fs::write(repo.path().join("b.txt"), "b\n").unwrap();
    let out = run_libra_command(&["add", "a.txt", "b.txt"], repo.path());
    assert_cli_success(&out, "failed to stage a.txt/b.txt");
    repo
}

#[test]
fn reset_pathspec_from_file_resets_listed_paths() {
    let repo = repo_with_two_staged_files();
    fs::write(repo.path().join("paths.txt"), "a.txt\n").unwrap();
    let out = run_libra_command(
        &["--json", "reset", "--pathspec-from-file=paths.txt"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["mode"], "mixed");
    let pathspecs = json["data"]["pathspecs"]
        .as_array()
        .expect("pathspecs array");
    assert_eq!(pathspecs.len(), 1, "only the listed path is unstaged");
    assert_eq!(pathspecs[0], "a.txt");
    assert_eq!(json["data"]["files_unstaged"], 1);
    // Pathspec resets never move HEAD, so the schema promises a null previous.
    assert!(json["data"]["previous_commit"].is_null());
}

#[test]
fn reset_pathspec_from_file_missing_path_exits_zero_noop() {
    let repo = create_committed_repo_via_cli();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();
    let index_before = fs::read(repo.path().join(".libra/index")).unwrap();
    fs::write(repo.path().join("paths.txt"), "nonexistent.txt\n").unwrap();
    let out = run_libra_command(
        &["--json", "reset", "--pathspec-from-file=paths.txt"],
        repo.path(),
    );
    assert_cli_success(&out, "unmatched pathspec from file must exit 0 (GAW-02)");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["files_unstaged"], 0);
    assert_eq!(json["data"]["pathspecs"], serde_json::json!([]));
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim(),
        head_before
    );
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        index_before
    );
}

/// FIX-LTR-06: an existing but unreadable global config store degrades object
/// storage to local, and under `--json` that degrade warning must not reach
/// stderr as text ahead of the error envelope.
#[test]
fn reset_json_error_stays_single_document_when_global_store_is_unreadable() {
    let repo = create_committed_repo_via_cli();
    let global_db = repo
        .path()
        .join(".libra-test-home")
        .join(".libra")
        .join("config.db");
    fs::create_dir_all(global_db.parent().unwrap()).unwrap();
    fs::write(&global_db, b"not a sqlite database").unwrap();
    let out = run_libra_command(&["--json", "reset", "nonexistent-ref"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|error| {
        panic!(
            "stderr must be one JSON document ({error}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert_eq!(report["error_code"], "LBR-CLI-003");
}

#[test]
fn reset_pathspec_from_stdin_dash() {
    let repo = repo_with_two_staged_files();
    let out = run_libra_command_with_stdin(
        &["--json", "reset", "--pathspec-from-file=-"],
        repo.path(),
        "a.txt\n",
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("expected JSON stdout");
    assert_eq!(json["data"]["files_unstaged"], 1);
    assert_eq!(json["data"]["pathspecs"][0], "a.txt");
}

#[test]
fn reset_pathspec_file_nul_uses_nul_separator() {
    let repo = repo_with_two_staged_files();
    // NUL-separated, no trailing separator.
    fs::write(repo.path().join("paths.txt"), "a.txt\0b.txt").unwrap();
    let out = run_libra_command(
        &[
            "--json",
            "reset",
            "--pathspec-from-file=paths.txt",
            "--pathspec-file-nul",
        ],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["files_unstaged"], 2);
}

#[test]
fn reset_pathspec_file_newline_default() {
    let repo = repo_with_two_staged_files();
    // CRLF line endings and a blank line: `\r` stripped, empty item dropped.
    fs::write(repo.path().join("paths.txt"), "a.txt\r\nb.txt\n\n").unwrap();
    let out = run_libra_command(
        &["--json", "reset", "--pathspec-from-file=paths.txt"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["files_unstaged"], 2);
}

#[test]
fn reset_pathspec_from_file_large_set() {
    let repo = create_committed_repo_via_cli();
    // A representative bulk set proving streaming parse + batch processing
    // (the plan's 10k figure is a soft perf target, not a hard assertion).
    const N: usize = 1500;
    let mut listing = String::new();
    for i in 0..N {
        let name = format!("bulk_{i}.txt");
        fs::write(repo.path().join(&name), "x\n").unwrap();
        listing.push_str(&name);
        listing.push('\n');
    }
    let out = run_libra_command(&["add", "."], repo.path());
    assert_cli_success(&out, "failed to stage bulk files");
    // Write the listing AFTER staging so paths.txt itself stays untracked.
    fs::write(repo.path().join("paths.txt"), &listing).unwrap();
    let out = run_libra_command(
        &["--json", "reset", "--pathspec-from-file=paths.txt"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["files_unstaged"].as_u64(), Some(N as u64));
}

#[test]
fn reset_pathspec_from_file_invalid_utf8_path() {
    let repo = create_committed_repo_via_cli();
    // Raw invalid UTF-8 bytes as a single NUL-delimited pathspec.
    fs::write(repo.path().join("paths.bin"), [0xff, 0xfe, 0x00]).unwrap();
    let out = run_libra_command(
        &[
            "--json",
            "reset",
            "--pathspec-from-file=paths.bin",
            "--pathspec-file-nul",
        ],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("expected stderr JSON in --json mode");
    assert_eq!(report["error_code"], "LBR-CLI-002");
}

#[test]
fn reset_no_refresh_is_noop() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["--json", "reset", "--no-refresh", "HEAD"], repo.path());
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["mode"], "mixed");
}

#[test]
fn reset_json_with_quiet_still_emits_json() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["--json", "--quiet", "reset", "--hard", "HEAD"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json = parse_json_stdout(&out);
    assert_eq!(json["command"], "reset");
    assert_eq!(json["data"]["mode"], "hard");
}

#[test]
fn reset_pathspec_from_file_rejects_escape() {
    let repo = create_committed_repo_via_cli();
    fs::write(repo.path().join("paths.txt"), "../escape.txt\n").unwrap();
    let out = run_libra_command(
        &["--json", "reset", "--pathspec-from-file=paths.txt"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let report: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("expected stderr JSON in --json mode");
    assert_eq!(report["error_code"], "LBR-CLI-002");
    assert!(
        report["message"]
            .as_str()
            .unwrap_or_default()
            .contains("outside the repository"),
        "unexpected message: {}",
        report["message"]
    );
}

#[test]
fn test_reset_literal_pathspecs_global() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    std::fs::write(p.join("x.txt"), "x2\n").unwrap();
    std::fs::write(p.join(literal_name), "star2\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "stage",
    );
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "reset", "--", literal_name], p),
        "reset literal",
    );
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let names = String::from_utf8_lossy(&cached.stdout);
    assert!(names.contains("x.txt"), "x.txt still staged: {names}");
    assert!(
        !names.contains(literal_name),
        "{literal_name} was reset: {names}"
    );
}

/// FIX-AD-01: `reset -- <pathspec>` unstages every matching path through the
/// shared pathspec engine, so a glob covers `x.txt` as well as the literal
/// `*.txt` (Git parity).
#[test]
fn test_reset_pathspec_glob_unstages_all_matches() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    std::fs::write(p.join("notes.md"), "md\n").unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "--literal-pathspecs",
                "add",
                "x.txt",
                literal_name,
                "notes.md",
            ],
            p,
        ),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    std::fs::write(p.join("x.txt"), "x2\n").unwrap();
    std::fs::write(p.join(literal_name), "star2\n").unwrap();
    std::fs::write(p.join("notes.md"), "md2\n").unwrap();
    assert_cli_success(
        &run_libra_command(
            &[
                "--literal-pathspecs",
                "add",
                "x.txt",
                literal_name,
                "notes.md",
            ],
            p,
        ),
        "stage",
    );

    assert_cli_success(
        &run_libra_command(&["reset", "--", "*.txt"], p),
        "reset glob",
    );
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let names = String::from_utf8_lossy(&cached.stdout);
    assert!(
        !names.contains("x.txt"),
        "x.txt unstaged by the glob: {names}"
    );
    assert!(
        !names.contains(literal_name),
        "{literal_name} unstaged: {names}"
    );
    assert!(names.contains("notes.md"), "notes.md untouched: {names}");

    // `:(exclude)` pairs with the include spec — it must never form an
    // exclude-only set that unstages the whole index (FIX-AD-01 review P0-1).
    assert_cli_success(
        &run_libra_command(
            &[
                "--literal-pathspecs",
                "add",
                literal_name,
                "x.txt",
                "notes.md",
            ],
            p,
        ),
        "re-stage",
    );
    let out = run_libra_command(&["reset", "--", "*.txt", ":(exclude)x.txt"], p);
    assert_cli_success(&out, "reset with an exclude spec");
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let names = String::from_utf8_lossy(&cached.stdout);
    assert!(
        !names.contains(literal_name),
        "{literal_name} reset by the include spec: {names}"
    );
    assert!(
        names.contains("x.txt"),
        "x.txt is excluded, so it stays staged: {names}"
    );
    assert!(
        names.contains("notes.md"),
        "a path the user did not name must stay staged: {names}"
    );
}

/// A repo whose `feature` branch has a commit conflicting with `main`
/// (`shared.txt`) followed by a clean one (`clean.txt`); `main` diverges.
fn seq_conflict_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |msg: &str| {
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    std::fs::write(p.join("shared.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    commit("init shared");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], p),
        "branch",
    );
    std::fs::write(p.join("shared.txt"), "feature\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add f1");
    commit("f1 edit");
    let f1 = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
    std::fs::write(p.join("clean.txt"), "clean\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "clean.txt"], p), "add f2");
    commit("f2 clean");
    let f2 = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    std::fs::write(p.join("shared.txt"), "main\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    commit("m edit");
    (repo, f1, f2)
}

fn seq_status(p: &std::path::Path) -> String {
    let out = run_libra_command(&["status"], p);
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Two-branch repo whose `feature` edit conflicts with `main` on `shared.txt`.
fn merge_conflict_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |msg: &str| {
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    std::fs::write(p.join("shared.txt"), "top\nl1\nORIG\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add base");
    commit("base shared");
    assert_cli_success(&run_libra_command(&["branch", "feature"], p), "branch");
    assert_cli_success(
        &run_libra_command(&["checkout", "feature"], p),
        "co feature",
    );
    std::fs::write(p.join("shared.txt"), "top\nl1\nFEATURE\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add feature");
    commit("feature edit");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "co main");
    std::fs::write(p.join("shared.txt"), "top\nl1\nMAIN\nl3\nbottom\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], p), "add main");
    commit("main edit");
    repo
}

/// M-SEQ S5a/S5b (#477 HF-26): a whole-tree reset ends an in-progress merge;
/// a pathspec reset leaves merge-state.json alone.
#[test]
fn test_reset_clears_merge_state_matrix() {
    for (row, mode) in [("S5a", "--hard"), ("S5b", "--mixed")] {
        let repo = merge_conflict_repo();
        let p = repo.path();
        assert_eq!(
            run_libra_command(&["merge", "feature"], p).status.code(),
            Some(1),
            "{row} merge conflicts"
        );
        assert!(
            p.join(".libra/merge-state.json").exists(),
            "{row}: merge state is present"
        );
        assert_cli_success(
            &run_libra_command(&["reset", mode], p),
            &format!("{row} reset"),
        );
        assert!(
            !p.join(".libra/merge-state.json").exists(),
            "{row}: reset {mode} clears merge-state.json"
        );
        let abort = run_libra_command(&["merge", "--abort"], p);
        let abort_err = String::from_utf8_lossy(&abort.stderr);
        assert!(
            !abort.status.success(),
            "{row}: merge --abort has nothing to abort"
        );
        assert!(
            abort_err.contains("no merge in progress"),
            "{row}: {abort_err}"
        );
    }

    let repo = merge_conflict_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["merge", "feature"], p).status.code(),
        Some(1),
        "pathspec merge conflicts"
    );
    assert_cli_success(
        &run_libra_command(&["reset", "shared.txt"], p),
        "pathspec reset",
    );
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "pathspec reset leaves merge-state.json"
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--abort"], p),
        "cleanup abort",
    );
}

/// M-SEQ S6 failure (#477 HF-26): injected autostash promotion failure keeps
/// both sidecars and names `libra merge --abort`.
#[test]
fn test_reset_merge_autostash_promotion_failure_keeps_state() {
    let repo = merge_conflict_repo();
    let p = repo.path();
    std::fs::write(p.join("unrelated.txt"), "precious\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "unrelated.txt"], p),
        "add dirty",
    );
    assert_eq!(
        run_libra_command(&["merge", "feature", "--autostash"], p)
            .status
            .code(),
        Some(1),
        "autostash merge conflicts"
    );
    assert!(p.join(".libra/merge-state.json").exists());
    assert!(p.join(".libra/merge-autostash.json").exists());
    let reset = run_libra_command_with_env(
        &["reset", "--hard"],
        p,
        &[("LIBRA_TEST_MERGE_AUTOSTASH_PROMOTE", "fail")],
    );
    assert_cli_success(&reset, "reset still succeeds");
    let stderr = String::from_utf8_lossy(&reset.stderr);
    assert!(
        stderr.contains("libra merge --abort"),
        "warning names merge --abort: {stderr}"
    );
    assert!(
        p.join(".libra/merge-state.json").exists(),
        "merge-state.json kept"
    );
    assert!(
        p.join(".libra/merge-autostash.json").exists(),
        "merge-autostash.json kept"
    );
    let list = run_libra_command(&["stash", "list"], p);
    assert!(
        String::from_utf8_lossy(&list.stdout)
            .lines()
            .all(|line| line.trim().is_empty()),
        "autostash was not promoted: {}",
        String::from_utf8_lossy(&list.stdout)
    );
}

/// M-SEQ S0-S2, S4a, S8, S9a (#477 HF-01, ADR-HF-03): a whole-tree reset ends a
/// stopped single-commit cherry-pick/revert, leaves rebase alone, and a pathspec
/// reset changes no sequence state.
#[test]
fn test_reset_clears_single_pick_and_revert_state_matrix() {
    // S0: `--abort` still ends the sequence (regression guard).
    let (repo, f1, f2) = seq_conflict_repo();
    let p = repo.path();
    let s0_code = run_libra_command(&["cherry-pick", &f1], p).status.code();
    assert!(
        matches!(s0_code, Some(1 | 128)),
        "S0 pick conflicts (got {s0_code:?})"
    );
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], p),
        "S0 abort",
    );
    assert!(!seq_status(p).contains("cherry-pick"), "S0: no state left");
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "-n", &f2], p),
        "S0: the next pick runs",
    );

    // S1 / S2: reset --hard / --mixed end a stopped single-commit pick.
    for (row, mode) in [("S1", "--hard"), ("S2", "--mixed")] {
        let (repo, f1, f2) = seq_conflict_repo();
        let p = repo.path();
        let code = run_libra_command(&["cherry-pick", &f1], p).status.code();
        assert!(
            matches!(code, Some(1 | 128)),
            "{row} pick conflicts (got {code:?})"
        );
        assert_cli_success(
            &run_libra_command(&["reset", mode], p),
            &format!("{row} reset"),
        );
        assert!(
            !seq_status(p).contains("cherry-pick"),
            "{row}: reset {mode} ends the stopped pick: {}",
            seq_status(p)
        );
        if mode == "--mixed" {
            assert!(
                std::fs::read_to_string(p.join("shared.txt"))
                    .unwrap()
                    .contains("<<<<<<<"),
                "{row}: --mixed keeps the working tree"
            );
        }
        assert_cli_success(
            &run_libra_command(&["cherry-pick", &f2], p),
            &format!("{row}: the next pick runs"),
        );
    }

    // S4a: reset --hard ends a stopped single-commit revert.
    let (repo, f1, _f2) = seq_conflict_repo();
    let p = repo.path();
    let main_commit = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &f1], p)
            .status
            .code(),
        Some(1),
        "S4a revert conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "S4a reset");
    assert!(
        !seq_status(p).contains("revert"),
        "S4a: no revert state left"
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--no-edit", &main_commit], p),
        "S4a: the next revert runs",
    );

    // S8: a stopped rebase is left alone.
    let (repo, _f1, _f2) = seq_conflict_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "feature"], p), "S8 switch");
    assert_eq!(
        run_libra_command(&["rebase", "main"], p).status.code(),
        Some(128),
        "S8 rebase conflicts"
    );
    assert_cli_success(&run_libra_command(&["reset", "--hard"], p), "S8 reset");
    assert!(
        seq_status(p).contains("rebase"),
        "S8: rebase state survives: {}",
        seq_status(p)
    );
    assert_cli_success(&run_libra_command(&["rebase", "--abort"], p), "S8 abort");

    // S9a: a pathspec reset changes no sequence state.
    let (repo, f1, f2) = seq_conflict_repo();
    let p = repo.path();
    let s9a_code = run_libra_command(&["cherry-pick", &f1, &f2], p)
        .status
        .code();
    assert!(
        matches!(s9a_code, Some(1 | 128)),
        "S9a pick conflicts (got {s9a_code:?})"
    );
    let before = super::cherry_pick_test::repo_table_rows(p, "sequence_state");
    assert_cli_success(
        &run_libra_command(&["reset", "shared.txt"], p),
        "S9a pathspec reset",
    );
    assert_eq!(
        super::cherry_pick_test::repo_table_rows(p, "sequence_state"),
        before,
        "S9a: a pathspec reset leaves the sequence untouched"
    );
    // Note: `--soft` refuses in the middle of a merge (RS-03 / ADR-RS-04) and
    // `--merge` resets unmerged paths to the target and concludes stopped
    // sequences (RS-04 / ADR-RS-05; covered by `rs04_pick_*` / `rs04_revert_*`).

    // Natural revert conflicts now record unmerged stages 1/2/3 (`GIC-04` AC4).
    // Keep recovery while staged conflict markers or missing blobs remain; clean
    // staged resolutions and mixed resets may conclude.
    for multiple in [false, true] {
        for scenario in ["markers", "resolved", "mixed", "missing-blob"] {
            let (repo, first, second) = multi_revert_repo();
            let p = repo.path();
            let original_head = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
            let original_content = fs::read(p.join("a.txt")).expect("original content");
            let mut args = vec!["revert", "--no-edit", &first];
            if multiple {
                args.push(&second);
            }
            assert_eq!(run_libra_command(&args, p).status.code(), Some(1));
            let sidecar_path = p.join(".libra/revert-state.json");
            let before_sidecar = fs::read(&sidecar_path).expect("natural revert stop");
            let stages = run_libra_command(&["ls-files", "--unmerged"], p);
            assert_cli_success(&stages, "natural revert conflict listing");
            assert!(
                !stages.stdout.is_empty(),
                "natural revert records unmerged stages 1/2/3"
            );
            let marker_content = fs::read(p.join("a.txt")).expect("natural conflict content");
            assert!(String::from_utf8_lossy(&marker_content).contains("<<<<<<<"));
            let index_path = p.join(".libra/index");
            if matches!(scenario, "markers" | "missing-blob") {
                // Stage the marker worktree file to exercise `--soft` reset's
                // stage-0 conflict-marker / missing-blob preservation guards.
                assert_cli_success(
                    &run_libra_command(&["add", "a.txt"], p),
                    "stage conflicted a.txt for --soft guard test",
                );
            }
            let recoverable_index = fs::read(&index_path).expect("recoverable natural index");
            if scenario == "resolved" {
                fs::write(p.join("a.txt"), "resolved\n").expect("resolve content");
                assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage resolution");
            } else if scenario == "missing-blob" {
                use git_internal::internal::index::Index;

                let head: ObjectHash = original_head.parse().expect("HEAD hash");
                let _hash_guard = set_hash_kind_for_test(head.kind());
                let mut index = Index::load(&index_path).expect("natural index");
                let mut entry = index.remove("a.txt", 0).expect("stage-0 conflict");
                entry.hash = "f"
                    .repeat(original_head.len())
                    .parse()
                    .expect("missing blob hash");
                index.add(entry);
                index.save(&index_path).expect("missing blob index");
            }
            let before_index = fs::read(&index_path).expect("index before reset");
            let before_content = fs::read(p.join("a.txt")).expect("worktree before reset");
            let mode = if scenario == "mixed" {
                "--mixed"
            } else {
                "--soft"
            };
            let target = super::cherry_pick_test::cp_rev_parse(p, "HEAD~1");
            let preserve = matches!(scenario, "markers" | "missing-blob");
            let reset = run_libra_command(
                &["--json", "--exit-code-on-warning", "reset", mode, &target],
                p,
            );
            assert_eq!(
                reset.status.code(),
                Some(if preserve { 9 } else { 0 }),
                "natural revert {scenario} multiple={multiple}: {}",
                String::from_utf8_lossy(&reset.stderr)
            );
            let json = parse_json_stdout(&reset);
            assert_eq!(json["ok"], true);
            assert_eq!(json["data"]["commit"], target);
            assert_eq!(super::cherry_pick_test::cp_rev_parse(p, "HEAD"), target);
            assert_eq!(
                fs::read(p.join("a.txt")).expect("worktree after reset"),
                before_content
            );
            if scenario != "mixed" {
                assert_eq!(
                    fs::read(&index_path).expect("soft reset index"),
                    before_index
                );
            }
            let warning = String::from_utf8_lossy(&reset.stderr);
            if preserve {
                assert_eq!(
                    fs::read(&sidecar_path).expect("preserved stop"),
                    before_sidecar
                );
                assert!(warning.contains("libra revert --abort"), "{warning}");
                assert!(warning.contains("a.txt"), "{warning}");
                assert!(
                    warning.contains(if scenario == "markers" {
                        "staged conflict markers remain"
                    } else {
                        "could not read staged blob"
                    }),
                    "{warning}"
                );
                if scenario == "missing-blob" {
                    fs::write(&index_path, &recoverable_index)
                        .expect("repair staged object reference");
                }
            } else {
                assert!(!warning.contains("stopped revert"), "{warning}");
                if multiple {
                    let state: serde_json::Value = serde_json::from_slice(
                        &fs::read(&sidecar_path).expect("remaining revert queue"),
                    )
                    .expect("valid revert state");
                    let before: serde_json::Value =
                        serde_json::from_slice(&before_sidecar).expect("original state");
                    assert_eq!(state["stop_concluded"], true);
                    assert_eq!(state["remaining"], before["remaining"]);
                    assert_eq!(state["orig_head"], before["orig_head"]);
                } else {
                    assert!(!sidecar_path.exists(), "single resolved stop concludes");
                }
            }
            if preserve || multiple {
                assert_cli_success(
                    &run_libra_command(&["revert", "--abort"], p),
                    "natural revert recovery",
                );
                assert_eq!(
                    super::cherry_pick_test::cp_rev_parse(p, "HEAD"),
                    original_head
                );
                assert_eq!(
                    fs::read(p.join("a.txt")).expect("restored content"),
                    original_content
                );
                assert!(!sidecar_path.exists());
            }
        }
    }
}

/// A repo whose `main` history makes reverting the first two commits conflict on
/// the first (a.txt was rewritten later) and leave a clean second one pending.
fn multi_revert_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let commit = |msg: &str| {
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], p),
            "commit",
        );
    };
    // c1 adds a.txt, c2 adds b.txt, c3 rewrites a.txt: reverting c1 conflicts
    // (a.txt changed since), while the pending revert of c2 applies cleanly.
    for (file, content, msg) in [
        ("a.txt", "one\n", "adds a"),
        ("b.txt", "bee\n", "adds b"),
        ("a.txt", "three\n", "a three"),
    ] {
        std::fs::write(p.join(file), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", file], p), "add");
        commit(msg);
    }
    let c1 = super::cherry_pick_test::cp_rev_parse(p, "HEAD~2");
    let c2 = super::cherry_pick_test::cp_rev_parse(p, "HEAD~1");
    (repo, c1, c2)
}

/// M-SEQ S4a, multi-commit half (#477 HF-01/HF-02, ADR-HF-03): a whole-tree
/// reset marks a stopped multi-commit revert instead of clearing it, and
/// `--continue` then drains the remaining reverts onto the reset target.
#[test]
fn test_reset_marks_multi_revert_and_continue_refuses() {
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "the first revert conflicts"
    );
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "a revert is in progress"
    );
    // Reset to an explicit target other than HEAD: the skip below must keep it.
    let target = super::cherry_pick_test::cp_rev_parse(p, "HEAD~1");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &target], p),
        "reset --hard <target>",
    );
    assert_eq!(
        super::cherry_pick_test::cp_rev_parse(p, "HEAD"),
        target,
        "the reset moved HEAD to the requested target"
    );
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "the multi-commit sequence is kept, not cleared"
    );
    assert_cli_success(
        &run_libra_command(&["revert", "--continue"], p),
        "HF-02: --continue drains the remaining reverts",
    );
    assert!(
        !p.join(".libra/revert-state.json").exists(),
        "the sequence finished"
    );
    assert_eq!(
        super::cherry_pick_test::cp_rev_parse(p, "HEAD~1"),
        target,
        "--skip built on the reset target instead of restoring the original HEAD"
    );
    // --abort still restores the pre-revert state after an external reset,
    // discarding later tracked edits on the reset target.
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    let original = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
    let original_content = fs::read(p.join("a.txt")).expect("original tracked bytes");
    let target = super::cherry_pick_test::cp_rev_parse(p, "HEAD~1");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1)
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &target], p),
        "reset before abort",
    );
    fs::write(p.join("a.txt"), "later tracked edit\n").expect("later edit");
    assert_eq!(super::cherry_pick_test::cp_rev_parse(p, "HEAD"), target);
    assert_cli_success(
        &run_libra_command(&["revert", "--abort"], p),
        "abort restores pre-revert state",
    );
    assert_eq!(super::cherry_pick_test::cp_rev_parse(p, "HEAD"), original);
    assert_eq!(
        fs::read(p.join("a.txt")).expect("restored tracked bytes"),
        original_content
    );
    assert!(!p.join(".libra/revert-state.json").exists());
}

/// ADR-HF-03 item 5 (#477 HF-01): when concluding the cherry-pick half fails,
/// the reset still succeeds, warns, and STOPS — the revert state a later step
/// would have touched is left exactly as it was.
#[test]
fn test_reset_conclusion_failure_stops_before_revert_state() {
    for output_mode in [None, Some("--json"), Some("--machine")] {
        for exit_on_warning in [false, true] {
            let (repo, c1, c2) = multi_revert_repo();
            let p = repo.path();
            assert_eq!(
                run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
                    .status
                    .code(),
                Some(1),
                "the first revert conflicts"
            );
            let before = std::fs::read(p.join(".libra/revert-state.json")).expect("revert state");
            let mut args = Vec::new();
            if let Some(mode) = output_mode {
                args.push(mode);
            }
            if exit_on_warning {
                args.push("--exit-code-on-warning");
            }
            args.extend(["reset", "--hard"]);
            let out = spawn_libra_command_with_env(
                &args,
                p,
                &[
                    ("LIBRA_TEST", "1"),
                    ("LIBRA_TEST_RESET_FAIL_CONCLUDE_CHERRY_PICK", "1"),
                ],
            )
            .wait_with_output()
            .expect("wait for libra");
            assert_eq!(
                out.status.code(),
                Some(if exit_on_warning { 9 } else { 0 }),
                "the reset itself still succeeds: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            if output_mode.is_some() {
                let json = parse_json_stdout(&out);
                assert_eq!(json["ok"], true);
                assert_eq!(json["command"], "reset");
                assert_eq!(json["data"]["mode"], "hard");
                assert!(json.get("warnings").is_none());
                assert!(json["data"].get("warnings").is_none());
            }
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("stopped cherry-pick state could not be updated")
                    && stderr.contains("libra cherry-pick --quit"),
                "the warning names the leftover state and its recovery command: {stderr}"
            );
            assert_eq!(
                std::fs::read(p.join(".libra/revert-state.json")).expect("revert state kept"),
                before,
                "the ordered contract stops before touching revert state"
            );
        }
    }
}

/// #477 HF-01 (Codex R5): the conclusion is fenced. When a concurrent `--quit`
/// plus a fresh revert replaces the sidecar between the conclusion's read and
/// its write, the new owner's state survives byte-for-byte instead of being
/// overwritten by the stale snapshot — and the reset still succeeds.
#[test]
fn test_reset_conclusion_does_not_clobber_a_reclaimed_revert_state() {
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "the first revert conflicts"
    );
    let reclaimed = r#"{"reclaimed_by":"a concurrent revert"}"#;
    let out = spawn_libra_command_with_env(
        &["reset", "--hard"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_REVERT_RECLAIM_BEFORE_CONCLUDE", reclaimed),
        ],
    )
    .wait_with_output()
    .expect("wait for libra");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reset itself still succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join(".libra/revert-state.json")).expect("revert state"),
        reclaimed,
        "the state the concurrent revert wrote is left exactly as it is"
    );
}

/// #477 HF-01 (Codex R6): the conclusion ends only the stop the reset actually
/// observed. A cherry-pick/revert started in the window AFTER the reset moved
/// the tree belongs to whoever started it, and the reset leaves both states
/// exactly as that starter wrote them.
#[test]
fn test_reset_does_not_conclude_a_sequence_started_after_it() {
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "the first revert conflicts"
    );
    let started_after = "started-after-the-reset";
    let out = spawn_libra_command_with_env(
        &["reset", "--hard"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_START_SEQUENCE_AFTER_RESET", started_after),
        ],
    )
    .wait_with_output()
    .expect("wait for libra");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reset itself still succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join(".libra/revert-state.json")).expect("revert state"),
        started_after,
        "the revert that started after the reset keeps its own state"
    );
    let rows = super::cherry_pick_test::repo_table_rows(p, "sequence_state");
    assert_eq!(
        rows.len(),
        1,
        "the new sequence row is still there: {rows:?}"
    );
    assert!(
        rows[0].contains(started_after) && !rows[0].contains("stop_concluded"),
        "the new sequence row is neither cleared nor marked: {}",
        rows[0]
    );
}

/// #477 HF-01 (Codex R7): a stopped state the reset cannot even READ is still
/// leftover state, so it owes the user the ADR-HF-03 item 5 warning naming the
/// recovery command — never a silent "nothing to conclude". The cherry-pick
/// half failing also stops the ordered contract before revert state is touched.
#[test]
fn test_reset_warns_when_a_stopped_state_cannot_be_read() {
    for (seam, phrase, command) in [
        (
            "LIBRA_TEST_RESET_FAIL_SNAPSHOT_CHERRY_PICK",
            "stopped cherry-pick state could not be read",
            "libra cherry-pick --quit",
        ),
        (
            "LIBRA_TEST_RESET_FAIL_SNAPSHOT_REVERT",
            "stopped revert state could not be read",
            "libra revert --abort",
        ),
    ] {
        let (repo, c1, c2) = multi_revert_repo();
        let p = repo.path();
        assert_eq!(
            run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
                .status
                .code(),
            Some(1),
            "{seam}: the first revert conflicts"
        );
        let before = std::fs::read(p.join(".libra/revert-state.json")).expect("revert state");
        let out = spawn_libra_command_with_env(
            &["reset", "--hard"],
            p,
            &[("LIBRA_TEST", "1"), (seam, "1")],
        )
        .wait_with_output()
        .expect("wait for libra");
        assert_eq!(
            out.status.code(),
            Some(0),
            "{seam}: the reset itself still succeeds: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(phrase) && stderr.contains(command),
            "{seam}: the warning names the leftover state and its recovery command: {stderr}"
        );
        assert_eq!(
            std::fs::read(p.join(".libra/revert-state.json")).expect("revert state kept"),
            before,
            "{seam}: an unreadable snapshot never mutates state"
        );
    }
    // A readable legacy sidecar can still be unsafe to adopt: active or
    // removed linked worktrees make unmarked common-storage state ambiguous.
    // Cover both deletion (no remaining commit) and re-stamping (multi-commit),
    // with proven-main ownership as a positive control in every row.
    for removed_link in [false, true] {
        for pending in [false, true] {
            let (repo, c1, c2) = multi_revert_repo();
            let p = repo.path();
            let parent = tempfile::tempdir().expect("linked worktree parent");
            let linked = parent.path().join("linked");
            let linked_name = linked.to_str().expect("test path is UTF-8");
            assert_cli_success(
                &run_libra_command(&["worktree", "add", "linked", "--path", linked_name], p),
                "register linked history",
            );
            if removed_link {
                assert_cli_success(
                    &run_libra_command(&["worktree", "remove", "--path", linked_name], p),
                    "retain removed linked history",
                );
            }
            let args = if pending {
                vec!["revert", "--no-edit", &c1, &c2]
            } else {
                vec!["revert", "--no-edit", &c1]
            };
            assert_eq!(
                run_libra_command(&args, p).status.code(),
                Some(1),
                "revert conflicts"
            );
            let sidecar = p.join(".libra/revert-state.json");
            let owned: serde_json::Value =
                serde_json::from_slice(&fs::read(&sidecar).expect("owned sidecar"))
                    .expect("owned JSON");
            assert_eq!(owned["owner_scope"], "");
            let target = super::cherry_pick_test::cp_rev_parse(p, "HEAD");
            for owner in [None, Some("foreign-worktree")] {
                let mut legacy = owned.clone();
                let object = legacy.as_object_mut().expect("state object");
                object.remove("owner_scope");
                if let Some(owner) = owner {
                    object.insert("owner_scope".to_string(), owner.into());
                }
                object.insert("future_writer_field".to_string(), "preserve exactly".into());
                let before = serde_json::to_vec_pretty(&legacy).expect("legacy bytes");
                fs::write(&sidecar, &before).expect("simulate legacy common state");
                let reset = run_libra_command(&["reset", "--hard", &target], p);
                assert_cli_success(&reset, "reset succeeds while preserving ambiguous metadata");
                let stderr = String::from_utf8_lossy(&reset.stderr);
                assert!(
                    stderr.contains("COMMON storage") && stderr.contains("libra worktree doctor"),
                    "{stderr}"
                );
                assert_eq!(fs::read(&sidecar).expect("ambiguous sidecar kept"), before);
                assert_eq!(super::cherry_pick_test::cp_rev_parse(p, "HEAD"), target);
                let abort = run_libra_command(&["revert", "--abort"], p);
                assert!(
                    !abort.status.success(),
                    "ambiguous state remains inoperable"
                );
                assert_eq!(
                    fs::read(&sidecar).expect("control refusal keeps evidence"),
                    before
                );
            }
            fs::write(
                &sidecar,
                serde_json::to_vec_pretty(&owned).expect("owned state"),
            )
            .expect("restore proven-main owner");
            let reset = run_libra_command(&["reset", "--hard", &target], p);
            assert_cli_success(
                &reset,
                "proven-main state remains operable with linked history",
            );
            assert!(!String::from_utf8_lossy(&reset.stderr).contains("could not be"));
            if pending {
                let marked: serde_json::Value =
                    serde_json::from_slice(&fs::read(&sidecar).expect("marked state"))
                        .expect("marked JSON");
                assert_eq!(marked["owner_scope"], "");
                assert_eq!(marked["stop_concluded"], true);
                assert_eq!(marked["remaining"], owned["remaining"]);
            } else {
                assert!(!sidecar.exists(), "proven-main final stop is cleared");
            }
        }
    }
}

/// #477 HF-01 (Codex R8): once the revert snapshot is taken, a failure to
/// RE-READ the sidecar inside the fence is a real error, not "someone else owns
/// it now". The reset still succeeds, but warns with the recovery command
/// instead of silently reporting `Superseded`.
#[test]
fn test_reset_warns_when_the_revert_state_cannot_be_reread() {
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "the first revert conflicts"
    );
    let out = spawn_libra_command_with_env(
        &["reset", "--hard"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_REVERT_UNREADABLE_BEFORE_CONCLUDE", "1"),
        ],
    )
    .wait_with_output()
    .expect("wait for libra");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reset itself still succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("stopped revert state could not be updated")
            && stderr.contains("libra revert --abort"),
        "a re-read failure warns with the recovery command: {stderr}"
    );
    assert!(
        p.join(".libra/revert-state.json").exists(),
        "the conclusion did not remove anything after the failed re-read"
    );
}

/// #477 HF-01 (Codex R9): the revert sidecar lock is a real CROSS-PROCESS
/// exclusion on every platform. This test process holds the lock while a
/// `libra reset --hard` concludes: the child has already snapshotted the old
/// sidecar (the ready marker proves it) and must wait for the lock, so the new
/// sidecar written under the lock survives and the stale conclusion is dropped.
#[test]
fn test_reset_conclusion_waits_for_a_concurrent_revert_lock_holder() {
    let (repo, c1, c2) = multi_revert_repo();
    let p = repo.path();
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &c1, &c2], p)
            .status
            .code(),
        Some(1),
        "the first revert conflicts"
    );
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(p.join(".libra/revert-state.lock"))
        .expect("open revert state lock");
    lock.lock().expect("hold the revert state lock");

    let ready = p.join("conclude-ready.marker");
    let ready_env = ready.to_string_lossy().into_owned();
    let mut child = spawn_libra_command_with_env(
        &["reset", "--hard"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_REVERT_CONCLUDE_READY_FILE", ready_env.as_str()),
        ],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while !ready.exists() {
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            panic!("the reset never reached the revert conclusion");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    // The child snapshotted the old sidecar and now waits for our lock: it
    // cannot finish while we hold it (without the lock it would be done by now).
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert!(
        child.try_wait().expect("poll the reset").is_none(),
        "the conclusion must wait for the revert state lock"
    );
    let reclaimed = r#"{"reclaimed_by":"a concurrent revert holding the lock"}"#;
    std::fs::write(p.join(".libra/revert-state.json"), reclaimed).expect("reclaim sidecar");
    lock.unlock().expect("release the revert state lock");

    let out = child.wait_with_output().expect("wait for libra");
    assert_eq!(
        out.status.code(),
        Some(0),
        "the reset itself still succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(p.join(".libra/revert-state.json")).expect("revert state"),
        reclaimed,
        "the sidecar written under the lock survives the stale conclusion"
    );
}

/// FM-02 (M-MAT2 U4): `reset --hard` under `umask 077` materializes 700/600.
#[cfg(unix)]
#[test]
fn test_reset_hard_honors_process_umask() {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    let repo = tempdir().expect("repo");
    let repo_path = repo.path();
    init_repo_via_cli(repo_path);
    configure_identity_via_cli(repo_path);
    let script = repo_path.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho run\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(repo_path.join("plain.txt"), "plain\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "run.sh", "plain.txt"], repo_path),
        "stage files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modes", "--no-verify"], repo_path),
        "commit files",
    );
    fs::remove_file(&script).unwrap();
    fs::remove_file(repo_path.join("plain.txt")).unwrap();

    let home = repo_path.join(".libra-test-home");
    fs::create_dir_all(home.join(".config")).unwrap();
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "umask 077; exec {} reset --hard HEAD",
            env!("CARGO_BIN_EXE_libra")
        ))
        .current_dir(repo_path)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
        .output()
        .expect("reset under umask 077");
    assert!(
        output.status.success(),
        "reset under umask 077 failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::symlink_metadata(&script)
            .expect("script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o700,
        "100755 entry under umask 077 must be 700"
    );
    assert_eq!(
        fs::symlink_metadata(repo_path.join("plain.txt"))
            .expect("plain metadata")
            .permissions()
            .mode()
            & 0o777,
        0o600,
        "100644 entry under umask 077 must be 600"
    );
}

/// WT-07 / issue #476 M-ITA-WRITE W5: `reset <path>` removes an
/// intent-to-add entry, leaving the worktree file untracked.
#[test]
fn test_reset_removes_intent_to_add_entry() {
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
        &run_libra_command(&["reset", "-q", "new.txt"], root),
        "reset",
    );
    let files = libra_stdout(&["ls-files"], root);
    assert!(
        !files.contains("new.txt"),
        "reset must drop the entry: {files}"
    );
    let status = libra_stdout(&["status", "-s"], root);
    assert!(
        status.contains("?? new.txt"),
        "file is untracked again: {status}"
    );
}

#[test]
fn reset_main_branch_succeeds() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "dirty\n").unwrap();
    let output = run_libra_command(&["reset", "main"], repo.path());
    assert_cli_success(&output, "reset main");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "dirty\n",
        "mixed reset preserves the worktree"
    );
    let hard = run_libra_command(&["reset", "--hard", "main"], repo.path());
    assert_cli_success(&hard, "reset --hard main");
    assert_eq!(
        std::fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );
}

/// Helper for RS-01 tests: linear 2-commit repo (`one` with `file1`/`file2`,
/// `two` modifying `file1`) with `main` at `two` and `side` at `one`.
fn setup_rs01_linear_repo() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("file1"), "one\n").expect("write file1");
    fs::write(root.join("file2"), "file2\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], root),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    let one = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    fs::write(root.join("file1"), "two\n").expect("write file1 v2");
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], root),
        "commit two",
    );
    let two = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "side", &one], root),
        "branch side at one",
    );
    (repo, one, two)
}

#[test]
fn rs01_hard_main_on_branch() {
    let (repo, _one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "side"], root),
        "switch to side",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], root),
        "reset --hard main on side",
    );
    assert_eq!(libra_stdout(&["rev-parse", "HEAD"], root).trim(), two);
}

#[test]
fn rs01_hard_main_detached() {
    let (repo, one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &one], root),
        "switch --detach one",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], root),
        "reset --hard main on detached HEAD",
    );
    assert_eq!(libra_stdout(&["rev-parse", "HEAD"], root).trim(), two);
}

#[test]
fn rs01_soft_main_suffix() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["reset", "--soft", "main~1"], root),
        "reset --soft main~1",
    );
    assert_eq!(libra_stdout(&["rev-parse", "HEAD"], root).trim(), one);
}

#[test]
fn rs01_hard_main_reflog() {
    let (repo, _one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "side"], root),
        "switch to side",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main@{0}"], root),
        "reset --hard main@{0}",
    );
    assert_eq!(libra_stdout(&["rev-parse", "HEAD"], root).trim(), two);
}

#[test]
fn rs01_pathspec_from_main() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    fs::write(root.join("file1"), "staged-change\n").expect("modify file1");
    assert_cli_success(
        &run_libra_command(&["add", "file1"], root),
        "stage modified file1",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "main", "--", "file1"], root),
        "reset main -- file1",
    );
    let ls_out = libra_stdout(&["ls-files", "-s", "file1"], root);
    let index_blob = ls_out
        .split_whitespace()
        .nth(1)
        .expect("ls-files -s blob id");
    let main_blob = libra_stdout(&["rev-parse", "main:file1"], root);
    assert_eq!(index_blob, main_blob.trim());
}

#[test]
fn rs01_keep_main_parent() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["reset", "--keep", "main^"], root),
        "reset --keep main^",
    );
    assert_eq!(libra_stdout(&["rev-parse", "HEAD"], root).trim(), one);
}

// ===========================================================================
// RS-02: Bare repository refusals + reusable GC-RS-04/05 fixtures & gates
// ===========================================================================

struct RsFixture {
    _temp: tempfile::TempDir,
    _extra: Option<tempfile::TempDir>,
    root: std::path::PathBuf,
    bare: bool,
    one: String,
    #[allow(dead_code)]
    two: String,
}

fn rs_f_lin() -> RsFixture {
    let repo = fixture_cache::standard_fixture(
        "reset-rs-linear",
        include_bytes!("reset_test.rs"),
        build_rs_f_lin,
    );
    let root = repo.path().to_path_buf();
    let revisions = libra_stdout(&["rev-parse", "HEAD^", "HEAD"], &root);
    let mut revisions = revisions.lines();
    let one = revisions
        .next()
        .expect("linear fixture parent ID")
        .to_owned();
    let two = revisions.next().expect("linear fixture tip ID").to_owned();
    RsFixture {
        _temp: repo,
        _extra: None,
        root,
        bare: false,
        one,
        two,
    }
}

fn build_rs_f_lin() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path().to_path_buf();
    init_repo_via_cli(&root);
    configure_identity_via_cli(&root);

    fs::write(root.join("file1"), "a1\n").expect("write file1");
    fs::write(root.join("file2"), "a2\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], &root),
        "add one",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], &root),
        "commit one",
    );
    fs::write(root.join("file1"), "a1\nb1\n").expect("update file1");
    assert_cli_success(&run_libra_command(&["add", "file1"], &root), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], &root),
        "commit two",
    );
    repo
}

fn rs_f_bare() -> RsFixture {
    let src = rs_f_lin();
    let parent = tempdir().expect("bare parent tempdir");
    let src_str = src.root.to_str().expect("utf-8 src path");
    assert_cli_success(
        &run_libra_command(&["clone", "--bare", src_str, "bare.git"], parent.path()),
        "clone --bare",
    );
    let bare_root = parent.path().join("bare.git");
    RsFixture {
        _temp: parent,
        _extra: Some(src._temp),
        root: bare_root,
        bare: true,
        one: src.one,
        two: src.two,
    }
}

fn rs_f_bad_core_bare() -> RsFixture {
    let fx = rs_f_lin();
    assert_cli_success(
        &run_libra_command(&["config", "core.bare", "maybe"], &fx.root),
        "set core.bare=maybe",
    );
    fx
}

fn rs_storage_dir(root: &std::path::Path, bare: bool) -> std::path::PathBuf {
    if bare {
        root.to_path_buf()
    } else {
        root.join(".libra")
    }
}

fn rs_sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn rs_file_digest(path: &std::path::Path) -> (bool, String) {
    match fs::read(path) {
        Ok(bytes) => (true, rs_sha256_hex(&bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, String::new()),
        Err(err) => panic!("failed to read {}: {err}", path.display()),
    }
}

fn rs_read_head(root: &std::path::Path) -> String {
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], root);
    if sym.status.success() {
        format!("ref:{}", String::from_utf8_lossy(&sym.stdout))
    } else {
        format!("detached:{}", libra_stdout(&["rev-parse", "HEAD"], root))
    }
}

fn rs_read_refs(root: &std::path::Path) -> String {
    libra_stdout(&["show-ref", "--head"], root)
}

fn rs_read_reflog(root: &std::path::Path) -> String {
    let mut out = String::new();
    let head_log = run_libra_command(&["reflog", "show", "HEAD"], root);
    out.push_str(&format!(
        "HEAD:{:?}:{}\n",
        head_log.status.code(),
        String::from_utf8_lossy(&head_log.stdout)
    ));
    let refs = rs_read_refs(root);
    let mut branches: Vec<String> = refs
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|refname| refname.strip_prefix("refs/heads/"))
        .map(ToString::to_string)
        .collect();
    branches.sort();
    branches.dedup();
    for branch in branches {
        let log = run_libra_command(&["reflog", "show", &branch], root);
        out.push_str(&format!(
            "{branch}:{:?}:{}\n",
            log.status.code(),
            String::from_utf8_lossy(&log.stdout)
        ));
    }
    out
}

fn rs_read_index(root: &std::path::Path, bare: bool) -> (bool, String) {
    rs_file_digest(&rs_storage_dir(root, bare).join("index"))
}

fn rs_read_merge_state(root: &std::path::Path, bare: bool) -> ((bool, String), (bool, String)) {
    let dir = rs_storage_dir(root, bare);
    (
        rs_file_digest(&dir.join("merge-state.json")),
        rs_file_digest(&dir.join("merge-autostash.json")),
    )
}

fn rs_read_revert_state(root: &std::path::Path, bare: bool) -> (bool, String) {
    rs_file_digest(&rs_storage_dir(root, bare).join("revert-state.json"))
}

fn rs_read_sequence(root: &std::path::Path, bare: bool) -> Vec<String> {
    let dir = rs_storage_dir(root, bare);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        let store = libra::storage::runtime::open_git_state_store_read_only(&dir)
            .await
            .expect("open git state store read-only");
        let mut records = store
            .list_sequence_states()
            .await
            .expect("list sequence_state");
        records.sort_by(|a, b| a.worktree_id.cmp(&b.worktree_id));
        records.into_iter().map(|rec| format!("{rec:?}")).collect()
    })
}

fn rs_walk_tree(
    base: &std::path::Path,
    dir: &std::path::Path,
    out: &mut Vec<(String, String, String, bool)>,
) {
    for entry in fs::read_dir(dir).expect("read_dir") {
        let entry = entry.expect("dir entry");
        let path = entry.path();
        let rel = path.strip_prefix(base).expect("strip_prefix");
        if let Some(first) = rel.components().next() {
            let name = first.as_os_str();
            if name == ".libra" || name == ".libra-test-home" {
                continue;
            }
        }
        let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
        let rel_str = rel.to_string_lossy().into_owned();
        if meta.file_type().is_symlink() {
            let target = fs::read_link(&path).expect("read_link");
            out.push((
                rel_str,
                "symlink".to_string(),
                rs_sha256_hex(target.to_string_lossy().as_bytes()),
                false,
            ));
        } else if meta.is_dir() {
            out.push((rel_str, "dir".to_string(), String::new(), false));
            rs_walk_tree(base, &path, out);
        } else {
            let bytes = fs::read(&path).expect("read file");
            #[cfg(unix)]
            let exec = meta.permissions().mode() & 0o111 != 0;
            #[cfg(not(unix))]
            let exec = false;
            out.push((rel_str, "file".to_string(), rs_sha256_hex(&bytes), exec));
        }
    }
}

fn rs_read_tree(root: &std::path::Path, bare: bool) -> Vec<(String, String, String, bool)> {
    if bare {
        return ["file1", "file2"]
            .into_iter()
            .map(|name| {
                let exists = root.join(name).exists();
                (
                    name.to_string(),
                    if exists { "present" } else { "absent" }.to_string(),
                    String::new(),
                    false,
                )
            })
            .collect();
    }
    let mut entries = Vec::new();
    rs_walk_tree(root, root, &mut entries);
    entries.sort();
    entries
}

fn rs_run_argv(
    root: &std::path::Path,
    argv: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Output {
    if envs.is_empty() {
        run_libra_command(argv, root)
    } else {
        run_libra_command_with_env(argv, root, envs)
    }
}

macro_rules! reset_refusal_gates {
    (
        @common_prefix
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        fixture = $fixture:expr,
        argv = $argv:expr,
        envs = $envs:expr,
        prefix = $prefix:expr,
        msg = $msg:expr,
        code = $code:expr,
        exit = $exit:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_msg() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first_line = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first_line,
                format!("{}: {}", $prefix, $msg),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second_line = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second_line,
                format!("Error-Code: {}", $code),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, $envs);
            assert_eq!(
                out.status.code(),
                Some($exit),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, $envs);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_head() {
            let fx = $fixture();
            let before = rs_read_head(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_head(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_refs() {
            let fx = $fixture();
            let before = rs_read_refs(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_refs(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_reflog() {
            let fx = $fixture();
            let before = rs_read_reflog(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_reflog(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_index() {
            let fx = $fixture();
            let before = rs_read_index(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_index(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_merge() {
            let fx = $fixture();
            let before = rs_read_merge_state(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_merge_state(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_revert() {
            let fx = $fixture();
            let before = rs_read_revert_state(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_revert_state(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_seq() {
            let fx = $fixture();
            let before = rs_read_sequence(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_sequence(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_tree() {
            let fx = $fixture();
            let before = rs_read_tree(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, $envs);
            let after = rs_read_tree(&fx.root, fx.bare);
            assert_eq!(before, after);
        }
    };
    (
        @common
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        fixture = $fixture:expr,
        argv = $argv:expr,
        envs = $envs:expr,
        msg = $msg:expr,
        code = $code:expr,
        exit = $exit:expr
    ) => {
        reset_refusal_gates!(
            @common_prefix
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = $envs,
            prefix = "fatal",
            msg = $msg,
            code = $code,
            exit = $exit
        );
    };
    (
        @structured
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident,
        fixture = $fixture:expr,
        argv = $argv:expr,
        envs = $envs:expr,
        msg = $msg:expr,
        code = $code:expr,
        category = $category:expr,
        exit = $exit:expr
    ) => {
        reset_refusal_gates!(
            @common
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = $envs,
            msg = $msg,
            code = $code,
            exit = $exit
        );

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let fx = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(&stderr).expect("parse --json stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $category,
                "exit_code": $exit,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let fx = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let fx = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: serde_json::Value =
                serde_json::from_str(line).expect("parse --machine stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": $code,
                "category": $category,
                "exit_code": $exit,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }
    };
    (
        R
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @structured
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            $f_json, $f_mlines, $f_mjson,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-REPO-003",
            category = "repo",
            exit = 128
        );
    };
    (
        Q
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @structured
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            $f_json, $f_mlines, $f_mjson,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-IO-001",
            category = "io",
            exit = 128
        );
    };
    (
        P
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @structured
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            $f_json, $f_mlines, $f_mjson,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-CLI-003",
            category = "cli",
            exit = 128
        );
    };
    (
        U
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @structured
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            $f_json, $f_mlines, $f_mjson,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-CLI-002",
            category = "cli",
            exit = 128
        );
    };
    (
        UH
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident, $f_hint:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr, hint = $hint:expr
    ) => {
        reset_refusal_gates!(
            @common
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-CLI-002",
            exit = 128
        );

        #[test]
        #[allow(non_snake_case)]
        fn $f_hint() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Hint: {}", $hint);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(matches, 1, "expected exactly one `{expected}` line in stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let fx = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: serde_json::Value =
                serde_json::from_str(&stderr).expect("parse --json stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let fx = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let fx = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = rs_run_argv(&fx.root, &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: serde_json::Value =
                serde_json::from_str(line).expect("parse --machine stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(actual, expected);
        }
    };
    (
        V
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident,
        $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @structured
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            $f_json, $f_mlines, $f_mjson,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            msg = $msg,
            code = "LBR-CLI-002",
            category = "cli",
            exit = 128
        );
    };
    (
        F
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident;
        fixture = $fixture:expr, argv = $argv:expr, envs = $envs:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @common
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = $envs,
            msg = $msg,
            code = "LBR-IO-001",
            exit = 128
        );
    };
    (
        A
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @common_prefix
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            prefix = "error",
            msg = $msg,
            code = "LBR-CLI-002",
            exit = 129
        );
    };
    (
        E
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident;
        fixture = $fixture:expr, argv = $argv:expr, msg = $msg:expr
    ) => {
        reset_refusal_gates!(
            @common_prefix
            $f_msg, $f_code, $f_exit, $f_stdout,
            $f_head, $f_refs, $f_reflog, $f_index,
            $f_merge, $f_revert, $f_seq, $f_tree,
            fixture = $fixture,
            argv = $argv,
            envs = &[],
            prefix = "fatal",
            msg = $msg,
            code = "LBR-CLI-003",
            exit = 128
        );
    };
    (
        I
        $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_head:ident, $f_refs:ident, $f_reflog:ident, $f_index:ident,
        $f_merge:ident, $f_revert:ident, $f_seq:ident, $f_tree:ident;
        fixture = $fixture:expr, argv = $argv:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let matches = stderr
                .lines()
                .filter(|line| *line == "Error-Code: LBR-REPO-002")
                .count();
            assert_eq!(
                matches, 1,
                "expected exactly one 'Error-Code: LBR-REPO-002' line in stderr:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, &[]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let fx = $fixture();
            let out = rs_run_argv(&fx.root, $argv, &[]);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_head() {
            let fx = $fixture();
            let before = rs_read_head(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_head(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_refs() {
            let fx = $fixture();
            let before = rs_read_refs(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_refs(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_reflog() {
            let fx = $fixture();
            let before = rs_read_reflog(&fx.root);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_reflog(&fx.root);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_index() {
            let fx = $fixture();
            let before = rs_read_index(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_index(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_merge() {
            let fx = $fixture();
            let before = rs_read_merge_state(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_merge_state(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_revert() {
            let fx = $fixture();
            let before = rs_read_revert_state(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_revert_state(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_seq() {
            let fx = $fixture();
            let before = rs_read_sequence(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_sequence(&fx.root, fx.bare);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_tree() {
            let fx = $fixture();
            let before = rs_read_tree(&fx.root, fx.bare);
            let _ = rs_run_argv(&fx.root, $argv, &[]);
            let after = rs_read_tree(&fx.root, fx.bare);
            assert_eq!(before, after);
        }
    };
}

const RS02_MSG_WORKTREE: &str = "this operation must be run in a work tree";
const RS02_MSG_MIXED_BARE: &str = "mixed reset is not allowed in a bare repository";
const RS02_MSG_BAD_CORE_BARE: &str =
    "invalid core.bare value 'maybe': expected true/false/yes/no/on/off/1/0";
const RS02_MSG_CORE_BARE_READ: &str =
    "cannot read core.bare to classify this repository: test-injected core.bare read failure";

reset_refusal_gates!(
    R rs02_bare_hard__msg, rs02_bare_hard__code, rs02_bare_hard__exit, rs02_bare_hard__stdout,
      rs02_bare_hard__head, rs02_bare_hard__refs, rs02_bare_hard__reflog, rs02_bare_hard__index,
      rs02_bare_hard__merge_state, rs02_bare_hard__revert_state, rs02_bare_hard__sequence, rs02_bare_hard__tree,
      rs02_bare_hard__json, rs02_bare_hard__machine_lines, rs02_bare_hard__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "--hard", "HEAD^"],
    msg = RS02_MSG_WORKTREE
);
reset_refusal_gates!(
    R rs02_bare_merge__msg, rs02_bare_merge__code, rs02_bare_merge__exit, rs02_bare_merge__stdout,
      rs02_bare_merge__head, rs02_bare_merge__refs, rs02_bare_merge__reflog, rs02_bare_merge__index,
      rs02_bare_merge__merge_state, rs02_bare_merge__revert_state, rs02_bare_merge__sequence, rs02_bare_merge__tree,
      rs02_bare_merge__json, rs02_bare_merge__machine_lines, rs02_bare_merge__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "--merge", "HEAD^"],
    msg = RS02_MSG_WORKTREE
);
reset_refusal_gates!(
    R rs02_bare_keep__msg, rs02_bare_keep__code, rs02_bare_keep__exit, rs02_bare_keep__stdout,
      rs02_bare_keep__head, rs02_bare_keep__refs, rs02_bare_keep__reflog, rs02_bare_keep__index,
      rs02_bare_keep__merge_state, rs02_bare_keep__revert_state, rs02_bare_keep__sequence, rs02_bare_keep__tree,
      rs02_bare_keep__json, rs02_bare_keep__machine_lines, rs02_bare_keep__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "--keep", "HEAD^"],
    msg = RS02_MSG_WORKTREE
);
reset_refusal_gates!(
    R rs02_bare_mixed__msg, rs02_bare_mixed__code, rs02_bare_mixed__exit, rs02_bare_mixed__stdout,
      rs02_bare_mixed__head, rs02_bare_mixed__refs, rs02_bare_mixed__reflog, rs02_bare_mixed__index,
      rs02_bare_mixed__merge_state, rs02_bare_mixed__revert_state, rs02_bare_mixed__sequence, rs02_bare_mixed__tree,
      rs02_bare_mixed__json, rs02_bare_mixed__machine_lines, rs02_bare_mixed__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "--mixed", "HEAD^"],
    msg = RS02_MSG_MIXED_BARE
);
reset_refusal_gates!(
    R rs02_bare_default__msg, rs02_bare_default__code, rs02_bare_default__exit, rs02_bare_default__stdout,
      rs02_bare_default__head, rs02_bare_default__refs, rs02_bare_default__reflog, rs02_bare_default__index,
      rs02_bare_default__merge_state, rs02_bare_default__revert_state, rs02_bare_default__sequence, rs02_bare_default__tree,
      rs02_bare_default__json, rs02_bare_default__machine_lines, rs02_bare_default__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "HEAD^"],
    msg = RS02_MSG_MIXED_BARE
);
reset_refusal_gates!(
    R rs02_bare_pathspec__msg, rs02_bare_pathspec__code, rs02_bare_pathspec__exit, rs02_bare_pathspec__stdout,
      rs02_bare_pathspec__head, rs02_bare_pathspec__refs, rs02_bare_pathspec__reflog, rs02_bare_pathspec__index,
      rs02_bare_pathspec__merge_state, rs02_bare_pathspec__revert_state, rs02_bare_pathspec__sequence, rs02_bare_pathspec__tree,
      rs02_bare_pathspec__json, rs02_bare_pathspec__machine_lines, rs02_bare_pathspec__machine_json;
    fixture = rs_f_bare,
    argv = &["reset", "HEAD", "--", "file1"],
    msg = RS02_MSG_MIXED_BARE
);
reset_refusal_gates!(
    V rs02_bad_core_bare__msg, rs02_bad_core_bare__code, rs02_bad_core_bare__exit, rs02_bad_core_bare__stdout,
      rs02_bad_core_bare__head, rs02_bad_core_bare__refs, rs02_bad_core_bare__reflog, rs02_bad_core_bare__index,
      rs02_bad_core_bare__merge_state, rs02_bad_core_bare__revert_state, rs02_bad_core_bare__sequence, rs02_bad_core_bare__tree,
      rs02_bad_core_bare__json, rs02_bad_core_bare__machine_lines, rs02_bad_core_bare__machine_json;
    fixture = rs_f_bad_core_bare,
    argv = &["reset", "--hard", "HEAD^"],
    msg = RS02_MSG_BAD_CORE_BARE
);
reset_refusal_gates!(
    F rs02_core_bare_read_fails__msg, rs02_core_bare_read_fails__code, rs02_core_bare_read_fails__exit, rs02_core_bare_read_fails__stdout,
      rs02_core_bare_read_fails__head, rs02_core_bare_read_fails__refs, rs02_core_bare_read_fails__reflog, rs02_core_bare_read_fails__index,
      rs02_core_bare_read_fails__merge_state, rs02_core_bare_read_fails__revert_state, rs02_core_bare_read_fails__sequence, rs02_core_bare_read_fails__tree;
    fixture = rs_f_lin,
    argv = &["reset", "--hard", "HEAD^"],
    envs = &[("LIBRA_TEST_RESET_FAIL_CORE_BARE_READ", "1")],
    msg = RS02_MSG_CORE_BARE_READ
);

#[test]
fn rs02_bare_soft_moves_head() {
    let fx = rs_f_bare();
    assert_cli_success(
        &run_libra_command(&["reset", "--soft", "HEAD^"], &fx.root),
        "reset --soft HEAD^ in bare repo",
    );
    assert_eq!(
        libra_stdout(&["rev-parse", "HEAD"], &fx.root).trim(),
        fx.one
    );
}

#[test]
fn rs02_bare_bad_target_first() {
    let fx = rs_f_bare();
    let out = run_libra_command(&["reset", "--hard", "nosuch"], &fx.root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().nth(1).unwrap_or(""),
        "Error-Code: LBR-CLI-003",
        "stderr={stderr}"
    );
}

#[test]
fn rs02_bare_path_mode_conflict_first() {
    let fx = rs_f_bare();
    let out = run_libra_command(&["reset", "--hard", "HEAD", "--", "file1"], &fx.root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().nth(1).unwrap_or(""),
        "Error-Code: LBR-CLI-002",
        "stderr={stderr}"
    );
}

#[test]
fn rs02_core_bare_false_resets() {
    let fx = rs_f_lin();
    assert_cli_success(
        &run_libra_command(&["config", "core.bare", "false"], &fx.root),
        "set core.bare=false",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD^"], &fx.root),
        "reset --hard HEAD^ with core.bare=false",
    );
    assert_eq!(
        libra_stdout(&["rev-parse", "HEAD"], &fx.root).trim(),
        fx.one
    );
}

// ===========================================================================
// WC-11 (#1012): `reset --hard` removes unmerged worktree files
// ===========================================================================

#[test]
fn reset_hard_removes_unmerged_worktree_file() {
    // Part 1 (AC1-AC4): modify/delete conflict on `deletion` merging `side`.
    {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);

        fs::write(root.join("file1"), b"base\n").expect("write file1");
        assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
            "commit base",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "side"], root),
            "checkout -b side",
        );
        fs::write(root.join("file1"), b"side\n").expect("modify file1 on side");
        assert_cli_success(
            &run_libra_command(&["add", "file1"], root),
            "add side file1",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "side", "--no-verify"], root),
            "commit side",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "main"], root),
            "checkout main",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "deletion"], root),
            "checkout -b deletion",
        );
        assert_cli_success(&run_libra_command(&["rm", "file1"], root), "rm file1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "delete file1", "--no-verify"], root),
            "commit deletion",
        );

        let merge_out = run_libra_command(&["merge", "side"], root);
        assert!(
            !merge_out.status.success(),
            "expected modify/delete merge conflict"
        );
        let stages = libra_stdout(&["ls-files", "-s", "file1"], root);
        assert!(
            stages.lines().any(|l| l.contains(" 1\tfile1"))
                && stages.lines().any(|l| l.contains(" 3\tfile1")),
            "expected stage 1 and stage 3 for file1, got:\n{stages}"
        );

        fs::write(root.join("untracked.txt"), b"untracked\n").expect("write untracked.txt");

        // AC1: `libra reset --hard` removes unmerged worktree file1 and clears its stages.
        let reset_out = run_libra_command(&["reset", "--hard"], root);
        assert_cli_success(&reset_out, "reset --hard after modify/delete conflict");
        assert!(
            !root.join("file1").exists(),
            "AC1: file1 must be deleted from worktree"
        );
        assert!(
            libra_stdout(&["ls-files", "-s", "file1"], root)
                .trim()
                .is_empty(),
            "AC1: ls-files -s file1 must be empty"
        );

        // AC2: `libra status --short` lists only untracked.txt.
        let status_out = run_libra_command(&["status", "--short"], root);
        assert_cli_success(&status_out, "status --short");
        assert_eq!(
            String::from_utf8_lossy(&status_out.stdout),
            "?? untracked.txt\n",
            "AC2: status --short must only list untracked.txt"
        );

        // AC4: pre-existing untracked.txt is preserved verbatim.
        assert_eq!(
            fs::read(root.join("untracked.txt")).expect("read untracked.txt"),
            b"untracked\n",
            "AC4: untracked.txt must be preserved"
        );

        // AC3: `libra checkout side` succeeds and restores side's file1.
        let co_out = run_libra_command(&["checkout", "side"], root);
        assert_cli_success(&co_out, "checkout side");
        assert_eq!(
            libra_stdout(&["symbolic-ref", "--short", "HEAD"], root).trim(),
            "side"
        );
        assert_eq!(
            fs::read(root.join("file1")).expect("read side file1"),
            b"side\n"
        );
    }

    // Part 2 (AC5): upstream t6411#18 (TC-1919) & #19 delete/modechange conflict + reset --hard + checkout.
    {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);

        fs::write(root.join("file1"), b"").expect("write empty file1");
        assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
            "commit initial",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "a1", "main"], root),
            "checkout -b a1",
        );
        fs::write(root.join("dummy"), b"").expect("write empty dummy");
        assert_cli_success(&run_libra_command(&["add", "dummy"], root), "add dummy");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "a1", "--no-verify"], root),
            "commit a1",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "b1", "main"], root),
            "checkout -b b1",
        );
        assert_cli_success(
            &run_libra_command(&["add", "--chmod=+x", "file1"], root),
            "add --chmod=+x file1",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "b1", "--no-verify"], root),
            "commit b1",
        );
        // `add --chmod=+x` updates the index mode without chmod'ing the worktree
        // file on disk; align the worktree with `b1` before branching `deletion`.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard"], root),
            "sync worktree mode on b1",
        );

        assert_cli_success(
            &run_libra_command(&["checkout", "-b", "deletion", "main"], root),
            "checkout -b deletion",
        );
        assert_cli_success(&run_libra_command(&["rm", "file1"], root), "rm file1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "deletion", "--no-verify"], root),
            "commit deletion",
        );

        assert_cli_success(
            &run_libra_command(&["reset", "--hard"], root),
            "reset --hard before #18",
        );
        assert_cli_success(&run_libra_command(&["checkout", "b1"], root), "checkout b1");
        let merge_out = run_libra_command(&["merge", "-s", "resolve", "deletion"], root);
        assert!(
            !merge_out.status.success(),
            "expected delete/modechange conflict in merge -s resolve deletion"
        );

        let stages = libra_stdout(&["ls-files", "-s", "file1"], root);
        let stage_lines: Vec<&str> = stages.lines().collect();
        assert_eq!(
            stage_lines.len(),
            2,
            "expected exactly stage 1 and stage 2 for file1, got:\n{stages}"
        );
        assert!(
            stage_lines[0].starts_with("100644 ") && stage_lines[0].ends_with(" 1\tfile1"),
            "expected stage 1 100644, got: {}",
            stage_lines[0]
        );
        assert!(
            stage_lines[1].starts_with("100755 ") && stage_lines[1].ends_with(" 2\tfile1"),
            "expected stage 2 100755, got: {}",
            stage_lines[1]
        );
        let status_before = libra_stdout(&["status", "--short"], root);
        assert!(
            status_before.lines().any(|line| line == "UD file1"),
            "expected UD file1 in status --short, got:\n{status_before}"
        );

        assert_cli_success(
            &run_libra_command(&["reset", "--hard"], root),
            "reset --hard after #18",
        );
        assert_cli_success(
            &run_libra_command(&["checkout", "deletion"], root),
            "checkout deletion after #18 reset --hard",
        );
        let status_after = libra_stdout(&["status", "--short"], root);
        assert!(
            !status_after.contains("file1"),
            "AC5: status --short must not mention file1, got:\n{status_after}"
        );
    }
}

// ===========================================================================
// Issue #660 I660-14: `reset --keep` deferred index.save() & failure rollback
// ===========================================================================

fn keep_two_commit_repo() -> (tempfile::TempDir, String, String) {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    fs::write(root.join("file1.txt"), b"v1\n").expect("write v1");
    fs::write(root.join("untouched.txt"), b"base\n").expect("write untouched");
    assert_cli_success(
        &run_libra_command(&["add", "file1.txt", "untouched.txt"], root),
        "add v1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], root),
        "commit v1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    fs::write(root.join("file1.txt"), b"v2\n").expect("write v2");
    assert_cli_success(&run_libra_command(&["add", "file1.txt"], root), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], root),
        "commit v2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    (repo, c1, c2)
}

#[test]
fn reset_keep_preserves_existing_semantics() {
    let (repo, c1, _c2) = keep_two_commit_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["reset", "--keep", &c1], root),
        "reset --keep to c1",
    );
    assert_eq!(
        fs::read(root.join("file1.txt")).expect("read file1.txt"),
        b"v1\n"
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after reset --keep");
    assert!(
        String::from_utf8_lossy(&diff.stdout).trim().is_empty(),
        "expected empty diff-files --name-only after reset --keep, got: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn reset_keep_injected_failure_restores_index() {
    let (repo, c1, c2) = keep_two_commit_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c1], root),
        "reset back to c1",
    );
    let pre_index = fs::read(root.join(".libra/index")).expect("read pre-mutation index");

    let failed = run_libra_command_with_env(
        &["reset", "--keep", &c2],
        root,
        &[("LIBRA_TEST_RESET_FAIL_AFTER_KEEP_WORKTREE", "1")],
    );
    assert!(
        !failed.status.success(),
        "expected injected keep failure to exit non-zero"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        c1
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).expect("read index after failure"),
        pre_index,
        "reset --keep failure must preserve pre-mutation index bytes"
    );
}

#[test]
fn reset_keep_injected_failure_restores_worktree() {
    let (repo, c1, c2) = keep_two_commit_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &c1], root),
        "reset back to c1",
    );
    let pre_file1 = fs::read(root.join("file1.txt")).expect("read pre-mutation file1");
    assert_eq!(pre_file1, b"v1\n");

    let failed = run_libra_command_with_env(
        &["reset", "--keep", &c2],
        root,
        &[("LIBRA_TEST_RESET_FAIL_AFTER_KEEP_WORKTREE", "1")],
    );
    assert!(
        !failed.status.success(),
        "expected injected keep failure to exit non-zero"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        c1
    );
    assert_eq!(
        fs::read(root.join("file1.txt")).expect("read file1 after failure"),
        pre_file1,
        "reset --keep failure must restore pre-mutation worktree content"
    );
}

// ===========================================================================
// Issue #536 RS-03: refuse `--soft`/`--keep` in the middle of a merge
// ===========================================================================

fn rs_f_conflict() -> RsFixture {
    let temp = create_committed_repo_via_cli();
    let root = temp.path().to_path_buf();
    fs::write(root.join("f"), b"base\n").expect("write base f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add base f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &root),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "b1"], &root), "branch b1");

    fs::write(root.join("f"), b"ours\n").expect("write ours f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add ours f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], &root),
        "commit ours",
    );

    assert_cli_success(&run_libra_command(&["switch", "b1"], &root), "switch b1");
    fs::write(root.join("f"), b"theirs\n").expect("write theirs f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add theirs f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], &root),
        "commit theirs",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], &root),
        "switch main",
    );
    let merge = run_libra_command(&["merge", "b1"], &root);
    assert!(!merge.status.success(), "expected merge conflict");
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_clean_merge() -> RsFixture {
    let temp = create_committed_repo_via_cli();
    let root = temp.path().to_path_buf();
    fs::write(root.join("f"), b"base\n").expect("write base f");
    fs::write(root.join("g"), b"base\n").expect("write base g");
    assert_cli_success(&run_libra_command(&["add", "f", "g"], &root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &root),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "b1"], &root), "branch b1");

    fs::write(root.join("f"), b"main-f\n").expect("write main f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add main f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main f", "--no-verify"], &root),
        "commit main f",
    );

    assert_cli_success(&run_libra_command(&["switch", "b1"], &root), "switch b1");
    fs::write(root.join("g"), b"b1-g\n").expect("write b1 g");
    assert_cli_success(&run_libra_command(&["add", "g"], &root), "add b1 g");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "b1 g", "--no-verify"], &root),
        "commit b1 g",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], &root),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--no-commit", "--no-ff", "b1"], &root),
        "clean merge --no-commit --no-ff",
    );
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_pick() -> RsFixture {
    let (temp, first, _second) = seq_conflict_repo();
    let root = temp.path().to_path_buf();
    let code = run_libra_command(&["cherry-pick", &first], &root)
        .status
        .code();
    assert!(
        matches!(code, Some(1 | 128)),
        "cherry-pick conflict expected exit 1 or 128, got {code:?}"
    );
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_multi_pick() -> RsFixture {
    let (temp, first, second) = seq_conflict_repo();
    let root = temp.path().to_path_buf();
    let code = run_libra_command(&["cherry-pick", &first, &second], &root)
        .status
        .code();
    assert!(
        matches!(code, Some(1 | 128)),
        "multi cherry-pick conflict expected exit 1 or 128, got {code:?}"
    );
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_install_unmerged_revert_stages(
    root: &std::path::Path,
    first: &str,
    original_head: &str,
    original_content: &[u8],
) {
    use git_internal::internal::index::{Index, IndexEntry};

    let file = "a.txt";
    let base_blob: ObjectHash =
        super::cherry_pick_test::cp_rev_parse(root, &format!("{first}:{file}"))
            .parse()
            .expect("reverted blob id");
    let ours_blob: ObjectHash =
        super::cherry_pick_test::cp_rev_parse(root, &format!("{original_head}:{file}"))
            .parse()
            .expect("original HEAD blob id");
    let _hash_guard = set_hash_kind_for_test(base_blob.kind());
    let index_path = root.join(".libra/index");
    let mut index = Index::load(&index_path).expect("conflicted revert index");
    for stage in 0..=3 {
        index.remove(file, stage);
    }
    let base_content = run_libra_command(&["cat-file", "-p", &base_blob.to_string()], root);
    assert_cli_success(&base_content, "read reverted blob");
    let base_size = u32::try_from(base_content.stdout.len()).expect("base blob size");
    let ours_size = u32::try_from(original_content.len()).expect("ours blob size");
    for (stage, hash, size) in [(1, base_blob, base_size), (2, ours_blob, ours_size)] {
        let mut entry = IndexEntry::new_from_blob(file.to_string(), hash, size);
        entry.flags.stage = stage;
        index.add(entry);
    }
    index.save(&index_path).expect("unmerged revert fixture");
}

fn rs_f_revert_unmerged() -> RsFixture {
    let (temp, first, _second) = multi_revert_repo();
    let root = temp.path().to_path_buf();
    let original_head = super::cherry_pick_test::cp_rev_parse(&root, "HEAD");
    let original_content = fs::read(root.join("a.txt")).expect("original a.txt");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &first], &root)
            .status
            .code(),
        Some(1)
    );
    rs_install_unmerged_revert_stages(&root, &first, &original_head, &original_content);
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_multi_revert_unmerged() -> RsFixture {
    let (temp, first, second) = multi_revert_repo();
    let root = temp.path().to_path_buf();
    let original_head = super::cherry_pick_test::cp_rev_parse(&root, "HEAD");
    let original_content = fs::read(root.join("a.txt")).expect("original a.txt");
    assert_eq!(
        run_libra_command(&["revert", "--no-edit", &first, &second], &root)
            .status
            .code(),
        Some(1)
    );
    rs_install_unmerged_revert_stages(&root, &first, &original_head, &original_content);
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_unowned() -> RsFixture {
    let fx = rs_f_pick();
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--quit"], &fx.root),
        "cherry-pick --quit",
    );
    fx
}

fn rs_f_corrupt_index_pick() -> RsFixture {
    let fx = rs_f_pick();
    fs::write(fx.root.join(".libra/index"), b"not-an-index").expect("corrupt index");
    fx
}

const RS03_MSG_SOFT: &str = "Cannot do a soft reset in the middle of a merge.";
const RS03_MSG_KEEP: &str = "Cannot do a keep reset in the middle of a merge.";
const RS03_MSG_MERGE_PROBE: &str =
    "failed to read working tree: test-injected merge-state probe failure";

reset_refusal_gates!(
    R rs03_conflict_soft__msg, rs03_conflict_soft__code, rs03_conflict_soft__exit, rs03_conflict_soft__stdout,
      rs03_conflict_soft__head, rs03_conflict_soft__refs, rs03_conflict_soft__reflog, rs03_conflict_soft__index,
      rs03_conflict_soft__merge_state, rs03_conflict_soft__revert_state, rs03_conflict_soft__sequence, rs03_conflict_soft__tree,
      rs03_conflict_soft__json, rs03_conflict_soft__machine_lines, rs03_conflict_soft__machine_json;
    fixture = rs_f_conflict,
    argv = &["reset", "--soft"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_conflict_keep__msg, rs03_conflict_keep__code, rs03_conflict_keep__exit, rs03_conflict_keep__stdout,
      rs03_conflict_keep__head, rs03_conflict_keep__refs, rs03_conflict_keep__reflog, rs03_conflict_keep__index,
      rs03_conflict_keep__merge_state, rs03_conflict_keep__revert_state, rs03_conflict_keep__sequence, rs03_conflict_keep__tree,
      rs03_conflict_keep__json, rs03_conflict_keep__machine_lines, rs03_conflict_keep__machine_json;
    fixture = rs_f_conflict,
    argv = &["reset", "--keep", "HEAD"],
    msg = RS03_MSG_KEEP
);
reset_refusal_gates!(
    R rs03_clean_merge_soft__msg, rs03_clean_merge_soft__code, rs03_clean_merge_soft__exit, rs03_clean_merge_soft__stdout,
      rs03_clean_merge_soft__head, rs03_clean_merge_soft__refs, rs03_clean_merge_soft__reflog, rs03_clean_merge_soft__index,
      rs03_clean_merge_soft__merge_state, rs03_clean_merge_soft__revert_state, rs03_clean_merge_soft__sequence, rs03_clean_merge_soft__tree,
      rs03_clean_merge_soft__json, rs03_clean_merge_soft__machine_lines, rs03_clean_merge_soft__machine_json;
    fixture = rs_f_clean_merge,
    argv = &["reset", "--soft", "HEAD"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_clean_merge_keep__msg, rs03_clean_merge_keep__code, rs03_clean_merge_keep__exit, rs03_clean_merge_keep__stdout,
      rs03_clean_merge_keep__head, rs03_clean_merge_keep__refs, rs03_clean_merge_keep__reflog, rs03_clean_merge_keep__index,
      rs03_clean_merge_keep__merge_state, rs03_clean_merge_keep__revert_state, rs03_clean_merge_keep__sequence, rs03_clean_merge_keep__tree,
      rs03_clean_merge_keep__json, rs03_clean_merge_keep__machine_lines, rs03_clean_merge_keep__machine_json;
    fixture = rs_f_clean_merge,
    argv = &["reset", "--keep", "HEAD"],
    msg = RS03_MSG_KEEP
);
reset_refusal_gates!(
    R rs03_pick_soft__msg, rs03_pick_soft__code, rs03_pick_soft__exit, rs03_pick_soft__stdout,
      rs03_pick_soft__head, rs03_pick_soft__refs, rs03_pick_soft__reflog, rs03_pick_soft__index,
      rs03_pick_soft__merge_state, rs03_pick_soft__revert_state, rs03_pick_soft__sequence, rs03_pick_soft__tree,
      rs03_pick_soft__json, rs03_pick_soft__machine_lines, rs03_pick_soft__machine_json;
    fixture = rs_f_pick,
    argv = &["reset", "--soft", "HEAD~1"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_pick_keep__msg, rs03_pick_keep__code, rs03_pick_keep__exit, rs03_pick_keep__stdout,
      rs03_pick_keep__head, rs03_pick_keep__refs, rs03_pick_keep__reflog, rs03_pick_keep__index,
      rs03_pick_keep__merge_state, rs03_pick_keep__revert_state, rs03_pick_keep__sequence, rs03_pick_keep__tree,
      rs03_pick_keep__json, rs03_pick_keep__machine_lines, rs03_pick_keep__machine_json;
    fixture = rs_f_pick,
    argv = &["reset", "--keep", "HEAD"],
    msg = RS03_MSG_KEEP
);
reset_refusal_gates!(
    R rs03_multi_pick_soft__msg, rs03_multi_pick_soft__code, rs03_multi_pick_soft__exit, rs03_multi_pick_soft__stdout,
      rs03_multi_pick_soft__head, rs03_multi_pick_soft__refs, rs03_multi_pick_soft__reflog, rs03_multi_pick_soft__index,
      rs03_multi_pick_soft__merge_state, rs03_multi_pick_soft__revert_state, rs03_multi_pick_soft__sequence, rs03_multi_pick_soft__tree,
      rs03_multi_pick_soft__json, rs03_multi_pick_soft__machine_lines, rs03_multi_pick_soft__machine_json;
    fixture = rs_f_multi_pick,
    argv = &["reset", "--soft", "HEAD~1"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_revert_soft__msg, rs03_revert_soft__code, rs03_revert_soft__exit, rs03_revert_soft__stdout,
      rs03_revert_soft__head, rs03_revert_soft__refs, rs03_revert_soft__reflog, rs03_revert_soft__index,
      rs03_revert_soft__merge_state, rs03_revert_soft__revert_state, rs03_revert_soft__sequence, rs03_revert_soft__tree,
      rs03_revert_soft__json, rs03_revert_soft__machine_lines, rs03_revert_soft__machine_json;
    fixture = rs_f_revert_unmerged,
    argv = &["reset", "--soft", "HEAD~1"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_multi_revert_soft__msg, rs03_multi_revert_soft__code, rs03_multi_revert_soft__exit, rs03_multi_revert_soft__stdout,
      rs03_multi_revert_soft__head, rs03_multi_revert_soft__refs, rs03_multi_revert_soft__reflog, rs03_multi_revert_soft__index,
      rs03_multi_revert_soft__merge_state, rs03_multi_revert_soft__revert_state, rs03_multi_revert_soft__sequence, rs03_multi_revert_soft__tree,
      rs03_multi_revert_soft__json, rs03_multi_revert_soft__machine_lines, rs03_multi_revert_soft__machine_json;
    fixture = rs_f_multi_revert_unmerged,
    argv = &["reset", "--soft", "HEAD~1"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_unowned_soft__msg, rs03_unowned_soft__code, rs03_unowned_soft__exit, rs03_unowned_soft__stdout,
      rs03_unowned_soft__head, rs03_unowned_soft__refs, rs03_unowned_soft__reflog, rs03_unowned_soft__index,
      rs03_unowned_soft__merge_state, rs03_unowned_soft__revert_state, rs03_unowned_soft__sequence, rs03_unowned_soft__tree,
      rs03_unowned_soft__json, rs03_unowned_soft__machine_lines, rs03_unowned_soft__machine_json;
    fixture = rs_f_unowned,
    argv = &["reset", "--soft", "HEAD"],
    msg = RS03_MSG_SOFT
);
reset_refusal_gates!(
    R rs03_unowned_keep__msg, rs03_unowned_keep__code, rs03_unowned_keep__exit, rs03_unowned_keep__stdout,
      rs03_unowned_keep__head, rs03_unowned_keep__refs, rs03_unowned_keep__reflog, rs03_unowned_keep__index,
      rs03_unowned_keep__merge_state, rs03_unowned_keep__revert_state, rs03_unowned_keep__sequence, rs03_unowned_keep__tree,
      rs03_unowned_keep__json, rs03_unowned_keep__machine_lines, rs03_unowned_keep__machine_json;
    fixture = rs_f_unowned,
    argv = &["reset", "--keep", "HEAD"],
    msg = RS03_MSG_KEEP
);
reset_refusal_gates!(
    I rs03_corrupt_index_soft__code, rs03_corrupt_index_soft__exit, rs03_corrupt_index_soft__stdout,
      rs03_corrupt_index_soft__head, rs03_corrupt_index_soft__refs, rs03_corrupt_index_soft__reflog,
      rs03_corrupt_index_soft__index, rs03_corrupt_index_soft__merge_state, rs03_corrupt_index_soft__revert_state,
      rs03_corrupt_index_soft__sequence, rs03_corrupt_index_soft__tree;
    fixture = rs_f_corrupt_index_pick,
    argv = &["reset", "--soft", "HEAD~1"]
);
reset_refusal_gates!(
    F rs03_merge_probe_fails__msg, rs03_merge_probe_fails__code, rs03_merge_probe_fails__exit, rs03_merge_probe_fails__stdout,
      rs03_merge_probe_fails__head, rs03_merge_probe_fails__refs, rs03_merge_probe_fails__reflog,
      rs03_merge_probe_fails__index, rs03_merge_probe_fails__merge_state, rs03_merge_probe_fails__revert_state,
      rs03_merge_probe_fails__sequence, rs03_merge_probe_fails__tree;
    fixture = rs_f_conflict,
    argv = &["reset", "--soft"],
    envs = &[("LIBRA_TEST_RESET_FAIL_MERGE_STATE_PROBE", "1")],
    msg = RS03_MSG_MERGE_PROBE
);

#[test]
fn rs03_multi_pick_abort_usable() {
    let fx = rs_f_multi_pick();
    let refused = run_libra_command(&["reset", "--soft", "HEAD~1"], &fx.root);
    assert_eq!(refused.status.code(), Some(128));
    assert_cli_success(
        &run_libra_command(&["cherry-pick", "--abort"], &fx.root),
        "cherry-pick --abort after refused reset --soft",
    );
}

#[test]
fn rs03_multi_revert_abort_usable() {
    let fx = rs_f_multi_revert_unmerged();
    let refused = run_libra_command(&["reset", "--soft", "HEAD~1"], &fx.root);
    assert_eq!(refused.status.code(), Some(128));
    assert_cli_success(
        &run_libra_command(&["revert", "--abort"], &fx.root),
        "revert --abort after refused reset --soft",
    );
}

// ===========================================================================
// Issue #536 RS-04: `--merge` resets unmerged paths to target (ADR-RS-05)
// ===========================================================================

const RS04_INJECTED_MSG: &str = "fatal: failed to restore working tree: test-injected failure after 1 guarded worktree update(s)";

fn rs_f_ud() -> RsFixture {
    let temp = create_committed_repo_via_cli();
    let root = temp.path().to_path_buf();
    fs::write(root.join("f"), b"base\n").expect("write base f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add base f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &root),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "side"], &root),
        "branch side",
    );

    fs::write(root.join("f"), b"ours\n").expect("write ours f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add ours f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], &root),
        "commit ours",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "side"], &root),
        "switch side",
    );
    assert_cli_success(&run_libra_command(&["rm", "f"], &root), "rm f on side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete f", "--no-verify"], &root),
        "commit delete f",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], &root),
        "switch main",
    );
    let merge = run_libra_command(&["merge", "side"], &root);
    assert!(!merge.status.success(), "expected UD merge conflict");
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_aa() -> RsFixture {
    let temp = create_committed_repo_via_cli();
    let root = temp.path().to_path_buf();
    fs::write(root.join("g"), b"g\n").expect("write g");
    fs::write(root.join("u"), b"u\n").expect("write u");
    assert_cli_success(&run_libra_command(&["add", "g", "u"], &root), "add g u");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &root),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "side"], &root),
        "branch side",
    );

    fs::write(root.join("f"), b"ours\n").expect("write ours f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add ours f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], &root),
        "commit ours",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "side"], &root),
        "switch side",
    );
    fs::write(root.join("f"), b"theirs\n").expect("write theirs f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add theirs f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], &root),
        "commit theirs",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], &root),
        "switch main",
    );
    let merge = run_libra_command(&["merge", "side"], &root);
    assert!(!merge.status.success(), "expected AA merge conflict");
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

fn rs_f_du() -> RsFixture {
    let temp = create_committed_repo_via_cli();
    let root = temp.path().to_path_buf();
    fs::write(root.join("f"), b"base\n").expect("write base f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add base f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &root),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "side"], &root),
        "branch side",
    );

    assert_cli_success(&run_libra_command(&["rm", "f"], &root), "rm f on main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "delete f", "--no-verify"], &root),
        "commit delete f",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "side"], &root),
        "switch side",
    );
    fs::write(root.join("f"), b"theirs\n").expect("write theirs f");
    assert_cli_success(&run_libra_command(&["add", "f"], &root), "add theirs f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], &root),
        "commit theirs",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "main"], &root),
        "switch main",
    );
    let merge = run_libra_command(&["merge", "side"], &root);
    assert!(!merge.status.success(), "expected DU merge conflict");
    RsFixture {
        _temp: temp,
        _extra: None,
        root,
        bare: false,
        one: String::new(),
        two: String::new(),
    }
}

#[derive(Clone, Copy)]
enum RsManualKind {
    #[cfg(unix)]
    Exec,
    #[cfg(unix)]
    Link,
    #[cfg(unix)]
    Dirlink,
    Missing,
}

fn rs_f_unmerged_manual(kind: RsManualKind) -> RsFixture {
    use git_internal::internal::index::{Index, IndexEntry};

    let fx = rs_f_lin();
    let root = &fx.root;
    let blob_id: ObjectHash = libra_stdout(&["rev-parse", "HEAD:file2"], root)
        .trim()
        .parse()
        .expect("HEAD:file2 blob id");
    let content = run_libra_command(&["cat-file", "-p", &blob_id.to_string()], root);
    assert_cli_success(&content, "cat-file HEAD:file2");
    let size = u32::try_from(content.stdout.len()).expect("file2 size");

    let _hash_guard = set_hash_kind_for_test(blob_id.kind());
    let index_path = root.join(".libra/index");
    let mut index = Index::load(&index_path).expect("load F-LIN index");
    for stage in 0..=3 {
        index.remove("file2", stage);
    }
    for stage in [1, 2] {
        let mut entry = IndexEntry::new_from_blob("file2".to_string(), blob_id, size);
        entry.flags.stage = stage;
        index.add(entry);
    }
    index.save(&index_path).expect("save unmerged manual index");

    let target = root.join("file2");
    let _ = fs::remove_file(&target);
    match kind {
        #[cfg(unix)]
        RsManualKind::Exec => {
            use std::os::unix::fs::PermissionsExt;
            fs::write(&target, b"exec\n").expect("write exec file2");
            fs::set_permissions(&target, fs::Permissions::from_mode(0o755))
                .expect("chmod 0755 file2");
        }
        #[cfg(unix)]
        RsManualKind::Link => {
            std::os::unix::fs::symlink("file1", &target).expect("symlink file2 -> file1");
        }
        #[cfg(unix)]
        RsManualKind::Dirlink => {
            let dirx = root.join("dirx");
            fs::create_dir_all(&dirx).expect("mkdir dirx");
            fs::write(dirx.join("keep"), b"keep\n").expect("write dirx/keep");
            std::os::unix::fs::symlink("dirx", &target).expect("symlink file2 -> dirx");
        }
        RsManualKind::Missing => {}
    }
    fx
}

fn rs04_list_sequence_records(
    root: &std::path::Path,
) -> Vec<libra::storage::git_state_store::SequenceStateRecord> {
    let dir = root.join(".libra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");
    runtime.block_on(async {
        let store = libra::storage::runtime::open_git_state_store_read_only(&dir)
            .await
            .expect("open git state store read-only");
        store
            .list_sequence_states()
            .await
            .expect("list sequence_state")
    })
}

fn rs04_run_injected_merge_head(root: &std::path::Path) -> std::process::Output {
    run_libra_command_with_env(
        &["reset", "--merge", "HEAD"],
        root,
        &[("LIBRA_TEST_RESET_FAIL_AFTER_GUARDED_WORKTREE", "1")],
    )
}

#[test]
fn rs04_conflict_head_clears_stages() {
    let fx = rs_f_conflict();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD",
    );
    let stages = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert_cli_success(&stages, "ls-files --unmerged");
    assert!(stages.stdout.is_empty());
}

#[test]
fn rs04_conflict_head_restores_file() {
    let fx = rs_f_conflict();
    let expected = run_libra_command(&["cat-file", "-p", "HEAD:f"], &fx.root);
    assert_cli_success(&expected, "cat-file -p HEAD:f");
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD",
    );
    assert_eq!(
        fs::read(fx.root.join("f")).expect("read f"),
        expected.stdout
    );
}

#[test]
fn rs04_conflict_parent_index_tree() {
    let fx = rs_f_conflict();
    let expected_tree = libra_stdout(&["rev-parse", "HEAD^^{tree}"], &fx.root)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD^"], &fx.root),
        "reset --merge HEAD^",
    );
    let actual_tree = libra_stdout(&["write-tree"], &fx.root).trim().to_string();
    assert_eq!(actual_tree, expected_tree);
}

#[test]
fn rs04_modify_delete_restored() {
    let fx = rs_f_ud();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on UD",
    );
    assert_eq!(fs::read(fx.root.join("f")).expect("read f"), b"ours\n");
}

#[test]
fn rs04_add_add_removed() {
    let fx = rs_f_aa();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD^"], &fx.root),
        "reset --merge HEAD^ on AA",
    );
    assert!(!fx.root.join("f").exists());
}

#[test]
fn rs04_deleted_by_us_removed() {
    let fx = rs_f_du();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on DU",
    );
    assert!(!fx.root.join("f").exists());
}

#[test]
fn rs04_deleted_by_us_stages_cleared() {
    let fx = rs_f_du();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on DU",
    );
    let stages = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert_cli_success(&stages, "ls-files --unmerged");
    assert!(stages.stdout.is_empty());
}

#[test]
fn rs04_unrelated_change_kept() {
    let fx = rs_f_aa();
    let u_path = fx.root.join("u");
    let mut u_bytes = fs::read(&u_path).expect("read u");
    u_bytes.extend_from_slice(b"dirty\n");
    fs::write(&u_path, &u_bytes).expect("write dirty u");

    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD^"], &fx.root),
        "reset --merge HEAD^",
    );
    assert_eq!(fs::read(&u_path).expect("read u after"), u_bytes);
}

#[test]
fn rs04_pick_single_concluded() {
    let fx = rs_f_pick();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on F-PICK",
    );
    assert!(rs04_list_sequence_records(&fx.root).is_empty());
}

#[test]
fn rs04_pick_multi_marked() {
    let fx = rs_f_multi_pick();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on F-MULTI-PICK",
    );
    let rows = rs04_list_sequence_records(&fx.root);
    assert_eq!(rows.len(), 1, "expected 1 sequence_state row, got {rows:?}");
    let payload: serde_json::Value =
        serde_json::from_str(&rows[0].payload).expect("parse sequence_state payload");
    assert_eq!(payload["stop_concluded"], serde_json::Value::Bool(true));
}

#[test]
fn rs04_revert_single_concluded() {
    let fx = rs_f_revert_unmerged();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on F-REVERT-UNMERGED",
    );
    assert!(!fx.root.join(".libra/revert-state.json").exists());
}

#[test]
fn rs04_revert_multi_marked() {
    let fx = rs_f_multi_revert_unmerged();
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on F-MULTI-REVERT-UNMERGED",
    );
    let raw = fs::read_to_string(fx.root.join(".libra/revert-state.json"))
        .expect("read revert-state.json");
    let state: serde_json::Value = serde_json::from_str(&raw).expect("parse revert-state.json");
    assert_eq!(state["stop_concluded"], serde_json::Value::Bool(true));
}

#[test]
fn rs04_rollback_reached() {
    let fx = rs_f_conflict();
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().next().unwrap_or(""), RS04_INJECTED_MSG);
}

#[test]
fn rs04_rollback_keeps_markers() {
    let fx = rs_f_conflict();
    let before = fs::read(fx.root.join("f")).expect("read conflict markers");
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    assert_eq!(
        fs::read(fx.root.join("f")).expect("read f after rollback"),
        before
    );
}

#[test]
fn rs04_rollback_keeps_stages() {
    let fx = rs_f_conflict();
    let before = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert_cli_success(&before, "ls-files --unmerged before");
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let after = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert_cli_success(&after, "ls-files --unmerged after");
    assert_eq!(after.stdout, before.stdout);
}

#[cfg(unix)]
#[test]
fn rs04_exec_rollback_reached() {
    let fx = rs_f_unmerged_manual(RsManualKind::Exec);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().next().unwrap_or(""), RS04_INJECTED_MSG);
}

#[cfg(unix)]
#[test]
fn rs04_exec_rollback_is_file() {
    let fx = rs_f_unmerged_manual(RsManualKind::Exec);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let meta = fs::symlink_metadata(fx.root.join("file2")).expect("stat file2");
    assert!(meta.is_file() && !meta.file_type().is_symlink() && !meta.is_dir());
}

#[cfg(unix)]
#[test]
fn rs04_exec_rollback_exec_bit() {
    use std::os::unix::fs::PermissionsExt;
    let fx = rs_f_unmerged_manual(RsManualKind::Exec);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let meta = fs::symlink_metadata(fx.root.join("file2")).expect("stat file2");
    assert_ne!(
        meta.permissions().mode() & 0o100,
        0,
        "owner exec bit must stay set"
    );
}

#[cfg(unix)]
#[test]
fn rs04_symlink_rollback_reached() {
    let fx = rs_f_unmerged_manual(RsManualKind::Link);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().next().unwrap_or(""), RS04_INJECTED_MSG);
}

#[cfg(unix)]
#[test]
fn rs04_symlink_rollback_is_symlink() {
    let fx = rs_f_unmerged_manual(RsManualKind::Link);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let meta = fs::symlink_metadata(fx.root.join("file2")).expect("stat file2");
    assert!(meta.file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn rs04_symlink_rollback_target() {
    let fx = rs_f_unmerged_manual(RsManualKind::Link);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_link(fx.root.join("file2")).expect("readlink file2"),
        std::path::PathBuf::from("file1")
    );
}

#[test]
fn rs04_missing_rollback_reached() {
    let fx = rs_f_unmerged_manual(RsManualKind::Missing);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().next().unwrap_or(""), RS04_INJECTED_MSG);
}

#[test]
fn rs04_missing_rollback_absent() {
    let fx = rs_f_unmerged_manual(RsManualKind::Missing);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    assert!(fs::symlink_metadata(fx.root.join("file2")).is_err());
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_replaced_is_file() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on dirlink",
    );
    let meta = fs::symlink_metadata(fx.root.join("file2")).expect("stat file2");
    assert!(meta.is_file() && !meta.file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_replaced_content() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    let expected = run_libra_command(&["cat-file", "-p", "HEAD:file2"], &fx.root);
    assert_cli_success(&expected, "cat-file -p HEAD:file2");
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on dirlink",
    );
    assert_eq!(
        fs::read(fx.root.join("file2")).expect("read file2"),
        expected.stdout
    );
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_referent_kept() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], &fx.root),
        "reset --merge HEAD on dirlink",
    );
    assert_eq!(
        fs::read(fx.root.join("dirx/keep")).expect("read dirx/keep"),
        b"keep\n"
    );
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_rollback_reached() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().next().unwrap_or(""), RS04_INJECTED_MSG);
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_rollback_is_symlink() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    let meta = fs::symlink_metadata(fx.root.join("file2")).expect("stat file2");
    assert!(meta.file_type().is_symlink());
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_rollback_target() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    assert_eq!(
        fs::read_link(fx.root.join("file2")).expect("readlink file2"),
        std::path::PathBuf::from("dirx")
    );
}

#[cfg(unix)]
#[test]
fn rs04_dirlink_rollback_referent_kept() {
    let fx = rs_f_unmerged_manual(RsManualKind::Dirlink);
    let out = rs04_run_injected_merge_head(&fx.root);
    assert!(!out.status.success());
    assert_eq!(
        fs::read(fx.root.join("dirx/keep")).expect("read dirx/keep"),
        b"keep\n"
    );
}

// ===========================================================================
// WC-11a (ADR-WC-02): `reset --hard` concurrency protection & crash recovery
// ===========================================================================

struct Wc11aFixture {
    _repo: tempfile::TempDir,
    _home: tempfile::TempDir,
    root: std::path::PathBuf,
    home: std::path::PathBuf,
}

impl Wc11aFixture {
    fn run(&self, args: &[&str], extra_envs: &[(&str, &str)]) -> std::process::Output {
        let global_db = self.home.join("global-config.db");
        let system_db = self.home.join("system-config.db");
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.current_dir(&self.root)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1")
            .args(args);
        for (k, v) in extra_envs {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn isolated libra binary")
    }

    fn run_ok(&self, args: &[&str], extra_envs: &[(&str, &str)], label: &str) -> String {
        let out = self.run(args, extra_envs);
        assert_cli_success(&out, label);
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn pinned_scope(&self) -> libra::internal::operation::PinnedRequestScope {
        let gitdir = self.root.join(".libra");
        libra::internal::operation::PinnedRequestScope {
            workdir: self.root.clone(),
            gitdir: gitdir.clone(),
            storage: gitdir,
            worktree_root: self.root.clone(),
            scope: libra::internal::worktree_scope::WorktreeScope::Main,
        }
    }

    fn latest_recovery_uuid(&self) -> String {
        let manifests =
            libra::internal::worktree_io::recovery::list_manifests(&self.root.join(".libra"))
                .expect("list recovery manifests");
        assert!(
            !manifests.is_empty(),
            "expected at least one reset-recovery manifest under .libra/info/reset-recovery"
        );
        manifests
            .into_iter()
            .max_by_key(|(_, m)| m.created_at_ms)
            .expect("latest manifest")
            .1
            .op_uuid
    }

    fn backup_files(&self, uuid: &str) -> Vec<std::path::PathBuf> {
        let dir =
            libra::internal::worktree_io::recovery::backups_dir(&self.root.join(".libra"), uuid);
        let mut files: Vec<std::path::PathBuf> = fs::read_dir(&dir)
            .map(|rd| rd.filter_map(Result::ok).map(|e| e.path()).collect())
            .unwrap_or_default();
        files.sort();
        files
    }
}

fn wc11a_du_conflict_fixture() -> Wc11aFixture {
    let repo = tempdir().expect("wc11a repo tempdir");
    let home = tempdir().expect("wc11a home tempdir");
    let fx = Wc11aFixture {
        root: repo.path().to_path_buf(),
        home: home.path().to_path_buf(),
        _repo: repo,
        _home: home,
    };
    fx.run_ok(&["init"], &[], "init");
    fx.run_ok(&["config", "user.name", "Test User"], &[], "set user.name");
    fx.run_ok(
        &["config", "user.email", "test@example.com"],
        &[],
        "set user.email",
    );
    fs::write(fx.root.join("keep.txt"), b"keep-v1\n").expect("write keep.txt");
    fs::write(fx.root.join("file1"), b"base-file1\n").expect("write file1");
    fx.run_ok(&["add", "keep.txt", "file1"], &[], "add base");
    fx.run_ok(&["commit", "--no-verify", "-m", "base"], &[], "commit base");

    fx.run_ok(&["branch", "side"], &[], "branch side");
    fx.run_ok(&["rm", "file1"], &[], "rm file1 on main");
    fx.run_ok(
        &["commit", "--no-verify", "-m", "delete file1"],
        &[],
        "commit delete file1",
    );

    fx.run_ok(&["switch", "side"], &[], "switch side");
    fs::write(fx.root.join("file1"), b"theirs-file1\n").expect("write theirs file1");
    fx.run_ok(&["add", "file1"], &[], "add theirs file1");
    fx.run_ok(
        &["commit", "--no-verify", "-m", "modify file1"],
        &[],
        "commit modify file1",
    );

    fx.run_ok(&["switch", "main"], &[], "switch main");
    let merge = fx.run(&["merge", "side"], &[]);
    assert!(!merge.status.success(), "expected DU merge conflict");
    assert!(
        fx.root.join("file1").exists(),
        "DU fixture must leave conflicted file1 in worktree"
    );
    fx
}

fn wc11a_two_commit_fixture() -> (Wc11aFixture, String, String) {
    let repo = tempdir().expect("wc11a two-commit repo");
    let home = tempdir().expect("wc11a two-commit home");
    let fx = Wc11aFixture {
        root: repo.path().to_path_buf(),
        home: home.path().to_path_buf(),
        _repo: repo,
        _home: home,
    };
    fx.run_ok(&["init"], &[], "init");
    fx.run_ok(&["config", "user.name", "Test User"], &[], "set user.name");
    fx.run_ok(
        &["config", "user.email", "test@example.com"],
        &[],
        "set user.email",
    );
    fs::write(fx.root.join("keep.txt"), b"v1\n").expect("write v1");
    fx.run_ok(&["add", "keep.txt"], &[], "add v1");
    fx.run_ok(&["commit", "--no-verify", "-m", "c1"], &[], "commit c1");
    let c1 = fx
        .run_ok(&["rev-parse", "HEAD"], &[], "rev-parse c1")
        .trim()
        .to_string();

    fs::write(fx.root.join("keep.txt"), b"v2\n").expect("write v2");
    fx.run_ok(&["add", "keep.txt"], &[], "add v2");
    fx.run_ok(&["commit", "--no-verify", "-m", "c2"], &[], "commit c2");
    let c2 = fx
        .run_ok(&["rev-parse", "HEAD"], &[], "rev-parse c2")
        .trim()
        .to_string();
    (fx, c1, c2)
}

#[test]
fn reset_hard_io_failure_rolls_back_index_ref_and_worktree() {
    use libra::internal::worktree_io::recovery::RecoveryOutcomeKind;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");

    // Pre-commit crash stages: must roll back to pre-reset HEAD/index/worktree
    // and converge outer_op_id so `op doctor` has no `unfinished-journal`.
    for stage in ["intent", "backed_up", "installed", "before_txn_commit"] {
        let fx = wc11a_du_conflict_fixture();
        let before_head = fx
            .run_ok(&["rev-parse", "HEAD"], &[], "head before")
            .trim()
            .to_string();
        let before_file1 = fs::read(fx.root.join("file1")).expect("read file1 before");
        let before_unmerged = fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged before");
        assert!(!before_unmerged.is_empty());

        let crash = fx.run(
            &["reset", "--hard"],
            &[("LIBRA_TEST_RESET_FAILPOINT", stage)],
        );
        assert_eq!(
            crash.status.code(),
            Some(137),
            "stage {stage}: expected simulated kill exit 137, stderr={}",
            String::from_utf8_lossy(&crash.stderr)
        );
        let uuid = fx.latest_recovery_uuid();

        // ScopeLease lock-held secondary check: concurrent write command must
        // fail closed with LBR-CONFLICT-002 while recovery is incomplete.
        let blocked = fx.run(&["add", "keep.txt"], &[]);
        assert_eq!(
            blocked.status.code(),
            Some(128),
            "stage {stage}: expected blocked write exit 128, stderr={}",
            String::from_utf8_lossy(&blocked.stderr)
        );
        let (_, report) = parse_cli_error_stderr(&blocked.stderr);
        assert_eq!(
            report.error_code, "LBR-CONFLICT-002",
            "stage {stage}: expected LBR-CONFLICT-002 from ScopeLease check"
        );

        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .unwrap_or_else(|e| panic!("recover after {stage} failed: {e}"));
        assert_eq!(
            rec.outcome,
            RecoveryOutcomeKind::RolledBack,
            "stage {stage}"
        );
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head after").trim(),
            before_head,
            "stage {stage}: HEAD must be preserved"
        );
        assert_eq!(
            fs::read(fx.root.join("file1")).expect("file1 restored"),
            before_file1,
            "stage {stage}: conflicted file1 must be restored"
        );
        assert_eq!(
            fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged after"),
            before_unmerged,
            "stage {stage}: unmerged index stages must be restored"
        );

        let doctor = fx.run_ok(&["op", "doctor"], &[], "op doctor after rollback recovery");
        assert!(
            !doctor.contains("unfinished-journal"),
            "stage {stage}: op doctor must not report unfinished-journal, got:\n{doctor}"
        );
    }

    // Post-commit crash stages: authoritative journal receipt proves commit,
    // so reopen must converge to Committed and clear conflicted file/stages.
    for stage in ["after_txn_commit", "committed"] {
        let fx = wc11a_du_conflict_fixture();
        let before_head = fx
            .run_ok(&["rev-parse", "HEAD"], &[], "head before")
            .trim()
            .to_string();

        let crash = fx.run(
            &["reset", "--hard"],
            &[("LIBRA_TEST_RESET_FAILPOINT", stage)],
        );
        assert_eq!(
            crash.status.code(),
            Some(137),
            "stage {stage}: expected simulated kill exit 137"
        );
        let uuid = fx.latest_recovery_uuid();

        if stage == "after_txn_commit" {
            let blocked = fx.run(&["add", "keep.txt"], &[]);
            assert_eq!(blocked.status.code(), Some(128));
            let (_, report) = parse_cli_error_stderr(&blocked.stderr);
            assert_eq!(report.error_code, "LBR-CONFLICT-002");
        }

        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .unwrap_or_else(|e| panic!("recover after {stage} failed: {e}"));
        assert_eq!(rec.outcome, RecoveryOutcomeKind::Committed, "stage {stage}");
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head after").trim(),
            before_head
        );
        assert!(
            !fx.root.join("file1").exists(),
            "stage {stage}: file1 cleared"
        );
        assert!(
            fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged after")
                .is_empty(),
            "stage {stage}: unmerged stages cleared"
        );

        let doctor = fx.run_ok(&["op", "doctor"], &[], "op doctor after commit recovery");
        assert!(
            !doctor.contains("unfinished-journal"),
            "stage {stage}: op doctor must not report unfinished-journal, got:\n{doctor}"
        );
    }

    // Crash/reopen idempotency on `rolled_back` phase: once rolled back,
    // re-running recovery is idempotent and preserves backups.
    {
        let fx = wc11a_du_conflict_fixture();
        let crash = fx.run(
            &["reset", "--hard"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "before_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        let scope = fx.pinned_scope();
        let first = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("first rollback recovery");
        assert_eq!(first.outcome, RecoveryOutcomeKind::RolledBack);
        let second = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("second idempotent recovery");
        assert_eq!(second.outcome, RecoveryOutcomeKind::RolledBack);
        assert!(
            !fx.backup_files(&uuid).is_empty(),
            "backups must remain preserved"
        );
    }
}

#[test]
fn reset_hard_concurrent_edit_and_kill_recovery() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");

    // AC1 & AC2 (in-place concurrent edit): fail closed, preserve concurrent
    // write at original path AND original bytes in quarantined backup.
    {
        let fx = wc11a_du_conflict_fixture();
        let orig_bytes = fs::read(fx.root.join("file1")).expect("orig file1");
        let before_head = fx.run_ok(&["rev-parse", "HEAD"], &[], "head before");
        let before_unmerged = fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged before");

        let out = fx.run(
            &["reset", "--hard"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "concurrent_edit")],
        );
        assert_eq!(out.status.code(), Some(128));
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-002");
        assert!(
            stderr.contains("file1"),
            "stderr must name conflicted path: {stderr}"
        );
        assert!(
            stderr.contains("backups"),
            "stderr must report backup location: {stderr}"
        );

        assert_eq!(
            fs::read(fx.root.join("file1")).expect("concurrent bytes preserved"),
            b"concurrent-in-place-edit\n"
        );
        let uuid = fx.latest_recovery_uuid();
        let backups = fx.backup_files(&uuid);
        assert!(
            backups
                .iter()
                .any(|p| fs::read(p).ok().as_deref() == Some(orig_bytes.as_slice())),
            "AC2: quarantined backup must preserve original file1 bytes, got {backups:?}"
        );
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head unchanged"),
            before_head
        );
        assert_eq!(
            fx.run_ok(&["ls-files", "--unmerged"], &[], "index unchanged"),
            before_unmerged
        );
    }

    // AC2 (delete + recreate at path): fail closed, preserve recreated file at
    // original path AND original bytes in quarantined backup.
    {
        let fx = wc11a_du_conflict_fixture();
        let orig_bytes = fs::read(fx.root.join("file1")).expect("orig file1");
        let before_head = fx.run_ok(&["rev-parse", "HEAD"], &[], "head before");
        let before_unmerged = fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged before");

        let out = fx.run(
            &["reset", "--hard"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "path_recreate")],
        );
        assert_eq!(out.status.code(), Some(128));
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CONFLICT-002");
        assert!(
            stderr.contains("file1"),
            "stderr must name conflicted path: {stderr}"
        );
        assert!(
            stderr.contains("backups"),
            "stderr must report backup location: {stderr}"
        );

        assert_eq!(
            fs::read(fx.root.join("file1")).expect("recreated bytes preserved"),
            b"recreated-path-content\n"
        );
        let uuid = fx.latest_recovery_uuid();
        let backups = fx.backup_files(&uuid);
        assert!(
            backups
                .iter()
                .any(|p| fs::read(p).ok().as_deref() == Some(orig_bytes.as_slice())),
            "AC2: quarantined backup must preserve original file1 bytes, got {backups:?}"
        );
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head unchanged"),
            before_head
        );
        assert_eq!(
            fx.run_ok(&["ls-files", "--unmerged"], &[], "index unchanged"),
            before_unmerged
        );
    }

    // AC5: backups survive commit & reopen and are deleted ONLY after explicit
    // per-UUID, per-path confirmation.
    {
        let fx = wc11a_du_conflict_fixture();
        fx.run_ok(&["reset", "--hard"], &[], "clean reset --hard");
        assert!(!fx.root.join("file1").exists());
        let uuid = fx.latest_recovery_uuid();
        let before_confirm = fx.backup_files(&uuid);
        assert!(
            before_confirm.len() >= 2,
            "AC5: expected index + file1 backups preserved, got {before_confirm:?}"
        );

        let scope = fx.pinned_scope();
        let _ = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("idempotent reopen preserves backups");
        assert_eq!(
            fx.backup_files(&uuid),
            before_confirm,
            "AC5: reopen must not delete unconfirmed backups"
        );

        let removed = runtime
            .block_on(libra::command::reset::confirm_reset_hard_backup(
                &scope, &uuid, "file1",
            ))
            .expect("explicit per-path confirm removes file1 backup");
        assert!(!removed.exists());
        let after_confirm = fx.backup_files(&uuid);
        assert_eq!(
            after_confirm.len(),
            before_confirm.len() - 1,
            "AC5: only confirmed path backup should be removed"
        );
    }
}

#[test]
fn reset_hard_installed_edit_and_commit_marker_recovery() {
    use libra::internal::worktree_io::recovery::RecoveryOutcomeKind;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");

    // AC3: `reset --hard HEAD` (target == old_oid) before_txn_commit vs after_txn_commit.
    {
        let fx = wc11a_du_conflict_fixture();
        let orig_file1 = fs::read(fx.root.join("file1")).expect("orig file1");
        let crash = fx.run(
            &["reset", "--hard", "HEAD"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "before_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("AC3(i) recover before_txn_commit");
        assert_eq!(rec.outcome, RecoveryOutcomeKind::RolledBack);
        assert_eq!(
            fs::read(fx.root.join("file1")).expect("file1 restored"),
            orig_file1
        );
        assert!(
            !fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged")
                .is_empty()
        );
        assert!(
            !fx.backup_files(&uuid).is_empty(),
            "AC3(i): backups preserved"
        );
    }
    {
        let fx = wc11a_du_conflict_fixture();
        let crash = fx.run(
            &["reset", "--hard", "HEAD"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "after_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("AC3(ii) recover after_txn_commit");
        assert_eq!(rec.outcome, RecoveryOutcomeKind::Committed);
        assert!(!fx.root.join("file1").exists());
        assert!(
            fx.run_ok(&["ls-files", "--unmerged"], &[], "unmerged")
                .is_empty()
        );
        assert!(
            !fx.backup_files(&uuid).is_empty(),
            "AC3(ii): backups preserved"
        );
    }

    // AC6: old open FD continues writing to quarantined inode after final comparison.
    {
        let (fx, _c1, _c2) = wc11a_two_commit_fixture();
        fs::write(fx.root.join("keep.txt"), b"dirty-before-reset\n").expect("dirty keep.txt");
        fx.run_ok(
            &["reset", "--hard", "HEAD"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "fd_post_write")],
            "reset --hard HEAD with fd_post_write",
        );
        assert_eq!(
            fs::read(fx.root.join("keep.txt")).expect("current keep.txt"),
            b"v2\n",
            "AC6: installed worktree content must be preserved"
        );
        let uuid = fx.latest_recovery_uuid();
        let backups = fx.backup_files(&uuid);
        let has_fd_write = backups.iter().any(|p| {
            fs::read_to_string(p)
                .ok()
                .is_some_and(|s| s.contains("late-fd-write-after-compare"))
        });
        assert!(
            has_fd_write,
            "AC6: quarantined backup must preserve late write from old FD, backups={backups:?}"
        );
    }

    // AC7: atomic single-transaction ref CAS + journal + reflog rollback on
    // branch and detached HEAD for stale_ref, journal_write_fail, reflog_write_fail.
    for detached in [false, true] {
        for failpoint in ["stale_ref", "journal_write_fail", "reflog_write_fail"] {
            let (fx, _c1, c2) = wc11a_two_commit_fixture();
            if detached {
                fx.run_ok(&["checkout", "--detach", &c2], &[], "detach HEAD");
            }
            let before_head = fx.run_ok(&["rev-parse", "HEAD"], &[], "head before");
            let before_reflog = fx.run_ok(&["reflog", "show", "HEAD"], &[], "reflog before");

            let out = fx.run(
                &["reset", "--hard", "HEAD~1"],
                &[("LIBRA_TEST_RESET_FAILPOINT", failpoint)],
            );
            assert!(
                !out.status.success(),
                "AC7 detached={detached} failpoint={failpoint}: expected failure"
            );
            assert_eq!(
                fx.run_ok(&["rev-parse", "HEAD"], &[], "head unchanged"),
                before_head,
                "AC7 detached={detached} failpoint={failpoint}: HEAD must stay unchanged"
            );
            assert_eq!(
                fx.run_ok(&["reflog", "show", "HEAD"], &[], "reflog unchanged"),
                before_reflog,
                "AC7 detached={detached} failpoint={failpoint}: reflog must stay unchanged"
            );
            let uuid = fx.latest_recovery_uuid();
            let scope = fx.pinned_scope();
            let receipt = runtime
                .block_on(
                    libra::internal::worktree_io::recovery::check_commit_journal_receipt(
                        &scope, &uuid,
                    ),
                )
                .expect("query journal receipt");
            assert!(
                receipt.is_none(),
                "AC7 detached={detached} failpoint={failpoint}: journal receipt must NOT be committed"
            );
            assert_eq!(
                fs::read(fx.root.join("keep.txt")).expect("worktree rolled back"),
                b"v2\n",
                "AC7 detached={detached} failpoint={failpoint}: worktree must roll back"
            );
        }
    }

    // AC8: after commit receipt lands (`after_txn_commit`), ref is moved
    // externally -> reopen must report LBR-CONFLICT-002 (exit 128), keep
    // external ref, and keep backups.
    {
        let (fx, c1, c2) = wc11a_two_commit_fixture();
        let crash = fx.run(
            &["reset", "--hard", "HEAD~1"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "after_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        assert_eq!(
            fx.run_ok(&["rev-parse", "main"], &[], "main committed to c1")
                .trim(),
            c1
        );

        // Externally move `main` back to `c2` using the test bypass seam.
        fx.run_ok(
            &["update-ref", "refs/heads/main", &c2],
            &[("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD", "1")],
            "external ref move to c2",
        );

        let scope = fx.pinned_scope();
        let err = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect_err("AC8: external ref conflict must fail recovery");
        assert_eq!(
            err.stable_code(),
            libra::utils::error::StableErrorCode::ConflictOperationBlocked,
            "AC8: expected LBR-CONFLICT-002, got {err:?}"
        );
        assert_eq!(err.exit_code(), 128, "AC8: expected exit code 128");
        assert_eq!(
            fx.run_ok(&["rev-parse", "main"], &[], "external ref kept")
                .trim(),
            c2,
            "AC8: external ref must NOT be overwritten or rolled back"
        );
        assert!(
            !fx.backup_files(&uuid).is_empty(),
            "AC8: backups must remain preserved"
        );
    }
}

#[test]
fn recovery_committed_receipt_preserves_post_commit_staged_edits() {
    use libra::internal::worktree_io::recovery::RecoveryOutcomeKind;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime");

    // Case 1: Crash after commit receipt lands (`after_txn_commit`), user stages
    // a new edit to the index, then recovery runs -> must preserve the staged
    // index untouched and report `.libra/index` in `unreconciled_paths`.
    {
        let (fx, c1, _c2) = wc11a_two_commit_fixture();
        let crash = fx.run(
            &["reset", "--hard", "HEAD~1"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "after_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head at c1").trim(),
            c1
        );

        fs::write(fx.root.join("post_commit.txt"), b"staged after commit\n")
            .expect("write post_commit.txt");
        fx.run_ok(
            &["add", "post_commit.txt"],
            &[("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD", "1")],
            "stage post-commit file",
        );
        let staged_before = fx.run_ok(
            &["diff", "--cached", "--name-only"],
            &[("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD", "1")],
            "staged before recovery",
        );
        assert!(
            staged_before.lines().any(|line| line == "post_commit.txt"),
            "expected post_commit.txt staged before recovery, got: {staged_before:?}"
        );

        let scope = fx.pinned_scope();
        let first = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("first committed recovery");
        assert_eq!(first.outcome, RecoveryOutcomeKind::Committed);
        assert!(
            first.unreconciled_paths.iter().any(|p| p == ".libra/index"),
            "expected '.libra/index' in unreconciled_paths, got {:?}",
            first.unreconciled_paths
        );

        let staged_after = fx.run_ok(
            &["diff", "--cached", "--name-only"],
            &[],
            "staged after recovery",
        );
        assert!(
            staged_after.lines().any(|line| line == "post_commit.txt"),
            "committed recovery must preserve post-commit staged edits, got: {staged_after:?}"
        );

        // Second idempotent recovery run must still preserve the staged index
        // and continue reporting `.libra/index` as unreconciled.
        let second = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("second idempotent committed recovery");
        assert_eq!(second.outcome, RecoveryOutcomeKind::Committed);
        assert!(
            second
                .unreconciled_paths
                .iter()
                .any(|p| p == ".libra/index"),
            "expected '.libra/index' on second recovery, got {:?}",
            second.unreconciled_paths
        );
        let staged_after_second = fx.run_ok(
            &["diff", "--cached", "--name-only"],
            &[],
            "staged after second recovery",
        );
        assert!(
            staged_after_second
                .lines()
                .any(|line| line == "post_commit.txt"),
            "second recovery must still preserve post-commit staged edits, got: {staged_after_second:?}"
        );
    }

    // Case 2: Normal completed `reset --hard`, followed by normal `libra add`
    // and an idempotent recovery invocation -> staged edit must NOT be clobbered.
    {
        let (fx, c1, _c2) = wc11a_two_commit_fixture();
        fx.run_ok(&["reset", "--hard", "HEAD~1"], &[], "normal reset --hard");
        let uuid = fx.latest_recovery_uuid();
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head at c1").trim(),
            c1
        );

        fs::write(fx.root.join("later.txt"), b"user staged later\n").expect("write later.txt");
        fx.run_ok(&["add", "later.txt"], &[], "stage later.txt");

        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("idempotent recovery after user staged later.txt");
        assert_eq!(rec.outcome, RecoveryOutcomeKind::Committed);
        assert!(
            rec.unreconciled_paths.iter().any(|p| p == ".libra/index"),
            "expected '.libra/index' in unreconciled_paths, got {:?}",
            rec.unreconciled_paths
        );
        let staged = fx.run_ok(&["diff", "--cached", "--name-only"], &[], "staged files");
        assert!(
            staged.lines().any(|line| line == "later.txt"),
            "idempotent recovery must preserve later.txt in index, got: {staged:?}"
        );
    }

    // Case 3: Crash after commit receipt with missing `.libra/index` -> recovery
    // rebuilds the target index cleanly with no `.libra/index` unreconciled entry.
    {
        let (fx, c1, _c2) = wc11a_two_commit_fixture();
        let crash = fx.run(
            &["reset", "--hard", "HEAD~1"],
            &[("LIBRA_TEST_RESET_FAILPOINT", "after_txn_commit")],
        );
        assert_eq!(crash.status.code(), Some(137));
        let uuid = fx.latest_recovery_uuid();
        fs::remove_file(fx.root.join(".libra/index")).expect("remove index before recovery");

        let scope = fx.pinned_scope();
        let rec = runtime
            .block_on(libra::command::reset::recover_reset_hard_operation(
                &scope, &uuid,
            ))
            .expect("recovery with missing index");
        assert_eq!(rec.outcome, RecoveryOutcomeKind::Committed);
        assert!(
            !rec.unreconciled_paths.iter().any(|p| p == ".libra/index"),
            "missing index should be rebuilt cleanly, got {:?}",
            rec.unreconciled_paths
        );
        assert_eq!(
            fx.run_ok(&["rev-parse", "HEAD"], &[], "head at c1").trim(),
            c1
        );
        assert!(
            fx.run_ok(&["status", "--porcelain"], &[], "clean after rebuild")
                .trim()
                .is_empty(),
            "worktree and rebuilt index should be clean"
        );
    }
}

// ===========================================================================
// I670-01 (Issue #670): implicit unborn HEAD `reset` and `reset --hard`
// ===========================================================================

fn i670_orphan_repo(via_checkout: bool) -> tempfile::TempDir {
    let repo = tempdir().expect("create i670 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("f"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "i"], root),
        "commit initial",
    );
    if via_checkout {
        assert_cli_success(
            &run_libra_command(&["checkout", "-f", "--orphan", "orph3"], root),
            "checkout -f --orphan orph3",
        );
    } else {
        assert_cli_success(
            &run_libra_command(&["switch", "--orphan", "orph"], root),
            "switch --orphan orph",
        );
        // `switch --orphan` clears the index/worktree like Git; recreate and stage `f`
        // so the orphan branch starts with a non-empty staged index entry.
        fs::write(root.join("f"), "a\n").expect("write f on orphan");
        assert_cli_success(&run_libra_command(&["add", "f"], root), "add f on orphan");
    }
    repo
}

#[test]
fn unborn_implicit_mixed_and_hard_reset_clear_index_and_preserve_worktree() {
    // AC1..AC3, AC7, AC9..AC11, AC15..AC16: `switch --orphan` + `libra reset`
    let repo = i670_orphan_repo(false);
    let root = repo.path();
    let ls_before = run_libra_command(&["ls-files"], root);
    assert_cli_success(&ls_before, "ls-files before mixed reset");
    assert!(!String::from_utf8_lossy(&ls_before.stdout).trim().is_empty());

    let out = run_libra_command(&["reset"], root);
    assert_cli_success(&out, "implicit reset on unborn HEAD");
    assert!(out.stdout.is_empty(), "AC2 stdout must be empty");
    assert!(out.stderr.is_empty(), "AC3 stderr must be empty");

    let ls_after = run_libra_command(&["ls-files"], root);
    assert_cli_success(&ls_after, "ls-files after mixed reset");
    assert!(
        String::from_utf8_lossy(&ls_after.stdout).trim().is_empty(),
        "AC7 index must be empty"
    );
    assert!(root.join("f").is_file(), "AC9 f must exist");
    assert_eq!(fs::read_to_string(root.join("f")).expect("read f"), "a\n");
    let st = run_libra_command(&["status", "--short"], root);
    assert_cli_success(&st, "status after mixed reset");
    assert!(String::from_utf8_lossy(&st.stdout).contains("?? f"));
    let br = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&br, "branch --show-current");
    assert_eq!(String::from_utf8_lossy(&br.stdout).trim(), "orph");
    let head = run_libra_command(&["rev-parse", "HEAD"], root);
    assert!(
        !head.status.success(),
        "unborn HEAD must remain unresolvable"
    );

    // AC4..AC6, AC8, AC12..AC14, AC54..AC55: `switch --orphan` + `libra reset --hard`
    let repo2 = i670_orphan_repo(false);
    let root2 = repo2.path();
    let out2 = run_libra_command(&["reset", "--hard"], root2);
    assert_cli_success(&out2, "implicit reset --hard on unborn HEAD");
    assert!(out2.stdout.is_empty(), "AC5 stdout must be empty");
    assert!(out2.stderr.is_empty(), "AC6 stderr must be empty");
    let ls_after2 = run_libra_command(&["ls-files"], root2);
    assert_cli_success(&ls_after2, "ls-files after hard reset");
    assert!(String::from_utf8_lossy(&ls_after2.stdout).trim().is_empty());
    assert!(root2.join("f").is_file());
    assert_eq!(fs::read_to_string(root2.join("f")).expect("read f"), "a\n");
    let st2 = run_libra_command(&["status", "--short"], root2);
    assert!(String::from_utf8_lossy(&st2.stdout).contains("?? f"));
    let br2 = run_libra_command(&["branch", "--show-current"], root2);
    assert_eq!(String::from_utf8_lossy(&br2.stdout).trim(), "orph");
    let head2 = run_libra_command(&["rev-parse", "HEAD"], root2);
    assert!(
        !head2.status.success(),
        "unborn HEAD must remain unresolvable after reset --hard"
    );

    // AC49..AC53: `checkout -f --orphan orph3` + `libra reset`
    let repo3 = i670_orphan_repo(true);
    let root3 = repo3.path();
    let out3 = run_libra_command(&["reset"], root3);
    assert_cli_success(&out3, "checkout --orphan + reset");
    let ls_after3 = run_libra_command(&["ls-files"], root3);
    assert!(String::from_utf8_lossy(&ls_after3.stdout).trim().is_empty());
    assert!(root3.join("f").is_file());
    assert_eq!(fs::read_to_string(root3.join("f")).expect("read f"), "a\n");
    let st3 = run_libra_command(&["status", "--short"], root3);
    assert!(String::from_utf8_lossy(&st3.stdout).contains("?? f"));
}

#[cfg(unix)]
fn run_i670_pre_replace_failure_scenario()
-> (std::process::Output, Vec<u8>, Vec<u8>, String, Option<i32>) {
    use std::os::unix::fs::PermissionsExt;

    let repo = i670_orphan_repo(false);
    let root = repo.path();
    let libra_dir = root.join(".libra");
    let index_before = fs::read(libra_dir.join("index")).expect("read index before");
    let orig_mode = fs::metadata(&libra_dir).expect("stat .libra").permissions();
    fs::set_permissions(&libra_dir, fs::Permissions::from_mode(0o555)).expect("chmod 555 .libra");
    let out = run_libra_command(&["reset"], root);
    fs::set_permissions(&libra_dir, orig_mode).expect("restore .libra perms");
    let index_after = fs::read(libra_dir.join("index")).expect("read index after");
    let br =
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim()
            .to_string();
    let head_rc = run_libra_command(&["rev-parse", "HEAD"], root)
        .status
        .code();
    (out, index_before, index_after, br, head_rc)
}

#[cfg(unix)]
#[test]
fn unborn_implicit_pre_replace_failure_returns_error() {
    let (out, _, _, _, _) = run_i670_pre_replace_failure_scenario();
    assert!(!out.status.success(), "read-only .libra must fail reset");
}

#[cfg(unix)]
#[test]
fn unborn_implicit_pre_replace_failure_index_unchanged() {
    let (out, before, after, _, _) = run_i670_pre_replace_failure_scenario();
    assert!(!out.status.success());
    assert_eq!(
        before, after,
        "index bytes must stay unchanged on pre-replace failure"
    );
}

#[cfg(unix)]
#[test]
fn unborn_implicit_pre_replace_failure_head_unchanged() {
    let (out, _, _, br, head_rc) = run_i670_pre_replace_failure_scenario();
    assert!(!out.status.success());
    assert_eq!(br, "orph");
    assert_ne!(head_rc, Some(0));
}

#[test]
fn unborn_implicit_post_replace_failure_returns_error() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command_with_env(
        &["reset"],
        repo.path(),
        &[("LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL", "1")],
    );
    assert!(
        !out.status.success(),
        "injected post-replace fsync failure must error"
    );
}

#[test]
fn unborn_implicit_post_replace_failure_head_unchanged() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command_with_env(
        &["reset"],
        repo.path(),
        &[("LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL", "1")],
    );
    assert!(!out.status.success());
    let br = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&br.stdout).trim(), "orph");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], repo.path())
            .status
            .success()
    );
}

#[test]
fn unborn_implicit_post_replace_failure_rerun_index_empty() {
    let repo = i670_orphan_repo(false);
    let fail = run_libra_command_with_env(
        &["reset"],
        repo.path(),
        &[("LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL", "1")],
    );
    assert!(!fail.status.success());
    let rerun = run_libra_command(&["reset"], repo.path());
    assert_cli_success(&rerun, "idempotent rerun after post-replace failure");
    let ls = run_libra_command(&["ls-files"], repo.path());
    assert!(String::from_utf8_lossy(&ls.stdout).trim().is_empty());
}

#[test]
fn unborn_implicit_post_replace_failure_rerun_head_unborn() {
    let repo = i670_orphan_repo(false);
    let fail = run_libra_command_with_env(
        &["reset"],
        repo.path(),
        &[("LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL", "1")],
    );
    assert!(!fail.status.success());
    let rerun = run_libra_command(&["reset"], repo.path());
    assert_cli_success(&rerun, "idempotent rerun");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], repo.path())
            .status
            .success()
    );
}

#[cfg(unix)]
fn run_i670_symlink_index_scenario() -> (std::process::Output, Vec<u8>) {
    let repo = i670_orphan_repo(false);
    let root = repo.path();
    let target = root.join("external_sentinel.txt");
    fs::write(&target, b"sentinel-untouched\n").expect("write sentinel");
    let index_path = root.join(".libra/index");
    fs::remove_file(&index_path).expect("remove real index");
    std::os::unix::fs::symlink(&target, &index_path).expect("symlink index");
    let out = run_libra_command(&["reset"], root);
    let after = fs::read(&target).expect("read sentinel");
    (out, after)
}

#[cfg(unix)]
#[test]
fn unborn_implicit_symlink_index_fails_closed_error() {
    let (out, _) = run_i670_symlink_index_scenario();
    assert!(!out.status.success());
}

#[cfg(unix)]
#[test]
fn unborn_implicit_symlink_index_returns_lbr_cli_003() {
    let (out, _) = run_i670_symlink_index_scenario();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-003"),
        "expected LBR-CLI-003: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn unborn_implicit_symlink_index_stderr_diagnostic() {
    let (out, _) = run_i670_symlink_index_scenario();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("refusing to reset index: index is a symbolic link"),
        "expected symlink diagnostic: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn unborn_implicit_symlink_target_content_preserved() {
    let (out, after) = run_i670_symlink_index_scenario();
    assert!(!out.status.success());
    assert_eq!(after, b"sentinel-untouched\n");
}

#[test]
fn unborn_soft_head_returns_exit_128() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&["reset", "--soft"], repo.path());
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn unborn_soft_head_returns_repo_state_invalid() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&["reset", "--soft"], repo.path());
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn unborn_soft_head_leaves_refs_unchanged() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&["reset", "--soft"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let br = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_eq!(String::from_utf8_lossy(&br.stdout).trim(), "orph");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], repo.path())
            .status
            .success()
    );
}

#[test]
fn unborn_soft_head_leaves_index_unchanged() {
    let repo = i670_orphan_repo(false);
    let before = fs::read(repo.path().join(".libra/index")).expect("read index");
    let out = run_libra_command(&["reset", "--soft"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let after = fs::read(repo.path().join(".libra/index")).expect("read index");
    assert_eq!(before, after);
}

#[test]
fn explicit_target_reset_hard_returns_zero() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["reset", "--hard", &fx.one], &fx.root);
    assert_cli_success(&out, "explicit target reset --hard");
}

#[test]
fn explicit_target_reset_hard_checks_out_commit() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["reset", "--hard", &fx.one], &fx.root);
    assert_cli_success(&out, "explicit target reset --hard");
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &fx.root).stdout)
        .trim()
        .to_string();
    assert_eq!(head, fx.one);
    assert_eq!(
        fs::read_to_string(fx.root.join("file1")).expect("read file1"),
        "a1\n"
    );
}

#[test]
fn pathspec_reset_committed_head_returns_zero() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "changed1\n").expect("write file1");
    fs::write(fx.root.join("file2"), "changed2\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], &fx.root),
        "add",
    );
    let out = run_libra_command(&["reset", "--", "file1"], &fx.root);
    assert_cli_success(&out, "reset -- file1");
}

#[test]
fn pathspec_reset_committed_head_resets_target_path() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "changed1\n").expect("write file1");
    fs::write(fx.root.join("file2"), "changed2\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], &fx.root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], &fx.root),
        "reset",
    );
    let cached = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--cached", "--name-only"], &fx.root).stdout,
    )
    .to_string();
    assert!(
        !cached.contains("file1"),
        "file1 must be unstaged: {cached}"
    );
}

#[test]
fn pathspec_reset_committed_head_preserves_other_staged() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "changed1\n").expect("write file1");
    fs::write(fx.root.join("file2"), "changed2\n").expect("write file2");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], &fx.root),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], &fx.root),
        "reset",
    );
    let cached = String::from_utf8_lossy(
        &run_libra_command(&["diff", "--cached", "--name-only"], &fx.root).stdout,
    )
    .to_string();
    assert!(
        cached.contains("file2"),
        "file2 must remain staged: {cached}"
    );
}

fn run_i670_structured(flag: &str) -> serde_json::Value {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&[flag, "reset"], repo.path());
    assert_cli_success(&out, "structured unborn reset");
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse structured reset json");
    v["data"].clone()
}

#[test]
fn unborn_reset_json_empty_commit() {
    assert_eq!(run_i670_structured("--json")["commit"], "");
}

#[test]
fn unborn_reset_json_empty_short_commit() {
    assert_eq!(run_i670_structured("--json")["short_commit"], "");
}

#[test]
fn unborn_reset_json_empty_subject() {
    assert_eq!(run_i670_structured("--json")["subject"], "");
}

#[test]
fn unborn_reset_json_previous_commit_none() {
    assert!(run_i670_structured("--json")["previous_commit"].is_null());
}

#[test]
fn unborn_reset_json_files_unstaged_count() {
    assert_eq!(run_i670_structured("--json")["files_unstaged"], 1);
}

#[test]
fn unborn_reset_json_files_restored_zero() {
    assert_eq!(run_i670_structured("--json")["files_restored"], 0);
}

#[test]
fn unborn_reset_machine_commit_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["commit"],
        run_i670_structured("--json")["commit"]
    );
}

#[test]
fn unborn_reset_machine_short_commit_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["short_commit"],
        run_i670_structured("--json")["short_commit"]
    );
}

#[test]
fn unborn_reset_machine_subject_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["subject"],
        run_i670_structured("--json")["subject"]
    );
}

#[test]
fn unborn_reset_machine_previous_commit_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["previous_commit"],
        run_i670_structured("--json")["previous_commit"]
    );
}

#[test]
fn unborn_reset_machine_files_unstaged_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["files_unstaged"],
        run_i670_structured("--json")["files_unstaged"]
    );
}

#[test]
fn unborn_reset_machine_files_restored_matches_json() {
    assert_eq!(
        run_i670_structured("--machine")["files_restored"],
        run_i670_structured("--json")["files_restored"]
    );
}

#[test]
fn explicit_head_unborn_reset_returns_repo_state_invalid() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&["reset", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

#[test]
fn explicit_head_unborn_reset_hard_returns_repo_state_invalid() {
    let repo = i670_orphan_repo(false);
    let out = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    assert!(String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-003"));
}

// ===========================================================================
// RS-11 (ADR-RS-13): pathspec directory prefix, `.`, and stage 0..=3 reset
// ===========================================================================

fn rs11_f_dir() -> (RsFixture, String) {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "staged-change\n").expect("write file1");
    fs::create_dir_all(fx.root.join("d")).expect("mkdir d");
    fs::write(fx.root.join("d/y"), "y\n").expect("write d/y");
    assert_cli_success(
        &run_libra_command(&["add", "file1", "d/y"], &fx.root),
        "add file1 and d/y",
    );
    let ls_file1 = run_libra_command(&["ls-files", "-s", "file1"], &fx.root);
    assert_cli_success(&ls_file1, "ls-files -s file1");
    let s1 = String::from_utf8_lossy(&ls_file1.stdout)
        .split_whitespace()
        .nth(1)
        .expect("blob id for file1")
        .to_string();
    (fx, s1)
}

fn rs11_f_file2dir() -> RsFixture {
    let fx = rs_f_lin();
    fs::create_dir_all(fx.root.join("d")).expect("mkdir d");
    fs::write(fx.root.join("d/y"), "y\n").expect("write d/y");
    assert_cli_success(&run_libra_command(&["add", "d/y"], &fx.root), "add d/y");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "add d/y"], &fx.root),
        "commit d/y",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "d/y"], &fx.root),
        "rm --cached d/y",
    );
    fs::remove_dir_all(fx.root.join("d")).expect("rm dir d");
    fs::write(fx.root.join("d"), "file-d\n").expect("write file d");
    assert_cli_success(&run_libra_command(&["add", "d"], &fx.root), "add file d");
    fx
}

fn rs11_f_dir2file() -> RsFixture {
    let fx = rs_f_lin();
    fs::write(fx.root.join("d"), "file-d\n").expect("write file d");
    assert_cli_success(&run_libra_command(&["add", "d"], &fx.root), "add file d");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "add file d"], &fx.root),
        "commit file d",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "d"], &fx.root),
        "rm --cached d",
    );
    fs::remove_file(fx.root.join("d")).expect("rm file d");
    fs::create_dir_all(fx.root.join("d")).expect("mkdir d");
    fs::write(fx.root.join("d/y"), "y\n").expect("write d/y");
    assert_cli_success(&run_libra_command(&["add", "d/y"], &fx.root), "add d/y");
    fx
}

fn rs11_f_unmerged_ancestor() -> RsFixture {
    let fx = rs_f_lin();
    fs::create_dir_all(fx.root.join("d")).expect("mkdir d");
    fs::write(fx.root.join("d/y"), "y\n").expect("write d/y");
    assert_cli_success(&run_libra_command(&["add", "d/y"], &fx.root), "add d/y");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-verify", "-m", "add d/y"], &fx.root),
        "commit d/y",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "d/y"], &fx.root),
        "rm --cached d/y",
    );
    let idx_path = fx.root.join(".libra/index");
    let mut index = git_internal::internal::index::Index::load(&idx_path).expect("load index");
    let head_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:file1"], &fx.root).stdout)
            .trim()
            .to_string();
    let hash: git_internal::hash::ObjectHash = head_blob.parse().expect("parse blob hash");
    let mut e1 = git_internal::internal::index::IndexEntry::new_from_blob("d".to_string(), hash, 4);
    e1.flags.stage = 1;
    let mut e2 = git_internal::internal::index::IndexEntry::new_from_blob("d".to_string(), hash, 4);
    e2.flags.stage = 2;
    index.add(e1);
    index.add(e2);
    index
        .save(&idx_path)
        .expect("save index with unmerged ancestor d");
    fx
}

fn rs11_write_tree(root: &std::path::Path) -> String {
    let out = run_libra_command(&["write-tree"], root);
    assert_cli_success(&out, "write-tree");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn rs11_head_tree(root: &std::path::Path) -> String {
    let out = run_libra_command(&["rev-parse", "HEAD^{tree}"], root);
    assert_cli_success(&out, "rev-parse HEAD^{tree}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn rs11_dot_resets_all() {
    let (fx, _) = rs11_f_dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root),
        "reset HEAD -- .",
    );
    assert_eq!(rs11_write_tree(&fx.root), rs11_head_tree(&fx.root));
}

#[test]
fn rs11_dir_resets_subtree() {
    let (fx, _) = rs11_f_dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d"], &fx.root),
        "reset HEAD -- d",
    );
    let ls = run_libra_command(&["ls-files", "d/y"], &fx.root);
    assert_cli_success(&ls, "ls-files d/y");
    assert!(String::from_utf8_lossy(&ls.stdout).trim().is_empty());
}

#[test]
fn rs11_dir_keeps_outside() {
    let (fx, s1) = rs11_f_dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d"], &fx.root),
        "reset HEAD -- d",
    );
    let ls = run_libra_command(&["ls-files", "-s", "file1"], &fx.root);
    assert_cli_success(&ls, "ls-files -s file1");
    let after = String::from_utf8_lossy(&ls.stdout)
        .split_whitespace()
        .nth(1)
        .expect("file1 blob id")
        .to_string();
    assert_eq!(after, s1);
}

#[test]
fn rs11_subdir_dot_resets_inside() {
    let (fx, _) = rs11_f_dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root.join("d")),
        "reset HEAD -- . inside d/",
    );
    let ls = run_libra_command(&["ls-files", "d/y"], &fx.root);
    assert_cli_success(&ls, "ls-files d/y");
    assert!(String::from_utf8_lossy(&ls.stdout).trim().is_empty());
}

#[test]
fn rs11_subdir_dot_keeps_outside() {
    let (fx, s1) = rs11_f_dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root.join("d")),
        "reset HEAD -- . inside d/",
    );
    let ls = run_libra_command(&["ls-files", "-s", "file1"], &fx.root);
    assert_cli_success(&ls, "ls-files -s file1");
    let after = String::from_utf8_lossy(&ls.stdout)
        .split_whitespace()
        .nth(1)
        .expect("file1 blob id")
        .to_string();
    assert_eq!(after, s1);
}

#[test]
fn rs11_file_to_dir_restores_tree() {
    let fx = rs11_f_file2dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d"], &fx.root),
        "reset HEAD -- d",
    );
    assert_eq!(rs11_write_tree(&fx.root), rs11_head_tree(&fx.root));
}

#[test]
fn rs11_dir_to_file_restores_tree() {
    let fx = rs11_f_dir2file();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d"], &fx.root),
        "reset HEAD -- d",
    );
    assert_eq!(rs11_write_tree(&fx.root), rs11_head_tree(&fx.root));
}

#[test]
fn rs11_child_path_removes_file_ancestor() {
    let fx = rs11_f_file2dir();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d/y"], &fx.root),
        "reset HEAD -- d/y",
    );
    assert_eq!(rs11_write_tree(&fx.root), rs11_head_tree(&fx.root));
}

#[test]
fn rs11_glob_conflict_cleared() {
    let fx = rs_f_conflict();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "f*"], &fx.root),
        "reset HEAD -- f*",
    );
    let unmerged = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert_cli_success(&unmerged, "ls-files --unmerged");
    assert!(String::from_utf8_lossy(&unmerged.stdout).trim().is_empty());
}

#[test]
fn rs11_unmerged_ancestor_kept() {
    let fx = rs11_f_unmerged_ancestor();
    let before =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--unmerged"], &fx.root).stdout)
            .to_string();
    assert!(!before.trim().is_empty());
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d/y"], &fx.root),
        "reset HEAD -- d/y",
    );
    let after =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "--unmerged"], &fx.root).stdout)
            .to_string();
    assert_eq!(after, before);
}

#[test]
fn rs11_unmerged_ancestor_child_installed() {
    let fx = rs11_f_unmerged_ancestor();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "d/y"], &fx.root),
        "reset HEAD -- d/y",
    );
    let expected =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:d/y"], &fx.root).stdout)
            .trim()
            .to_string();
    let ls = run_libra_command(&["ls-files", "-s", "d/y"], &fx.root);
    assert_cli_success(&ls, "ls-files -s d/y");
    let actual = String::from_utf8_lossy(&ls.stdout)
        .split_whitespace()
        .nth(1)
        .expect("d/y blob id")
        .to_string();
    assert_eq!(actual, expected);
}

#[test]
fn rs11_conflict_dot_clears_stages() {
    let fx = rs_f_conflict();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root),
        "reset HEAD -- .",
    );
    let unmerged = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert!(String::from_utf8_lossy(&unmerged.stdout).trim().is_empty());
}

#[test]
fn rs11_conflict_dot_index_tree() {
    let fx = rs_f_conflict();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root),
        "reset HEAD -- .",
    );
    assert_eq!(rs11_write_tree(&fx.root), rs11_head_tree(&fx.root));
}

#[test]
fn rs11_conflict_dot_keeps_worktree() {
    let fx = rs_f_conflict();
    let before = fs::read(fx.root.join("f")).expect("read worktree f before");
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root),
        "reset HEAD -- .",
    );
    let after = fs::read(fx.root.join("f")).expect("read worktree f after");
    assert_eq!(after, before);
}

#[test]
fn rs11_conflict_only_path_removed() {
    let fx = rs_f_du();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "."], &fx.root),
        "reset HEAD -- .",
    );
    let stage_f = run_libra_command(&["ls-files", "--stage", "f"], &fx.root);
    assert!(String::from_utf8_lossy(&stage_f.stdout).trim().is_empty());
}

#[test]
fn rs11_exact_conflict_cleared() {
    let fx = rs_f_conflict();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD", "--", "f"], &fx.root),
        "reset HEAD -- f",
    );
    let unmerged = run_libra_command(&["ls-files", "--unmerged"], &fx.root);
    assert!(String::from_utf8_lossy(&unmerged.stdout).trim().is_empty());
}

#[test]
fn rs11_unmatched_dir_exits_zero_noop() {
    let (fx, _) = rs11_f_dir();
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &fx.root).stdout)
            .trim()
            .to_string();
    let index_before = fs::read(fx.root.join(".libra/index")).expect("read index before");
    let out = run_libra_command(&["reset", "HEAD", "--", "nodir/"], &fx.root);
    // GAW-02 (TC-2605 / repeal of ADR-RS-12): unmatched directory pathspec exits 0 as no-op.
    assert_cli_success(&out, "reset HEAD -- nodir/");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &fx.root).stdout).trim(),
        head_before
    );
    assert_eq!(
        fs::read(fx.root.join(".libra/index")).expect("read index after"),
        index_before
    );
}

#[test]
fn rs11_outside_workdir_refused() {
    let (fx, _) = rs11_f_dir();
    let out = run_libra_command(&["reset", "HEAD", "--", ".."], &fx.root);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line2 = stderr.lines().nth(1).unwrap_or("");
    assert_eq!(line2, "Error-Code: LBR-CLI-002", "stderr: {stderr}");
}

// ===========================================================================
// WC-11b (ADR-WC-02): `reset --recover --list / <uuid> / --confirm <path>`
// ===========================================================================

#[test]
fn reset_recover_list_confirm_and_reject() {
    let fx = wc11a_du_conflict_fixture();

    // Manufacture two distinct incomplete recoveries (U1 and U2) with distinct backup paths.
    let c1 = fx.run(
        &["reset", "--hard"],
        &[("LIBRA_TEST_RESET_FAILPOINT", "installed")],
    );
    assert_eq!(c1.status.code(), Some(137), "U1 must crash at installed");
    let u1 = fx.latest_recovery_uuid();

    // Add a second distinct file in a nested directory so U2 has a distinct backup path (`sub/u2.txt`)
    // and we can test both cross-UUID rejection and directory-prefix rejection.
    fs::create_dir_all(fx.root.join("sub")).expect("mkdir sub");
    fs::write(fx.root.join("sub/u2.txt"), b"u2-content\n").expect("write sub/u2.txt");
    fx.run_ok(
        &["add", "sub/u2.txt"],
        &[("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD", "1")],
        "stage sub/u2.txt under bypass",
    );
    let c2 = fx.run(
        &["reset", "--hard"],
        &[
            ("LIBRA_TEST_RESET_FAILPOINT", "installed"),
            ("LIBRA_TEST_RESET_BYPASS_RECOVERY_GUARD", "1"),
        ],
    );
    assert_eq!(c2.status.code(), Some(137), "U2 must crash at installed");
    let manifests = libra::internal::worktree_io::recovery::list_manifests(&fx.root.join(".libra"))
        .expect("list manifests");
    assert_eq!(manifests.len(), 2, "expected exactly U1 and U2");
    let u2 = manifests
        .iter()
        .find(|(_, m)| m.op_uuid != u1)
        .expect("find U2")
        .1
        .op_uuid
        .clone();

    // AC1: `reset --recover --list` (human + --json) lists exactly U1 and U2 with UUID, status, and backup paths.
    let list_human = fx.run_ok(&["reset", "--recover", "--list"], &[], "recover --list");
    assert!(
        list_human.contains(&u1),
        "list must include U1: {list_human}"
    );
    assert!(
        list_human.contains(&u2),
        "list must include U2: {list_human}"
    );
    assert!(
        list_human.contains("backup:"),
        "list must show backup paths: {list_human}"
    );

    let list_json_raw = fx.run_ok(
        &["--json", "reset", "--recover", "--list"],
        &[],
        "recover --list --json",
    );
    let list_json: serde_json::Value =
        serde_json::from_str(&list_json_raw).expect("parse recover --list json");
    let recoveries = list_json["data"]["recoveries"]
        .as_array()
        .expect("recoveries array");
    assert_eq!(recoveries.len(), 2, "JSON list must have exactly 2 entries");
    for item in recoveries {
        assert!(item["op_uuid"].is_string());
        assert!(item["status"].is_string());
        assert!(item["manifest_path"].is_string());
        assert!(
            item["backups"].as_array().is_some_and(|b| !b.is_empty()),
            "each recovery must list non-empty backups: {item}"
        );
    }

    // AC4 + AC6: nonexistent UUID fails with exit 129 + LBR-CLI-003 naming the UUID and changes nothing.
    let snapshot_recovery = || -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut snap = std::collections::BTreeMap::new();
        let rec_dir = fx.root.join(".libra/info/reset-recovery");
        fn walk(
            dir: &std::path::Path,
            out: &mut std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>,
        ) {
            for entry in fs::read_dir(dir).expect("read_dir") {
                let p = entry.expect("entry").path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.insert(p.clone(), fs::read(&p).expect("read file"));
                }
            }
        }
        walk(&rec_dir, &mut snap);
        snap
    };

    let missing_uuid = "99999999-9999-4999-8999-999999999999";
    let before = snapshot_recovery();
    let bad_recover = fx.run(&["reset", "--recover", missing_uuid], &[]);
    assert_eq!(bad_recover.status.code(), Some(129));
    let bad_recover_err = String::from_utf8_lossy(&bad_recover.stderr);
    assert!(bad_recover_err.contains(missing_uuid));
    assert!(bad_recover_err.contains("LBR-CLI-003"));
    assert_eq!(
        snapshot_recovery(),
        before,
        "AC6: rejected recover must not modify backups/manifests"
    );

    let bad_confirm_uuid = fx.run(
        &["reset", "--recover", missing_uuid, "--confirm", "file1"],
        &[],
    );
    assert_eq!(bad_confirm_uuid.status.code(), Some(129));
    let bad_confirm_err = String::from_utf8_lossy(&bad_confirm_uuid.stderr);
    assert!(bad_confirm_err.contains(missing_uuid));
    assert!(bad_confirm_err.contains("LBR-CLI-003"));
    assert_eq!(
        snapshot_recovery(),
        before,
        "AC6: rejected confirm UUID must not modify backups/manifests"
    );

    // AC5 + AC6: cross-UUID path -> LBR-CLI-003 (129); empty/dir-prefix/glob -> LBR-CLI-002 (129).
    let cross_path = fx.run(&["reset", "--recover", &u1, "--confirm", "sub/u2.txt"], &[]);
    assert_eq!(cross_path.status.code(), Some(129));
    assert!(String::from_utf8_lossy(&cross_path.stderr).contains("LBR-CLI-003"));
    assert_eq!(snapshot_recovery(), before);

    for invalid in ["", "sub", "sub/", "*.txt", "file?"] {
        let bad = fx.run(&["reset", "--recover", &u2, "--confirm", invalid], &[]);
        assert_eq!(
            bad.status.code(),
            Some(129),
            "invalid confirm '{invalid}' must exit 129"
        );
        let stderr = String::from_utf8_lossy(&bad.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "invalid confirm '{invalid}' must return LBR-CLI-002: {stderr}"
        );
        assert_eq!(
            snapshot_recovery(),
            before,
            "AC6: invalid confirm '{invalid}' must not change disk"
        );
    }

    // AC2: `reset --recover U1` succeeds while guard is active, recovering ONLY U1 and leaving U2 untouched.
    let u2_manifest_before = fs::read(libra::internal::worktree_io::recovery::manifest_path(
        &fx.root.join(".libra"),
        &u2,
    ))
    .expect("read U2 manifest before");
    let u2_backups_before = fx.backup_files(&u2);
    fx.run_ok(
        &["reset", "--recover", &u1],
        &[],
        "recover U1 while guard active",
    );
    let u2_manifest_after = fs::read(libra::internal::worktree_io::recovery::manifest_path(
        &fx.root.join(".libra"),
        &u2,
    ))
    .expect("read U2 manifest after");
    assert_eq!(
        u2_manifest_after, u2_manifest_before,
        "U2 manifest must be untouched"
    );
    assert_eq!(
        fx.backup_files(&u2),
        u2_backups_before,
        "U2 backups must be untouched"
    );

    // AC7 + AC3: after U1 recovery finishes, `--list` still shows U1's unconfirmed backups,
    // and `--confirm <path>` deletes ONLY that path's backup.
    let list_after_recover_raw = fx.run_ok(
        &["--json", "reset", "--recover", "--list"],
        &[],
        "list after U1 recover",
    );
    let list_after_recover: serde_json::Value =
        serde_json::from_str(&list_after_recover_raw).expect("parse post-recover list json");
    let u1_entry = list_after_recover["data"]["recoveries"]
        .as_array()
        .expect("recoveries")
        .iter()
        .find(|item| item["op_uuid"] == u1)
        .expect("U1 still listed after recovery");
    let u1_backups = u1_entry["backups"].as_array().expect("U1 backups");
    assert!(
        u1_backups.len() >= 2,
        "AC7: U1 must still list its unconfirmed backups after recovery: {u1_backups:?}"
    );
    let first_logical_path = u1_backups[0]["path"]
        .as_str()
        .expect("first backup path")
        .to_string();
    let count_before = fx.backup_files(&u1).len();
    fx.run_ok(
        &["reset", "--recover", &u1, "--confirm", &first_logical_path],
        &[],
        "confirm first backup of U1",
    );
    assert_eq!(
        fx.backup_files(&u1).len(),
        count_before - 1,
        "AC3: --confirm must delete exactly one backup file"
    );
    assert_eq!(
        fx.backup_files(&u2),
        u2_backups_before,
        "AC3: U2 backups must remain untouched"
    );
}

// ============================================================================
// RS-05 (issues/536.md): pathspec reset accepts tree-ish targets + JSON target_kind
// ============================================================================

fn rs_f_treepath() -> RsFixture {
    let fx = rs_f_lin();
    fs::write(fx.root.join("HEAD^{tree}"), "literal file\n").expect("write HEAD^{tree} file");
    fs::write(fx.root.join("file2"), "modified-file2\n").expect("modify file2");
    assert_cli_success(&run_libra_command(&["add", "file2"], &fx.root), "add file2");
    fx
}

fn rs05_ls_files_blob(root: &std::path::Path, path: &str) -> String {
    let out = libra_stdout(&["ls-files", "-s", path], root);
    let line = out.lines().next().expect("ls-files -s line");
    line.split_whitespace()
        .nth(1)
        .expect("ls-files -s blob oid")
        .to_string()
}

#[test]
fn rs05_tree_dot_resets_index() {
    let fx = rs_f_lin();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD^^{tree}", "--", "."], &fx.root),
        "reset HEAD^^{tree} -- .",
    );
    let written_tree = libra_stdout(&["write-tree"], &fx.root).trim().to_string();
    let expected_tree = libra_stdout(&["rev-parse", "HEAD^^{tree}"], &fx.root)
        .trim()
        .to_string();
    assert_eq!(written_tree, expected_tree);
}

#[test]
fn rs05_tree_without_separator() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file2"), "staged-edit\n").expect("modify file2");
    assert_cli_success(&run_libra_command(&["add", "file2"], &fx.root), "add file2");
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD^{tree}", "file2"], &fx.root),
        "reset HEAD^{tree} file2",
    );
    let actual_blob = rs05_ls_files_blob(&fx.root, "file2");
    let expected_blob = libra_stdout(&["rev-parse", "HEAD:file2"], &fx.root)
        .trim()
        .to_string();
    assert_eq!(actual_blob, expected_blob);
}

#[test]
fn rs05_tree_removes_absent_path() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file3"), "new-file\n").expect("write file3");
    assert_cli_success(&run_libra_command(&["add", "file3"], &fx.root), "add file3");
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD^{tree}", "--", "file3"], &fx.root),
        "reset HEAD^{tree} -- file3",
    );
    let listed = libra_stdout(&["ls-files", "file3"], &fx.root);
    assert!(listed.trim().is_empty(), "file3 must be removed: {listed}");
}

#[test]
fn rs05_tree_path_separator_succeeds() {
    let fx = rs_f_treepath();
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD^{tree}", "--", "file2"], &fx.root),
        "reset HEAD^{tree} -- file2",
    );
    let actual_blob = rs05_ls_files_blob(&fx.root, "file2");
    let expected_blob = libra_stdout(&["rev-parse", "HEAD:file2"], &fx.root)
        .trim()
        .to_string();
    assert_eq!(actual_blob, expected_blob);
}

#[test]
fn rs05_json_tree_kind() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["--json", "reset", "HEAD^{tree}", "--", "file2"], &fx.root);
    assert_cli_success(&out, "--json reset HEAD^{tree} -- file2");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse reset --json output");
    assert_eq!(json["data"]["target_kind"], "tree");
}

#[test]
fn rs05_json_tree_commit_field() {
    let fx = rs_f_lin();
    let expected_tree = libra_stdout(&["rev-parse", "HEAD^{tree}"], &fx.root)
        .trim()
        .to_string();
    let out = run_libra_command(&["--json", "reset", "HEAD^{tree}", "--", "file2"], &fx.root);
    assert_cli_success(&out, "--json reset HEAD^{tree} -- file2");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse reset --json output");
    assert_eq!(json["data"]["commit"], expected_tree);
    assert_eq!(json["data"]["subject"], "");
    assert!(json["data"]["previous_commit"].is_null());
}

#[test]
fn rs05_json_commit_kind() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["--json", "reset", "--hard", "HEAD"], &fx.root);
    assert_cli_success(&out, "--json reset --hard HEAD");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse reset --json output");
    assert_eq!(json["data"]["target_kind"], "commit");
}

#[test]
fn rs05_whole_tree_target_code() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["reset", "--hard", "HEAD^{tree}"], &fx.root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let second_line = stderr.lines().nth(1).unwrap_or("");
    assert_eq!(second_line, "Error-Code: LBR-CLI-003", "stderr={stderr}");
}

#[test]
fn rs05_whole_tree_target_exit() {
    let fx = rs_f_lin();
    let out = run_libra_command(&["reset", "--hard", "HEAD^{tree}"], &fx.root);
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

reset_refusal_gates!(
    A
    rs05_tree_path_ambiguous__msg,
    rs05_tree_path_ambiguous__code,
    rs05_tree_path_ambiguous__exit,
    rs05_tree_path_ambiguous__stdout,
    rs05_tree_path_ambiguous__head,
    rs05_tree_path_ambiguous__refs,
    rs05_tree_path_ambiguous__reflog,
    rs05_tree_path_ambiguous__index,
    rs05_tree_path_ambiguous__merge_state,
    rs05_tree_path_ambiguous__revert_state,
    rs05_tree_path_ambiguous__sequence,
    rs05_tree_path_ambiguous__tree;
    fixture = rs_f_treepath,
    argv = &["reset", "HEAD^{tree}", "file2"],
    msg = "ambiguous argument 'HEAD^{tree}': both revision and filename"
);

// ============================================================================
// I659-01 (issues/659.md): per-mode successful stdout contract
// ============================================================================

fn i659_single_commit_repo() -> tempfile::TempDir {
    fixture_cache::standard_fixture(
        "reset-i659-single-commit",
        include_bytes!("reset_test.rs"),
        build_i659_single_commit_repo,
    )
}

fn build_i659_single_commit_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("f"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    repo
}

#[test]
fn mixed_head_without_changes_exits_zero() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--mixed", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn mixed_head_without_changes_stdout_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--mixed", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --mixed HEAD");
    assert!(
        out.stdout.is_empty(),
        "reset --mixed HEAD must be silent, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn soft_head_exits_zero() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--soft", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn soft_head_stdout_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--soft", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --soft HEAD");
    assert!(
        out.stdout.is_empty(),
        "reset --soft HEAD must be silent, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn hard_head_single_line() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --hard HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "stdout={stdout:?}");
}

#[test]
fn hard_head_prints_exact_line() {
    let repo = i659_single_commit_repo();
    let full = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let out = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --hard HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected = format!("HEAD is now at {} one\n", &full[..7]);
    assert_eq!(stdout, expected);
}

#[test]
fn hard_head_exits_zero() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn mixed_success_stderr_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--mixed", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --mixed HEAD");
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn soft_success_stderr_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--soft", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --soft HEAD");
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn hard_success_stderr_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--hard", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --hard HEAD");
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn quiet_mixed_head_stdout_empty() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--quiet", "--mixed", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --quiet --mixed HEAD");
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn json_mixed_head_unchanged() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--json", "--mixed", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --json --mixed HEAD");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("reset --json --mixed HEAD must be valid JSON");
    assert_eq!(json["ok"], true);
    assert_eq!(json["data"]["mode"], "mixed");
    assert_eq!(json["data"]["target_kind"], "commit");
}

#[test]
fn merge_output_unchanged() {
    let repo = i659_single_commit_repo();
    let full = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let out = run_libra_command(&["reset", "--merge", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --merge HEAD");
    let expected = format!("HEAD is now at {} one\n", &full[..7]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    assert!(out.stderr.is_empty());
}

#[test]
fn keep_output_unchanged() {
    let repo = i659_single_commit_repo();
    let full = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let out = run_libra_command(&["reset", "--keep", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --keep HEAD");
    let expected = format!("HEAD is now at {} one\n", &full[..7]);
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    assert!(out.stderr.is_empty());
}

#[test]
fn json_pathspecs_semantics_unchanged() {
    let repo = i659_single_commit_repo();
    let out = run_libra_command(&["reset", "--json", "--mixed", "HEAD"], repo.path());
    assert_cli_success(&out, "reset --json --mixed HEAD");
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse reset --json output");
    assert_eq!(json["data"]["pathspecs"], serde_json::json!([]));
    assert_eq!(json["data"]["files_unstaged"], 0);
}

// ===========================================================================
// Issue #536 RS-06: `--refresh` accepted, last-wins with `--no-refresh`
// ===========================================================================

#[test]
fn rs06_refresh_mixed_matches_plain() {
    let (repo_refresh, _one_a, _two_a) = setup_rs01_linear_repo();
    let (repo_plain, _one_b, _two_b) = setup_rs01_linear_repo();

    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "file2"], repo_refresh.path()),
        "rm --cached file2 (refresh)",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "file2"], repo_plain.path()),
        "rm --cached file2 (plain)",
    );

    assert_cli_success(
        &run_libra_command(
            &["reset", "--refresh", "--mixed", "HEAD"],
            repo_refresh.path(),
        ),
        "reset --refresh --mixed HEAD",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD"], repo_plain.path()),
        "reset --mixed HEAD",
    );

    let ls_refresh = libra_stdout(&["ls-files", "-s"], repo_refresh.path());
    let ls_plain = libra_stdout(&["ls-files", "-s"], repo_plain.path());
    assert_eq!(ls_refresh, ls_plain);
}

#[test]
fn rs06_refresh_soft_moves_head() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    assert_cli_success(
        &run_libra_command(&["reset", "--refresh", "--soft", "HEAD~1"], repo.path()),
        "reset --refresh --soft HEAD~1",
    );
    let head = libra_stdout(&["rev-parse", "HEAD"], repo.path());
    assert_eq!(head.trim(), one);
}

#[test]
fn rs06_refresh_hard_restores() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    fs::write(repo.path().join("file1"), "dirty worktree content\n")
        .expect("overwrite file1 in worktree");
    assert_cli_success(
        &run_libra_command(&["reset", "--refresh", "--hard"], repo.path()),
        "reset --refresh --hard",
    );
    let expected = run_libra_command(&["cat-file", "-p", "HEAD:file1"], repo.path());
    assert_cli_success(&expected, "cat-file -p HEAD:file1");
    let actual = fs::read(repo.path().join("file1")).expect("read restored file1");
    assert_eq!(actual, expected.stdout);
}

#[test]
fn rs06_refresh_pathspec_unstages() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    fs::write(repo.path().join("file2"), "modified file2\n").expect("modify file2");
    assert_cli_success(
        &run_libra_command(&["add", "file2"], repo.path()),
        "add modified file2",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--refresh", "HEAD", "--", "file2"], repo.path()),
        "reset --refresh HEAD -- file2",
    );
    let expected_blob = libra_stdout(&["rev-parse", "HEAD:file2"], repo.path())
        .trim()
        .to_string();
    let ls_line = libra_stdout(&["ls-files", "-s", "file2"], repo.path());
    let actual_blob = ls_line
        .split_whitespace()
        .nth(1)
        .expect("ls-files -s file2 must include blob id");
    assert_eq!(actual_blob, expected_blob);
}

// ===========================================================================
// Issue #660 I660-04: `reset --hard` exact Git index stat encoding & diff-files
// ===========================================================================

struct ParsedDebugStat {
    ctime: String,
    mtime: String,
    dev: u32,
    ino: u32,
    size: u32,
}

fn parse_ls_files_debug_stat(repo: &Path, rel_path: &str) -> ParsedDebugStat {
    let out = libra_stdout(&["ls-files", "--debug", rel_path], repo);
    let mut ctime = None;
    let mut mtime = None;
    let mut dev = None;
    let mut ino = None;
    let mut size = None;
    for line in out.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("ctime: ") {
            ctime = Some(val.to_string());
        } else if let Some(val) = trimmed.strip_prefix("mtime: ") {
            mtime = Some(val.to_string());
        } else if let Some(rest) = trimmed.strip_prefix("dev: ") {
            let (d, i) = rest
                .split_once("\tino: ")
                .unwrap_or_else(|| panic!("unexpected dev/ino line: {line}"));
            dev = Some(d.parse::<u32>().expect("parse dev u32"));
            ino = Some(i.parse::<u32>().expect("parse ino u32"));
        } else if let Some(rest) = trimmed.strip_prefix("size: ") {
            let (s, _) = rest
                .split_once("\tflags: ")
                .unwrap_or_else(|| panic!("unexpected size/flags line: {line}"));
            size = Some(s.parse::<u32>().expect("parse size u32"));
        }
    }
    ParsedDebugStat {
        ctime: ctime.unwrap_or_else(|| panic!("missing ctime in ls-files --debug:\n{out}")),
        mtime: mtime.unwrap_or_else(|| panic!("missing mtime in ls-files --debug:\n{out}")),
        dev: dev.unwrap_or_else(|| panic!("missing dev in ls-files --debug:\n{out}")),
        ino: ino.unwrap_or_else(|| panic!("missing ino in ls-files --debug:\n{out}")),
        size: size.unwrap_or_else(|| panic!("missing size in ls-files --debug:\n{out}")),
    }
}

fn expected_git_index_stat(path: &Path) -> ParsedDebugStat {
    let meta = fs::metadata(path).expect("read file metadata");
    #[cfg(unix)]
    let (ctime_sys, mtime_sys, dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        let ctime = std::time::UNIX_EPOCH
            + std::time::Duration::new(meta.ctime().max(0) as u64, meta.ctime_nsec().max(0) as u32);
        let mtime = std::time::UNIX_EPOCH
            + std::time::Duration::new(meta.mtime().max(0) as u64, meta.mtime_nsec().max(0) as u32);
        (ctime, mtime, meta.dev() as u32, meta.ino() as u32)
    };
    #[cfg(not(unix))]
    let (ctime_sys, mtime_sys, dev, ino) = {
        let created = meta.created().unwrap_or(std::time::UNIX_EPOCH);
        let modified = meta.modified().unwrap_or(created);
        (created, modified, 0u32, 0u32)
    };
    ParsedDebugStat {
        ctime: git_internal::internal::index::Time::from_system_time(ctime_sys).to_string(),
        mtime: git_internal::internal::index::Time::from_system_time(mtime_sys).to_string(),
        dev,
        ino,
        size: meta.len() as u32,
    }
}

fn run_reset_stat_hard_fixture() -> (tempfile::TempDir, ParsedDebugStat, ParsedDebugStat) {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &one], root),
        "reset --hard <one>",
    );
    let actual = parse_ls_files_debug_stat(root, "file2");
    let expected = expected_git_index_stat(&root.join("file2"));
    (repo, actual, expected)
}

#[test]
fn reset_stat_hard_ctime_exact() {
    let (_repo, actual, expected) = run_reset_stat_hard_fixture();
    assert_eq!(actual.ctime, expected.ctime);
}

#[test]
fn reset_stat_hard_mtime_exact() {
    let (_repo, actual, expected) = run_reset_stat_hard_fixture();
    assert_eq!(actual.mtime, expected.mtime);
}

#[test]
fn reset_stat_hard_dev_exact() {
    let (_repo, actual, expected) = run_reset_stat_hard_fixture();
    assert_eq!(actual.dev, expected.dev);
}

#[test]
fn reset_stat_hard_ino_exact() {
    let (_repo, actual, expected) = run_reset_stat_hard_fixture();
    assert_eq!(actual.ino, expected.ino);
}

#[test]
fn reset_stat_hard_size_exact() {
    let (_repo, actual, expected) = run_reset_stat_hard_fixture();
    assert_eq!(actual.size, expected.size);
}

#[test]
fn reset_stat_hard_diff_files_empty() {
    let (repo, _actual, _expected) = run_reset_stat_hard_fixture();
    let diff = run_libra_command(&["diff-files", "--name-only"], repo.path());
    assert_cli_success(&diff, "diff-files --name-only after reset --hard");
    assert!(
        diff.stdout.is_empty(),
        "expected empty diff-files --name-only after reset --hard, got: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

// ---------------------------------------------------------------------------
// RS-07 (issues/536.md): `--end-of-options`
// ---------------------------------------------------------------------------

fn rs07_ls_files_blob_id(root: &Path, file: &str) -> String {
    let out = run_libra_command(&["ls-files", "-s", "--", file], root);
    assert_cli_success(&out, "ls-files -s");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .next()
        .unwrap_or_else(|| panic!("empty ls-files -s for {file}"));
    line.split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("unexpected ls-files -s line: {line}"))
        .to_string()
}

#[test]
fn rs07_dash_named_branch_target() {
    let fx = rs_f_lin();
    let one = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^"], &fx.root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/--foo", "HEAD^"], &fx.root),
        "update-ref refs/heads/--foo HEAD^",
    );
    let out = run_libra_command(&["reset", "--hard", "--end-of-options", "--foo"], &fx.root);
    assert_cli_success(&out, "reset --hard --end-of-options --foo");
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &fx.root).stdout)
        .trim()
        .to_string();
    assert_eq!(head, one);
}

#[test]
fn rs07_pathspec_after_end_of_options() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "modified\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], &fx.root), "add file1");
    let out = run_libra_command(
        &["reset", "--end-of-options", "HEAD", "--", "file1"],
        &fx.root,
    );
    assert_cli_success(&out, "reset --end-of-options HEAD -- file1");
    let expected_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:file1"], &fx.root).stdout)
            .trim()
            .to_string();
    assert_eq!(rs07_ls_files_blob_id(&fx.root, "file1"), expected_blob);
}

#[test]
fn rs07_dash_target_with_pathspec() {
    let fx = rs_f_lin();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/--foo", "HEAD^"], &fx.root),
        "update-ref refs/heads/--foo HEAD^",
    );
    let out = run_libra_command(
        &["reset", "--end-of-options", "--foo", "--", "file1"],
        &fx.root,
    );
    assert_cli_success(&out, "reset --end-of-options --foo -- file1");
    let expected_blob =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^:file1"], &fx.root).stdout)
            .trim()
            .to_string();
    assert_eq!(rs07_ls_files_blob_id(&fx.root, "file1"), expected_blob);
}

#[test]
fn rs07_trailing_end_of_options() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("file1"), "dirty\n").unwrap();
    let out = run_libra_command(&["reset", "--hard", "--end-of-options"], &fx.root);
    assert_cli_success(&out, "reset --hard --end-of-options");
    let expected = run_libra_command(&["cat-file", "-p", "HEAD:file1"], &fx.root);
    assert_cli_success(&expected, "cat-file -p HEAD:file1");
    let actual = fs::read(fx.root.join("file1")).unwrap();
    assert_eq!(actual, expected.stdout);
}

#[test]
fn rs07_literal_path_after_separator() {
    let fx = rs_f_lin();
    fs::write(fx.root.join("--end-of-options"), "initial\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "--end-of-options"], &fx.root),
        "add -- --end-of-options",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add literal --end-of-options"], &fx.root),
        "commit literal --end-of-options",
    );
    fs::write(fx.root.join("--end-of-options"), "staged change\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--", "--end-of-options"], &fx.root),
        "re-add -- --end-of-options",
    );
    let out = run_libra_command(&["reset", "--", "--end-of-options"], &fx.root);
    assert_cli_success(&out, "reset -- --end-of-options");
    let expected_blob = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:--end-of-options"], &fx.root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        rs07_ls_files_blob_id(&fx.root, "--end-of-options"),
        expected_blob
    );
}

reset_refusal_gates!(
    E rs07_hard_as_revision__msg, rs07_hard_as_revision__code, rs07_hard_as_revision__exit,
      rs07_hard_as_revision__stdout, rs07_hard_as_revision__head, rs07_hard_as_revision__refs,
      rs07_hard_as_revision__reflog, rs07_hard_as_revision__index,
      rs07_hard_as_revision__merge_state, rs07_hard_as_revision__revert_state,
      rs07_hard_as_revision__sequence, rs07_hard_as_revision__tree;
    fixture = rs_f_lin,
    argv = &["reset", "--end-of-options", "--hard"],
    msg = "invalid reference: --hard"
);
reset_refusal_gates!(
    E rs07_json_as_revision__msg, rs07_json_as_revision__code, rs07_json_as_revision__exit,
      rs07_json_as_revision__stdout, rs07_json_as_revision__head, rs07_json_as_revision__refs,
      rs07_json_as_revision__reflog, rs07_json_as_revision__index,
      rs07_json_as_revision__merge_state, rs07_json_as_revision__revert_state,
      rs07_json_as_revision__sequence, rs07_json_as_revision__tree;
    fixture = rs_f_lin,
    argv = &["reset", "--end-of-options", "--json"],
    msg = "invalid reference: --json"
);
reset_refusal_gates!(
    E rs07_machine_as_revision__msg, rs07_machine_as_revision__code, rs07_machine_as_revision__exit,
      rs07_machine_as_revision__stdout, rs07_machine_as_revision__head, rs07_machine_as_revision__refs,
      rs07_machine_as_revision__reflog, rs07_machine_as_revision__index,
      rs07_machine_as_revision__merge_state, rs07_machine_as_revision__revert_state,
      rs07_machine_as_revision__sequence, rs07_machine_as_revision__tree;
    fixture = rs_f_lin,
    argv = &["reset", "--end-of-options", "--machine"],
    msg = "invalid reference: --machine"
);

// ---------------------------------------------------------------------------
// I660-21 (issues/660.md): merge/mixed stat refresh, real diff visibility,
// WorktreeRead error mapping, and failure rollback
// ---------------------------------------------------------------------------

#[test]
fn reset_stat_merge_mv_diff_files_empty() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Simulate `mv -f`: replace file2 with an identical copy at a new inode.
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "HEAD"], root),
        "reset --merge HEAD",
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after reset --merge HEAD");
    assert!(
        diff.stdout.is_empty(),
        "AC1 expected empty diff-files --name-only after reset --merge HEAD, got: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn reset_stat_mixed_head_diff_files_empty() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Drop file2 from index so `reset --mixed HEAD` must re-add it and refresh its stat.
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "file2"], root),
        "rm --cached file2",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD"], root),
        "reset --mixed HEAD",
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after reset --mixed HEAD");
    assert!(
        diff.stdout.is_empty(),
        "AC2 expected empty diff-files --name-only after reset --mixed HEAD, got: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn reset_stat_mixed_preserves_dirty_and_racy_clean() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Real content change of identical length (same-second racy-clean scenario) on file2,
    // plus an ordinary length-changing edit on file1.
    let orig_file2 = fs::read_to_string(root.join("file2")).unwrap();
    let same_len_edit: String = orig_file2
        .chars()
        .map(|c| if c == 'f' { 'F' } else { c })
        .collect();
    assert_eq!(same_len_edit.len(), orig_file2.len());
    assert_ne!(same_len_edit, orig_file2);
    fs::write(root.join("file2"), &same_len_edit).unwrap();
    fs::write(root.join("file1"), "real worktree modification\n").unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD"], root),
        "reset --mixed HEAD with dirty worktree",
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after dirty reset --mixed");
    let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
    assert!(
        reported.contains(&"file1") && reported.contains(&"file2"),
        "AC3 expected file1 and file2 to stay visible in diff-files, got: {reported:?}"
    );
}

#[test]
fn reset_stat_error_worktree_read_maps_error() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    let out = run_libra_command_with_env(
        &["reset", "--mixed", "HEAD"],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Error-Code: LBR-IO-001"),
        "AC4 expected LBR-IO-001 (ResetError::WorktreeRead), got stderr:\n{stderr}"
    );
    assert!(
        stderr.contains("injected stat refresh failure (stat)"),
        "AC4 expected injected stat refresh failure message, got stderr:\n{stderr}"
    );
}

#[test]
fn reset_stat_error_worktree_read_nonzero_exit() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();
    let out = run_libra_command_with_env(
        &["reset", "--mixed", "HEAD"],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat")],
    );
    assert!(
        !out.status.success() && out.status.code() == Some(128),
        "AC5 expected non-zero exit 128 on stat refresh error, got status={:?}, stderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn reset_stat_error_mixed_cli_restores_index() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Stage a change so pre-reset index differs from target commit `one`.
    fs::write(root.join("file1"), "staged before failed mixed reset\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    let out = run_libra_command_with_env(
        &["reset", "--mixed", &one],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat")],
    );
    assert!(
        !out.status.success(),
        "AC6 reset --mixed must fail when stat refresh fails"
    );
    let index_after = fs::read(root.join(".libra/index")).unwrap();
    assert_eq!(
        index_after, index_before,
        "AC6 pre-mutation index bytes must be preserved/restored on --mixed stat failure"
    );
}

#[test]
fn reset_stat_error_hard_cli_restores_dirty_worktree() {
    let (repo, one, two) = setup_rs01_linear_repo();
    let root = repo.path();

    let dirty_bytes = b"dirty worktree content that must survive failed reset --hard\n";
    fs::write(root.join("file1"), dirty_bytes).unwrap();
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    let out = run_libra_command_with_env(
        &["reset", "--hard", &one],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat")],
    );
    assert!(
        !out.status.success(),
        "AC7 reset --hard must fail when stat refresh fails"
    );
    let actual_worktree = fs::read(root.join("file1")).unwrap();
    assert_eq!(
        actual_worktree.as_slice(),
        dirty_bytes,
        "AC7 dirty worktree bytes must be restored on --hard stat failure"
    );
    let index_after = fs::read(root.join(".libra/index")).unwrap();
    assert_eq!(
        index_after, index_before,
        "AC7 pre-mutation index bytes must be restored on --hard stat failure"
    );
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after, two, "AC7 HEAD must remain at pre-reset commit");
}

// ---------------------------------------------------------------------------
// I660-18: `reset --hard`/`--merge` stat refresh failure preserves pre-command HEAD
// ---------------------------------------------------------------------------

fn assert_reset_stat_refresh_failure_keeps_head(mode_flag: &str, fail_mode: &str) {
    let (repo, one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    let out = run_libra_command_with_env(
        &["reset", mode_flag, &one],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", fail_mode)],
    );
    assert!(
        !out.status.success(),
        "reset {mode_flag} must fail when stat refresh injects '{fail_mode}' error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "expected LBR-IO-001 on reset {mode_flag} ({fail_mode}), got stderr:\n{stderr}"
    );
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        head_after, two,
        "HEAD must remain at pre-command commit {two} when reset {mode_flag} ({fail_mode}) fails"
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_before,
        "index must remain unchanged when reset {mode_flag} ({fail_mode}) fails before ref update"
    );
}

#[test]
fn reset_stat_error_hard_stat_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--hard", "stat");
}

#[test]
fn reset_stat_error_hard_content_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--hard", "content");
}

#[test]
fn reset_stat_error_hard_racy_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--hard", "racy");
}

#[test]
fn reset_stat_error_merge_stat_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--merge", "stat");
}

#[test]
fn reset_stat_error_merge_content_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--merge", "content");
}

#[test]
fn reset_stat_error_merge_racy_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--merge", "racy");
}

#[test]
fn reset_invalid_core_filemode_fails() {
    let (repo, one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "core.fileMode", "not-a-bool"], root),
        "set invalid core.fileMode",
    );
    let out = run_libra_command(&["reset", "--mixed", &one], root);
    assert!(
        !out.status.success(),
        "reset --mixed must fail on invalid core.fileMode instead of defaulting to true"
    );
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        head_after, two,
        "HEAD must remain unchanged when config read fails"
    );
}

// ---------------------------------------------------------------------------
// RS-09 (issues/536.md): `--pathspec-from-file` newline C-style quote decoding
// ---------------------------------------------------------------------------

fn rs_f_pff_with_list(list_bytes: &[u8]) -> RsFixture {
    let fx = rs_f_lin();
    fs::write(fx.root.join("fileA.t"), "A\n").unwrap();
    fs::write(fx.root.join("fileB.t"), "B\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "fileB.t"], &fx.root),
        "add fileA.t fileB.t",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add fileA.t and fileB.t"], &fx.root),
        "commit fileA.t and fileB.t",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "fileA.t"], &fx.root),
        "rm fileA.t",
    );
    fs::write(fx.root.join("list"), list_bytes).unwrap();
    fx
}

fn rs_f_pff() -> RsFixture {
    rs_f_pff_with_list(b"fileA.t\n")
}

fn rs_f_pff_badly_quoted() -> RsFixture {
    rs_f_pff_with_list(b"\"bad\n")
}

fn rs_f_pff_empty_only() -> RsFixture {
    rs_f_pff_with_list(b"\"\"\n")
}

fn rs_f_pff_empty_mixed() -> RsFixture {
    rs_f_pff_with_list(b"fileA.t\n\"\"\n")
}

#[test]
fn rs09_quoted_line_decoded() {
    let fx = rs_f_pff_with_list(b"\"file\\101.t\"\n");
    let out = run_libra_command(&["reset", "--pathspec-from-file=list"], &fx.root);
    assert_cli_success(&out, "rs09_quoted_line_decoded");
    let expected_blob = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD:fileA.t"], &fx.root).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(rs07_ls_files_blob_id(&fx.root, "fileA.t"), expected_blob);
}

#[test]
fn rs09_nul_mode_not_decoded() {
    let fx = rs_f_pff_with_list(b"\"file\\101.t\"\0");
    let index_before = fs::read(fx.root.join(".libra/index")).unwrap();
    let out = run_libra_command(
        &["reset", "--pathspec-from-file=list", "--pathspec-file-nul"],
        &fx.root,
    );
    // GAW-02 (TC-2605 / t7107#9): in NUL mode, `"file\101.t"` is NOT C-decoded
    // into `fileA.t`, so it matches nothing and exits 0 without touching index.
    assert_cli_success(&out, "rs09_nul_mode_not_decoded");
    assert_eq!(
        fs::read(fx.root.join(".libra/index")).unwrap(),
        index_before,
        "NUL mode must not C-decode '\"file\\101.t\"' into fileA.t"
    );
}

const RS09_MSG_BADLY_QUOTED: &str =
    "line is badly quoted in --pathspec-from-file: unterminated quoted path: \"bad";
const RS09_MSG_EMPTY: &str =
    "empty string is not a valid pathspec. please use . instead if you meant to match all paths";

reset_refusal_gates!(
    Q rs09_badly_quoted__msg, rs09_badly_quoted__code, rs09_badly_quoted__exit,
      rs09_badly_quoted__stdout, rs09_badly_quoted__head, rs09_badly_quoted__refs,
      rs09_badly_quoted__reflog, rs09_badly_quoted__index,
      rs09_badly_quoted__merge_state, rs09_badly_quoted__revert_state,
      rs09_badly_quoted__sequence, rs09_badly_quoted__tree,
      rs09_badly_quoted__json, rs09_badly_quoted__machine_lines, rs09_badly_quoted__machine_json;
    fixture = rs_f_pff_badly_quoted,
    argv = &["reset", "--pathspec-from-file=list"],
    msg = RS09_MSG_BADLY_QUOTED
);

reset_refusal_gates!(
    P rs09_empty_only__msg, rs09_empty_only__code, rs09_empty_only__exit,
      rs09_empty_only__stdout, rs09_empty_only__head, rs09_empty_only__refs,
      rs09_empty_only__reflog, rs09_empty_only__index,
      rs09_empty_only__merge_state, rs09_empty_only__revert_state,
      rs09_empty_only__sequence, rs09_empty_only__tree,
      rs09_empty_only__json, rs09_empty_only__machine_lines, rs09_empty_only__machine_json;
    fixture = rs_f_pff_empty_only,
    argv = &["reset", "HEAD~1", "--pathspec-from-file=list"],
    msg = RS09_MSG_EMPTY
);

reset_refusal_gates!(
    P rs09_empty_mixed__msg, rs09_empty_mixed__code, rs09_empty_mixed__exit,
      rs09_empty_mixed__stdout, rs09_empty_mixed__head, rs09_empty_mixed__refs,
      rs09_empty_mixed__reflog, rs09_empty_mixed__index,
      rs09_empty_mixed__merge_state, rs09_empty_mixed__revert_state,
      rs09_empty_mixed__sequence, rs09_empty_mixed__tree,
      rs09_empty_mixed__json, rs09_empty_mixed__machine_lines, rs09_empty_mixed__machine_json;
    fixture = rs_f_pff_empty_mixed,
    argv = &["reset", "HEAD~1", "--pathspec-from-file=list"],
    msg = RS09_MSG_EMPTY
);

// ---------------------------------------------------------------------------
// RS-10 (issues/536.md): Git-aligned pathspec option conflict diagnostics
// ---------------------------------------------------------------------------

reset_refusal_gates!(
    U rs10_pff_with_patch__msg, rs10_pff_with_patch__code, rs10_pff_with_patch__exit,
      rs10_pff_with_patch__stdout, rs10_pff_with_patch__head, rs10_pff_with_patch__refs,
      rs10_pff_with_patch__reflog, rs10_pff_with_patch__index,
      rs10_pff_with_patch__merge_state, rs10_pff_with_patch__revert_state,
      rs10_pff_with_patch__sequence, rs10_pff_with_patch__tree,
      rs10_pff_with_patch__json, rs10_pff_with_patch__machine_lines, rs10_pff_with_patch__machine_json;
    fixture = rs_f_pff,
    argv = &["reset", "--pathspec-from-file=list", "--patch"],
    msg = "options '--pathspec-from-file' and '--patch' cannot be used together"
);

reset_refusal_gates!(
    U rs10_nul_without_pff__msg, rs10_nul_without_pff__code, rs10_nul_without_pff__exit,
      rs10_nul_without_pff__stdout, rs10_nul_without_pff__head, rs10_nul_without_pff__refs,
      rs10_nul_without_pff__reflog, rs10_nul_without_pff__index,
      rs10_nul_without_pff__merge_state, rs10_nul_without_pff__revert_state,
      rs10_nul_without_pff__sequence, rs10_nul_without_pff__tree,
      rs10_nul_without_pff__json, rs10_nul_without_pff__machine_lines, rs10_nul_without_pff__machine_json;
    fixture = rs_f_pff,
    argv = &["reset", "--pathspec-file-nul"],
    msg = "the option '--pathspec-file-nul' requires '--pathspec-from-file'"
);

reset_refusal_gates!(
    UH rs10_pff_with_pathspec__msg, rs10_pff_with_pathspec__code, rs10_pff_with_pathspec__exit,
       rs10_pff_with_pathspec__stdout, rs10_pff_with_pathspec__head, rs10_pff_with_pathspec__refs,
       rs10_pff_with_pathspec__reflog, rs10_pff_with_pathspec__index,
       rs10_pff_with_pathspec__merge_state, rs10_pff_with_pathspec__revert_state,
       rs10_pff_with_pathspec__sequence, rs10_pff_with_pathspec__tree,
       rs10_pff_with_pathspec__json, rs10_pff_with_pathspec__machine_lines,
       rs10_pff_with_pathspec__machine_json, rs10_pff_with_pathspec__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--pathspec-from-file=list", "--", "fileA.t"],
    msg = "'--pathspec-from-file' and pathspec arguments cannot be used together",
    hint = "provide pathspecs either on the command line or via --pathspec-from-file, not both."
);

reset_refusal_gates!(
    UH rs10_soft_with_paths__msg, rs10_soft_with_paths__code, rs10_soft_with_paths__exit,
       rs10_soft_with_paths__stdout, rs10_soft_with_paths__head, rs10_soft_with_paths__refs,
       rs10_soft_with_paths__reflog, rs10_soft_with_paths__index,
       rs10_soft_with_paths__merge_state, rs10_soft_with_paths__revert_state,
       rs10_soft_with_paths__sequence, rs10_soft_with_paths__tree,
       rs10_soft_with_paths__json, rs10_soft_with_paths__machine_lines,
       rs10_soft_with_paths__machine_json, rs10_soft_with_paths__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--soft", "--pathspec-from-file=list"],
    msg = "Cannot do soft reset with paths.",
    hint = "--soft only moves HEAD; use --mixed to reset index for specific paths."
);

reset_refusal_gates!(
    UH rs10_hard_with_paths__msg, rs10_hard_with_paths__code, rs10_hard_with_paths__exit,
       rs10_hard_with_paths__stdout, rs10_hard_with_paths__head, rs10_hard_with_paths__refs,
       rs10_hard_with_paths__reflog, rs10_hard_with_paths__index,
       rs10_hard_with_paths__merge_state, rs10_hard_with_paths__revert_state,
       rs10_hard_with_paths__sequence, rs10_hard_with_paths__tree,
       rs10_hard_with_paths__json, rs10_hard_with_paths__machine_lines,
       rs10_hard_with_paths__machine_json, rs10_hard_with_paths__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--hard", "--pathspec-from-file=list"],
    msg = "Cannot do hard reset with paths.",
    hint = "--hard updates the working tree; omit pathspecs or use --mixed for specific paths."
);

reset_refusal_gates!(
    UH rs10_soft_with_cli_path__msg, rs10_soft_with_cli_path__code, rs10_soft_with_cli_path__exit,
       rs10_soft_with_cli_path__stdout, rs10_soft_with_cli_path__head, rs10_soft_with_cli_path__refs,
       rs10_soft_with_cli_path__reflog, rs10_soft_with_cli_path__index,
       rs10_soft_with_cli_path__merge_state, rs10_soft_with_cli_path__revert_state,
       rs10_soft_with_cli_path__sequence, rs10_soft_with_cli_path__tree,
       rs10_soft_with_cli_path__json, rs10_soft_with_cli_path__machine_lines,
       rs10_soft_with_cli_path__machine_json, rs10_soft_with_cli_path__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--soft", "HEAD", "--", "fileB.t"],
    msg = "Cannot do soft reset with paths.",
    hint = "--soft only moves HEAD; use --mixed to reset index for specific paths."
);

reset_refusal_gates!(
    UH rs10_hard_with_cli_path__msg, rs10_hard_with_cli_path__code, rs10_hard_with_cli_path__exit,
       rs10_hard_with_cli_path__stdout, rs10_hard_with_cli_path__head, rs10_hard_with_cli_path__refs,
       rs10_hard_with_cli_path__reflog, rs10_hard_with_cli_path__index,
       rs10_hard_with_cli_path__merge_state, rs10_hard_with_cli_path__revert_state,
       rs10_hard_with_cli_path__sequence, rs10_hard_with_cli_path__tree,
       rs10_hard_with_cli_path__json, rs10_hard_with_cli_path__machine_lines,
       rs10_hard_with_cli_path__machine_json, rs10_hard_with_cli_path__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--hard", "HEAD", "--", "fileB.t"],
    msg = "Cannot do hard reset with paths.",
    hint = "--hard updates the working tree; omit pathspecs or use --mixed for specific paths."
);

reset_refusal_gates!(
    UH rs10_merge_with_paths__msg, rs10_merge_with_paths__code, rs10_merge_with_paths__exit,
       rs10_merge_with_paths__stdout, rs10_merge_with_paths__head, rs10_merge_with_paths__refs,
       rs10_merge_with_paths__reflog, rs10_merge_with_paths__index,
       rs10_merge_with_paths__merge_state, rs10_merge_with_paths__revert_state,
       rs10_merge_with_paths__sequence, rs10_merge_with_paths__tree,
       rs10_merge_with_paths__json, rs10_merge_with_paths__machine_lines,
       rs10_merge_with_paths__machine_json, rs10_merge_with_paths__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--merge", "HEAD", "--", "fileA.t"],
    msg = "Cannot do merge reset with paths.",
    hint = "--merge/--keep operate on the whole tree; omit pathspecs or use --mixed for specific paths."
);

reset_refusal_gates!(
    UH rs10_keep_with_paths__msg, rs10_keep_with_paths__code, rs10_keep_with_paths__exit,
       rs10_keep_with_paths__stdout, rs10_keep_with_paths__head, rs10_keep_with_paths__refs,
       rs10_keep_with_paths__reflog, rs10_keep_with_paths__index,
       rs10_keep_with_paths__merge_state, rs10_keep_with_paths__revert_state,
       rs10_keep_with_paths__sequence, rs10_keep_with_paths__tree,
       rs10_keep_with_paths__json, rs10_keep_with_paths__machine_lines,
       rs10_keep_with_paths__machine_json, rs10_keep_with_paths__hint;
    fixture = rs_f_pff,
    argv = &["reset", "--keep", "HEAD", "--", "fileA.t"],
    msg = "Cannot do keep reset with paths.",
    hint = "--merge/--keep operate on the whole tree; omit pathspecs or use --mixed for specific paths."
);

// ---------------------------------------------------------------------------
// I660-24 (issues/660.md): `reset --merge` exact Git index stat encoding
// ---------------------------------------------------------------------------

fn run_reset_stat_merge_fixture() -> (tempfile::TempDir, ParsedDebugStat, ParsedDebugStat) {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Replace unchanged `file2` with an identical copy at a new inode so the
    // pre-reset index stat is stale and `reset --merge` must actively refresh it.
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--merge", &one], root),
        "reset --merge <one>",
    );
    let actual = parse_ls_files_debug_stat(root, "file2");
    let expected = expected_git_index_stat(&root.join("file2"));
    (repo, actual, expected)
}

#[test]
fn reset_stat_merge_ctime_exact() {
    let (_repo, actual, expected) = run_reset_stat_merge_fixture();
    assert_eq!(actual.ctime, expected.ctime);
}

#[test]
fn reset_stat_merge_mtime_exact() {
    let (_repo, actual, expected) = run_reset_stat_merge_fixture();
    assert_eq!(actual.mtime, expected.mtime);
}

#[test]
fn reset_stat_merge_dev_exact() {
    let (_repo, actual, expected) = run_reset_stat_merge_fixture();
    assert_eq!(actual.dev, expected.dev);
}

#[test]
fn reset_stat_merge_ino_exact() {
    let (_repo, actual, expected) = run_reset_stat_merge_fixture();
    assert_eq!(actual.ino, expected.ino);
}

#[test]
fn reset_stat_merge_size_exact() {
    let (_repo, actual, expected) = run_reset_stat_merge_fixture();
    assert_eq!(actual.size, expected.size);
}

// ---------------------------------------------------------------------------
// I660-25 (issues/660.md): `reset --mixed` exact Git index stat encoding
// ---------------------------------------------------------------------------

fn run_reset_stat_mixed_fixture() -> (tempfile::TempDir, ParsedDebugStat, ParsedDebugStat) {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Replace unchanged `file2` with an identical copy at a new inode so the
    // pre-reset index stat is stale and `reset --mixed` must actively refresh it.
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", &one], root),
        "reset --mixed <one>",
    );
    let actual = parse_ls_files_debug_stat(root, "file2");
    let expected = expected_git_index_stat(&root.join("file2"));
    (repo, actual, expected)
}

#[test]
fn reset_stat_mixed_ctime_exact() {
    let (_repo, actual, expected) = run_reset_stat_mixed_fixture();
    assert_eq!(actual.ctime, expected.ctime);
}

#[test]
fn reset_stat_mixed_mtime_exact() {
    let (_repo, actual, expected) = run_reset_stat_mixed_fixture();
    assert_eq!(actual.mtime, expected.mtime);
}

#[test]
fn reset_stat_mixed_dev_exact() {
    let (_repo, actual, expected) = run_reset_stat_mixed_fixture();
    assert_eq!(actual.dev, expected.dev);
}

#[test]
fn reset_stat_mixed_ino_exact() {
    let (_repo, actual, expected) = run_reset_stat_mixed_fixture();
    assert_eq!(actual.ino, expected.ino);
}

#[test]
fn reset_stat_mixed_size_exact() {
    let (_repo, actual, expected) = run_reset_stat_mixed_fixture();
    assert_eq!(actual.size, expected.size);
}

/// I1041-08: `src/command/reset.rs` routes production index publishing through
/// `index_tx::publish` (updating the per-index epoch file).
#[test]
fn reset_routes_index_publish() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("a.txt"), "v1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );

    fs::write(root.join("a.txt"), "v2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );

    let index_path = root.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };

    let before_mixed = read_epoch();
    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD~1"], root),
        "reset --mixed HEAD~1",
    );
    let after_mixed = read_epoch();
    assert!(
        after_mixed > before_mixed,
        "reset --mixed must publish through index_tx::publish (before={before_mixed}, after={after_mixed})"
    );

    // Pathspec reset also publishes through `index_tx::publish`.
    fs::write(root.join("a.txt"), "v3\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add v3");
    let before_pathspec = read_epoch();
    assert_cli_success(
        &run_libra_command(&["reset", "--", "a.txt"], root),
        "reset -- a.txt",
    );
    let after_pathspec = read_epoch();
    assert!(
        after_pathspec > before_pathspec,
        "reset -- <path> must publish through index_tx::publish (before={before_pathspec}, after={after_pathspec})"
    );
}

/// I1041-08: `src/command/reset.rs` routes index deletion in
/// `restore_index_snapshot` through `index_tx::remove_index`, and `remove_index`
/// bumps the epoch while invalidating the resolve-undo journal.
#[test]
fn reset_routes_index_remove() {
    // 1. Verify `index_tx::remove_index` bumps epoch, removes index, and
    //    clears/invalidates resolve-undo validity under the same lock.
    let dir = tempdir().unwrap();
    let index_path = dir.path().join("index");
    let idx = git_internal::internal::index::Index::new();
    let s1 = libra::utils::index_tx::publish(&idx, &index_path).expect("publish initial index");
    assert!(index_path.exists());
    assert!(
        libra::utils::index_tx::is_valid(&index_path).expect("is_valid before remove"),
        "published index epoch must be valid before removal"
    );

    let s2 = libra::utils::index_tx::remove_index(&index_path).expect("remove_index");
    assert!(
        !index_path.exists(),
        "remove_index must delete the index file"
    );
    assert!(
        s2.epoch > s1.epoch,
        "remove_index must bump epoch (before={}, after={})",
        s1.epoch,
        s2.epoch
    );
    assert!(
        !libra::utils::index_tx::is_valid(&index_path).expect("is_valid after remove"),
        "resolve-undo journal must be invalid after remove_index"
    );

    // 2. Verify `src/command/reset.rs` uses `index_tx::remove_index` (not raw
    //    `fs::remove_file`) in `restore_index_snapshot`.
    let reset_src = fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/command/reset.rs"),
    )
    .expect("read src/command/reset.rs");
    let fn_start = reset_src
        .find("fn restore_index_snapshot(")
        .expect("restore_index_snapshot present in reset.rs");
    let fn_body = &reset_src[fn_start..fn_start + 500];
    assert!(
        fn_body.contains("index_tx::remove_index"),
        "restore_index_snapshot must delegate deletion to index_tx::remove_index:\n{fn_body}"
    );
    assert!(
        fn_body.contains("index_tx::publish_raw_bytes"),
        "restore_index_snapshot must delegate raw-byte restore to index_tx::publish_raw_bytes:\n{fn_body}"
    );
    assert!(
        !fn_body.contains("remove_file"),
        "restore_index_snapshot must not call fs::remove_file directly:\n{fn_body}"
    );
}

/// I1041-08: `src/command/stash.rs` routes production index publishing through
/// `index_tx::publish` (updating the per-index epoch file).
#[test]
fn stash_routes_index_publish() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("base.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    let index_path = root.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let read_epoch = || -> u64 {
        fs::read(&epoch_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<libra::utils::index_tx::EpochState>(&b).ok())
            .map_or(0, |s| s.epoch)
    };

    // Stage a change, edit worktree, and `stash push --keep-index`.
    fs::write(root.join("base.txt"), "staged\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "base.txt"], root), "stage");
    fs::write(root.join("base.txt"), "worktree\n").unwrap();

    let before_push = read_epoch();
    assert_cli_success(
        &run_libra_command(&["stash", "push", "--keep-index"], root),
        "stash push --keep-index",
    );
    let after_push = read_epoch();
    assert!(
        after_push > before_push,
        "stash push --keep-index must publish through index_tx::publish (before={before_push}, after={after_push})"
    );

    // Reset staged change and `stash pop --index` to exercise stash apply index publish.
    assert_cli_success(&run_libra_command(&["reset", "--hard"], root), "reset hard");
    let before_pop = read_epoch();
    assert_cli_success(
        &run_libra_command(&["stash", "pop", "--index"], root),
        "stash pop --index",
    );
    let after_pop = read_epoch();
    assert!(
        after_pop > before_pop,
        "stash pop --index must publish through index_tx::publish (before={before_pop}, after={after_pop})"
    );
}

// ---------------------------------------------------------------------------
// I660-05 (issues/660.md): `reset -- <pathspec>` success-path stat refresh,
// TC-2561, and unselected OID preservation
// ---------------------------------------------------------------------------

fn ls_files_stage_line(root: &Path, rel_path: &str) -> (String, String) {
    let out = run_libra_command(&["ls-files", "-s", "--", rel_path], root);
    assert_cli_success(&out, &format!("ls-files -s -- {rel_path}"));
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text
        .lines()
        .next()
        .unwrap_or_else(|| panic!("empty ls-files -s output for {rel_path}"));
    let mut parts = line.split_whitespace();
    let mode = parts
        .next()
        .unwrap_or_else(|| panic!("missing mode in ls-files -s line: {line}"))
        .to_string();
    let oid = parts
        .next()
        .unwrap_or_else(|| panic!("missing oid in ls-files -s line: {line}"))
        .to_string();
    (mode, oid)
}

#[test]
fn reset_stat_pathspec_content_match_hides_path() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Replace file1 with identical content at a new inode so its stat is stale.
    let contents = fs::read(root.join("file1")).unwrap();
    fs::write(root.join("file1.tmp"), &contents).unwrap();
    fs::rename(root.join("file1.tmp"), root.join("file1")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1",
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after reset -- file1");
    let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
    assert!(
        !reported.contains(&"file1"),
        "selected matching content path must not appear in diff-files, got: {reported:?}"
    );
}

#[test]
fn reset_stat_pathspec_type_match_hides_path() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("target.txt"), "target\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target.txt", root.join("sym")).unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "target.txt", "sym"], root),
            "add target.txt and sym",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "commit symlink", "--no-verify"], root),
            "commit symlink",
        );

        // Recreate symlink with identical target at a new inode.
        fs::remove_file(root.join("sym")).unwrap();
        std::os::unix::fs::symlink("target.txt", root.join("sym")).unwrap();

        assert_cli_success(
            &run_libra_command(&["reset", "--", "sym"], root),
            "reset -- sym",
        );
        let (mode, _) = ls_files_stage_line(root, "sym");
        assert_eq!(mode, "120000", "symlink mode must be preserved");
        let diff = run_libra_command(&["diff-files", "--name-only"], root);
        assert_cli_success(&diff, "diff-files --name-only after reset -- sym");
        let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
        assert!(
            !reported.contains(&"sym"),
            "selected matching symlink type must not appear in diff-files, got: {reported:?}"
        );
    }
    #[cfg(not(unix))]
    {
        assert_cli_success(
            &run_libra_command(&["add", "target.txt"], root),
            "add target.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "commit target", "--no-verify"], root),
            "commit target",
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--", "target.txt"], root),
            "reset -- target.txt",
        );
        let diff = run_libra_command(&["diff-files", "--name-only"], root);
        assert_cli_success(&diff, "diff-files --name-only");
        assert!(diff.stdout.is_empty());
    }
}

#[test]
fn reset_stat_pathspec_mode_match_hides_path() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    let script = root.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "run.sh"], root), "add run.sh");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit executable", "--no-verify"], root),
        "commit executable",
    );

    // Replace run.sh with identical content and mode at a new inode.
    let tmp = root.join("run.sh.tmp");
    fs::write(&tmp, "#!/bin/sh\necho ok\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::rename(&tmp, &script).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--", "run.sh"], root),
        "reset -- run.sh",
    );
    #[cfg(unix)]
    {
        let (mode, _) = ls_files_stage_line(root, "run.sh");
        assert_eq!(mode, "100755", "executable mode must be preserved");
    }
    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after reset -- run.sh");
    let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
    assert!(
        !reported.contains(&"run.sh"),
        "selected matching executable mode path must not appear in diff-files, got: {reported:?}"
    );
}

#[test]
fn reset_stat_mixed_pathspec_tc2561_diff_files_empty() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], root),
        "reset --hard (TC-2561 setup)",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1 (TC-2561)",
    );
    let diff = run_libra_command(&["diff-files", "--exit-code"], root);
    assert_eq!(
        diff.status.code(),
        Some(0),
        "TC-2561 diff-files --exit-code must exit 0, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(diff.stdout.is_empty());
}

#[test]
fn reset_stat_mixed_pathspec_tc2561_diff_index_cached_empty() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], root),
        "reset --hard (TC-2561 setup)",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1 (TC-2561)",
    );
    let diff = run_libra_command(&["diff-index", "--cached", "--exit-code", "HEAD"], root);
    assert_eq!(
        diff.status.code(),
        Some(0),
        "TC-2561 diff-index --cached --exit-code HEAD must exit 0, stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&diff.stdout),
        String::from_utf8_lossy(&diff.stderr)
    );
    assert!(diff.stdout.is_empty());
}

#[test]
fn reset_stat_mixed_pathspec_preserves_selected_real_diff() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    fs::write(root.join("file1"), "real worktree modification\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");
    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1",
    );

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only after dirty pathspec reset");
    let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
    assert!(
        reported.contains(&"file1"),
        "real content difference on selected path must stay visible, got: {reported:?}"
    );
}

#[test]
fn reset_stat_pathspec_preserves_unselected_oid() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    fs::write(root.join("file1"), "staged file1 edit\n").unwrap();
    fs::write(root.join("file2"), "staged file2 edit\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file1", "file2"], root),
        "add file1 file2",
    );
    let (_, file2_oid_before) = ls_files_stage_line(root, "file2");

    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1",
    );
    let (_, file2_oid_after) = ls_files_stage_line(root, "file2");
    assert_eq!(
        file2_oid_after, file2_oid_before,
        "unselected staged entry OID must stay unchanged"
    );
}

// ---------------------------------------------------------------------------
// I660-22 & I660-23 (issues/660.md): pathspec stat/content/racy refresh
// failures, index preservation, and unselected mode/cached visibility
// ---------------------------------------------------------------------------

fn run_pathspec_refresh_failure_fixture(
    fail_mode: &str,
) -> (tempfile::TempDir, std::process::Output, Vec<u8>) {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Stage an edit on file1 so pre-command index differs from HEAD.
    fs::write(root.join("file1"), "staged before failed pathspec reset\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    let out = run_libra_command_with_env(
        &["reset", "--", "file1"],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", fail_mode)],
    );
    (repo, out, index_before)
}

#[test]
fn reset_stat_error_pathspec_stat_code() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("stat");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "pathspec stat failure must return LBR-IO-001, got stderr:\n{stderr}"
    );
}

#[test]
fn reset_stat_error_pathspec_stat_exit() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("stat");
    assert!(
        !out.status.success(),
        "pathspec stat failure must exit non-zero, status={:?}",
        out.status
    );
}

#[test]
fn reset_stat_error_pathspec_stat_preserves_index() {
    let (repo, out, index_before) = run_pathspec_refresh_failure_fixture("stat");
    assert!(!out.status.success());
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        index_before,
        "pathspec stat failure must leave pre-command index bytes unchanged"
    );
}

#[test]
fn reset_stat_error_pathspec_content_code() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("content");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "pathspec content failure must return LBR-IO-001, got stderr:\n{stderr}"
    );
}

#[test]
fn reset_stat_error_pathspec_content_exit() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("content");
    assert!(
        !out.status.success(),
        "pathspec content failure must exit non-zero, status={:?}",
        out.status
    );
}

#[test]
fn reset_stat_error_pathspec_content_preserves_index() {
    let (repo, out, index_before) = run_pathspec_refresh_failure_fixture("content");
    assert!(!out.status.success());
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        index_before,
        "pathspec content failure must leave pre-command index bytes unchanged"
    );
}

#[test]
fn reset_stat_error_pathspec_racy_code() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("racy");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "pathspec racy failure must return LBR-IO-001, got stderr:\n{stderr}"
    );
}

#[test]
fn reset_stat_error_pathspec_racy_exit() {
    let (_repo, out, _index_before) = run_pathspec_refresh_failure_fixture("racy");
    assert!(
        !out.status.success(),
        "pathspec racy failure must exit non-zero, status={:?}",
        out.status
    );
}

#[test]
fn reset_stat_error_pathspec_racy_preserves_index() {
    let (repo, out, index_before) = run_pathspec_refresh_failure_fixture("racy");
    assert!(!out.status.success());
    assert_eq!(
        fs::read(repo.path().join(".libra/index")).unwrap(),
        index_before,
        "pathspec racy failure must leave pre-command index bytes unchanged"
    );
}

#[test]
fn reset_stat_pathspec_preserves_unselected_mode() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["update-index", "--chmod=+x", "file2"], root),
        "chmod +x file2 in index",
    );
    fs::write(root.join("file1"), "staged change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");

    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1",
    );
    let (mode, _) = ls_files_stage_line(root, "file2");
    assert_eq!(
        mode, "100755",
        "unselected entry mode must stay 100755 after pathspec reset"
    );
}

#[test]
fn reset_stat_pathspec_reports_unselected_cached() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["update-index", "--chmod=+x", "file2"], root),
        "chmod +x file2 in index",
    );
    fs::write(root.join("file1"), "staged change\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");

    assert_cli_success(
        &run_libra_command(&["reset", "--", "file1"], root),
        "reset -- file1",
    );
    let diff = run_libra_command(&["diff", "--cached", "--name-only"], root);
    assert_cli_success(&diff, "diff --cached --name-only");
    let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
    assert!(
        reported.contains(&"file2"),
        "diff --cached must still report unselected mode-changed file2, got: {reported:?}"
    );
}

// ---------------------------------------------------------------------------
// I660-19 (issues/660.md): `mixed` and pathspec refresh failure keeps HEAD
// ---------------------------------------------------------------------------

#[test]
fn reset_stat_error_mixed_stat_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--mixed", "stat");
}

#[test]
fn reset_stat_error_mixed_content_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--mixed", "content");
}

#[test]
fn reset_stat_error_mixed_racy_keeps_head() {
    assert_reset_stat_refresh_failure_keeps_head("--mixed", "racy");
}

fn assert_pathspec_stat_refresh_failure_keeps_head(fail_mode: &str) {
    let (repo, one, two) = setup_rs01_linear_repo();
    let root = repo.path();
    let index_before = fs::read(root.join(".libra/index")).unwrap();

    let out = run_libra_command_with_env(
        &["reset", &one, "--", "file1"],
        root,
        &[("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", fail_mode)],
    );
    assert!(
        !out.status.success(),
        "reset <one> -- file1 must fail when stat refresh injects '{fail_mode}' error"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001"),
        "expected LBR-IO-001 on pathspec ({fail_mode}), got stderr:\n{stderr}"
    );
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(
        head_after, two,
        "HEAD must stay at {two} on pathspec ({fail_mode}) failure"
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_before,
        "index must remain unchanged on pathspec ({fail_mode}) failure"
    );
}

#[test]
fn reset_stat_error_pathspec_stat_keeps_head() {
    assert_pathspec_stat_refresh_failure_keeps_head("stat");
}

#[test]
fn reset_stat_error_pathspec_content_keeps_head() {
    assert_pathspec_stat_refresh_failure_keeps_head("content");
}

#[test]
fn reset_stat_error_pathspec_racy_keeps_head() {
    assert_pathspec_stat_refresh_failure_keeps_head("racy");
}

// ---------------------------------------------------------------------------
// I660-10 (issues/660.md): pathspec full-index refresh, assume_valid,
// symlinked parent protection, and type-change visibility
// ---------------------------------------------------------------------------

#[test]
fn reset_stat_mixed_pathspec_refreshes_unselected_dirty_stat_like_git() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Dirty the stat of UNSELECTED `file2` while keeping identical content.
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root),
        "reset --mixed HEAD -- file1",
    );

    let actual = parse_ls_files_debug_stat(root, "file2");
    let expected = expected_git_index_stat(&root.join("file2"));
    assert_eq!(actual.ctime, expected.ctime);
    assert_eq!(actual.mtime, expected.mtime);
    assert_eq!(actual.dev, expected.dev);
    assert_eq!(actual.ino, expected.ino);
    assert_eq!(actual.size, expected.size);

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&diff, "diff-files --name-only");
    assert!(
        diff.stdout.is_empty(),
        "unselected unchanged file2 must have refreshed stat, got diff-files:\n{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn reset_stat_mixed_pathspec_preserves_assume_valid() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // Mark unselected `file2` with CE_VALID (`assume_valid = true`).
    let index_path = root.join(".libra/index");
    let mut index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    let mut entry = index.remove("file2", 0).expect("file2 in index");
    entry.flags.assume_valid = true;
    index.update(entry);
    libra::utils::index_tx::publish(&index, &index_path).expect("publish index");

    fs::write(root.join("file1"), "staged edit\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "file1"], root), "add file1");

    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root),
        "reset --mixed HEAD -- file1",
    );

    let reloaded = git_internal::internal::index::Index::load(&index_path).expect("reload index");
    let file2 = reloaded.get("file2", 0).expect("file2 still tracked");
    assert!(
        file2.flags.assume_valid,
        "reset pathspec refresh must preserve assume_valid (CE_VALID) on unselected entries"
    );
}

#[test]
fn reset_stat_mixed_pathspec_reports_type_change() {
    let (repo, _one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    #[cfg(unix)]
    {
        // Replace tracked regular file `file2` with a symlink pointing to an
        // outside file containing identical bytes so only a real type check
        // catches the replacement.
        let outside = tempdir().unwrap();
        let contents = fs::read(root.join("file2")).unwrap();
        let outside_file = outside.path().join("same.txt");
        fs::write(&outside_file, &contents).unwrap();
        fs::remove_file(root.join("file2")).unwrap();
        std::os::unix::fs::symlink(&outside_file, root.join("file2")).unwrap();

        assert_cli_success(
            &run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root),
            "reset --mixed HEAD -- file1",
        );

        let diff = run_libra_command(&["diff-files", "--name-only"], root);
        assert_cli_success(&diff, "diff-files --name-only after type change");
        let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
        assert!(
            reported.contains(&"file2"),
            "symlink<->regular type change must stay reported in diff-files, got: {reported:?}"
        );
    }
    #[cfg(not(unix))]
    {
        // On non-Unix, replace `file2` with a directory (type change).
        fs::remove_file(root.join("file2")).unwrap();
        fs::create_dir(root.join("file2")).unwrap();
        assert_cli_success(
            &run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root),
            "reset --mixed HEAD -- file1",
        );
        let diff = run_libra_command(&["diff-files", "--name-only"], root);
        assert_cli_success(&diff, "diff-files --name-only");
        let reported: Vec<&str> = std::str::from_utf8(&diff.stdout).unwrap().lines().collect();
        assert!(reported.contains(&"file2"));
    }
}

#[test]
fn reset_stat_mixed_symlinked_parent_does_not_follow_outside_worktree() {
    #[cfg(unix)]
    {
        let repo = tempdir().unwrap();
        let root = repo.path();
        init_repo_via_cli(root);
        configure_identity_via_cli(root);

        fs::write(root.join("file1"), "one\n").unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(root.join("sub/tracked.txt"), "same\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "file1", "sub/tracked.txt"], root),
            "add initial files",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
            "commit init",
        );

        let before = parse_ls_files_debug_stat(root, "sub/tracked.txt");

        // Replace `sub/` with a symlink pointing outside the worktree to a
        // directory containing an identical `tracked.txt`.
        let outside = tempdir().unwrap();
        let outside_file = outside.path().join("tracked.txt");
        fs::write(&outside_file, "same\n").unwrap();
        let outside_stat = expected_git_index_stat(&outside_file);

        fs::remove_file(root.join("sub/tracked.txt")).unwrap();
        fs::remove_dir(root.join("sub")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();

        assert_cli_success(
            &run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root),
            "reset --mixed HEAD -- file1 with symlinked parent",
        );

        let after = parse_ls_files_debug_stat(root, "sub/tracked.txt");
        assert_eq!(
            after.ino, before.ino,
            "symlinked parent entry must not be refreshed with outside inode"
        );
        assert_eq!(
            after.mtime, before.mtime,
            "symlinked parent entry must keep its previous mtime"
        );
        assert_ne!(
            after.ino, outside_stat.ino,
            "must never write outside target inode into the index"
        );
    }
}

#[test]
fn reset_stat_mixed_symlinked_parent_non_unix_returns_err() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("file1"), "one\n").unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(root.join("sub/tracked.txt"), "same\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file1", "sub/tracked.txt"], root),
        "add initial files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit init",
    );

    let outside = tempdir().unwrap();
    fs::write(outside.path().join("tracked.txt"), "same\n").unwrap();
    fs::remove_file(root.join("sub/tracked.txt")).unwrap();
    fs::remove_dir(root.join("sub")).unwrap();

    #[cfg(unix)]
    std::os::unix::fs::symlink(outside.path(), root.join("sub")).unwrap();
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(outside.path(), root.join("sub")).is_err() {
        return;
    }

    let index_before = fs::read(root.join(".libra/index")).unwrap();

    #[cfg(unix)]
    let out = run_libra_command_with_env(
        &["reset", "--mixed", "HEAD", "--", "file1"],
        root,
        &[("LIBRA_TEST_REFRESH_SIMULATE_NON_UNIX", "1")],
    );
    #[cfg(not(unix))]
    let out = run_libra_command(&["reset", "--mixed", "HEAD", "--", "file1"], root);

    assert!(
        !out.status.success(),
        "non-Unix symlinked parent must fail closed with Err"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-IO-001") && stderr.contains("symlink"),
        "expected LBR-IO-001 symlink rejection diagnostic, got stderr:\n{stderr}"
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).unwrap(),
        index_before,
        "failed non-Unix symlink rejection must leave index bytes unchanged"
    );
}

// ---------------------------------------------------------------------------
// I660-06 (issues/660.md): `reset --no-refresh` mode-level gating (including
// pathspec)
// ---------------------------------------------------------------------------

#[test]
fn reset_no_refresh_mixed_unreplaced_keeps_dirty_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // `file2` has identical OID/mode in `one` and `two`; make its stat stale.
    let before = parse_ls_files_debug_stat(root, "file2");
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();
    let disk = expected_git_index_stat(&root.join("file2"));
    #[cfg(unix)]
    assert_ne!(before.ino, disk.ino, "fixture must produce a new inode");
    #[cfg(not(unix))]
    let _ = disk;

    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "--no-refresh", &one], root),
        "reset --mixed --no-refresh <one>",
    );

    let after = parse_ls_files_debug_stat(root, "file2");
    assert_eq!(
        after.ctime, before.ctime,
        "unreplaced entry must keep pre-reset dirty ctime"
    );
    assert_eq!(
        after.mtime, before.mtime,
        "unreplaced entry must keep pre-reset dirty mtime"
    );
    assert_eq!(
        after.dev, before.dev,
        "unreplaced entry must keep pre-reset dirty dev"
    );
    assert_eq!(
        after.ino, before.ino,
        "unreplaced entry must keep pre-reset dirty ino"
    );
    assert_eq!(
        after.size, before.size,
        "unreplaced entry must keep pre-reset size"
    );
}

#[test]
fn reset_no_refresh_mixed_replaced_writes_zero_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    // `file1` differs between `two` and `one`, so reset replaces it from tree `one`.
    assert_cli_success(
        &run_libra_command(&["reset", "--mixed", "--no-refresh", &one], root),
        "reset --mixed --no-refresh <one>",
    );

    let after = parse_ls_files_debug_stat(root, "file1");
    assert_eq!(after.ctime, "0:0", "replaced entry must write zero ctime");
    assert_eq!(after.mtime, "0:0", "replaced entry must write zero mtime");
    assert_eq!(after.dev, 0, "replaced entry must write zero dev");
    assert_eq!(after.ino, 0, "replaced entry must write zero ino");
}

#[test]
fn reset_no_refresh_mixed_pathspec_unreplaced_keeps_dirty_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    let before = parse_ls_files_debug_stat(root, "file2");
    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(
            &["reset", "--mixed", "--no-refresh", &one, "--", "file1"],
            root,
        ),
        "reset --mixed --no-refresh <one> -- file1",
    );

    let after = parse_ls_files_debug_stat(root, "file2");
    assert_eq!(after.ctime, before.ctime);
    assert_eq!(after.mtime, before.mtime);
    assert_eq!(after.dev, before.dev);
    assert_eq!(after.ino, before.ino);
    assert_eq!(after.size, before.size);
}

#[test]
fn reset_no_refresh_mixed_pathspec_replaced_writes_zero_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["reset", "--mixed", "--no-refresh", &one, "--", "file1"],
            root,
        ),
        "reset --mixed --no-refresh <one> -- file1",
    );

    let after = parse_ls_files_debug_stat(root, "file1");
    assert_eq!(
        after.ctime, "0:0",
        "pathspec-replaced entry must write zero ctime under --no-refresh"
    );
    assert_eq!(
        after.mtime, "0:0",
        "pathspec-replaced entry must write zero mtime under --no-refresh"
    );
    assert_eq!(after.dev, 0);
    assert_eq!(after.ino, 0);
}

#[test]
fn reset_no_refresh_hard_still_refreshes_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "--no-refresh", &one], root),
        "reset --hard --no-refresh <one>",
    );

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(
        &diff,
        "diff-files --name-only after reset --hard --no-refresh",
    );
    assert!(
        diff.stdout.is_empty(),
        "reset --hard --no-refresh must still refresh stat, got diff-files:\n{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn reset_no_refresh_merge_still_refreshes_stat() {
    let (repo, one, _two) = setup_rs01_linear_repo();
    let root = repo.path();

    let contents = fs::read(root.join("file2")).unwrap();
    fs::write(root.join("file2.tmp"), &contents).unwrap();
    fs::rename(root.join("file2.tmp"), root.join("file2")).unwrap();

    assert_cli_success(
        &run_libra_command(&["reset", "--merge", "--no-refresh", &one], root),
        "reset --merge --no-refresh <one>",
    );

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(
        &diff,
        "diff-files --name-only after reset --merge --no-refresh",
    );
    assert!(
        diff.stdout.is_empty(),
        "reset --merge --no-refresh must still refresh stat, got diff-files:\n{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[test]
fn lf08_icase_reset_regression() {
    let repo = super::case_sensitive_tempdir();
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo")).expect("mkdir fOo");
    fs::create_dir_all(root.join("foo")).expect("mkdir foo");
    fs::write(root.join("fOo/BAR.txt"), "base-mixed\n").expect("write fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "base-lower\n").expect("write foo/BAR.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    fs::write(root.join("fOo/BAR.txt"), "staged-mixed\n").expect("edit fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "staged-lower\n").expect("edit foo/BAR.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "stage edits");

    let out = run_libra_command(&["reset", "--", ":(icase)bar.txt"], &root.join("fOo"));
    assert_cli_success(&out, "reset :(icase)bar.txt from fOo");

    let cached = run_libra_command(&["diff", "--cached", "--name-only"], root);
    assert_cli_success(&cached, "diff --cached --name-only");
    let staged_names: Vec<&str> = std::str::from_utf8(&cached.stdout)
        .expect("utf8 diff output")
        .lines()
        .collect();
    assert_eq!(
        staged_names,
        vec!["foo/BAR.txt"],
        "only fOo/BAR.txt must be unstaged; foo/BAR.txt must remain staged"
    );
}

/// GAW-13 / WC-10 AC5 (#1013, upstream `t/t6415-merge-dir-to-symlink.sh#1,#4,#5,#15`,
/// TC-1926): `reset --hard main` succeeds during dir-to-symlink history transitions,
/// and `merge -s recursive main` refuses/conflicts without losing untracked `a/b/c/e`.
#[cfg(unix)]
#[test]
fn reset_hard_main_t6415_merge_keeps_untracked() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().expect("create t6415 tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // t6415#1: create a/b/c/d, a/b-2/c/d, a/x -> commit & tag `start`,
    // then replace directory `a/b` with symlink `a/b -> b-2` and commit on `main`.
    fs::create_dir_all(root.join("a/b/c")).expect("mkdir a/b/c");
    fs::create_dir_all(root.join("a/b-2/c")).expect("mkdir a/b-2/c");
    fs::write(root.join("a/b/c/d"), "").expect("write a/b/c/d");
    fs::write(root.join("a/b-2/c/d"), "").expect("write a/b-2/c/d");
    fs::write(root.join("a/x"), "").expect("write a/x");
    assert_cli_success(
        &run_libra_command(&["add", "-A"], root),
        "t6415#1 add start",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "start", "--no-verify"], root),
        "t6415#1 commit start",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "start"], root),
        "t6415#1 tag start",
    );

    assert_cli_success(
        &run_libra_command(&["rm", "-rf", "a/b"], root),
        "t6415#1 rm -rf a/b",
    );
    symlink("b-2", root.join("a/b")).expect("create symlink a/b -> b-2");
    assert_cli_success(
        &run_libra_command(&["add", "a/b"], root),
        "t6415#1 add symlink",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "replace a/b with symlink", "--no-verify"],
            root,
        ),
        "t6415#1 commit symlink on main",
    );

    // t6415#4: checkout HEAD^0, reset --hard main, checkout start^0.
    assert_cli_success(
        &run_libra_command(&["checkout", "HEAD^0"], root),
        "t6415#4 checkout HEAD^0",
    );
    let reset_main = run_libra_command(&["reset", "--hard", "main"], root);
    assert_cli_success(&reset_main, "t6415#4 reset --hard main");
    assert_cli_success(
        &run_libra_command(&["checkout", "start^0"], root),
        "t6415#4 checkout start^0",
    );

    // t6415#5: reset --hard, edit a/x, commit & tag `baseline`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], root),
        "t6415#5 reset --hard",
    );
    fs::write(root.join("a/x"), "x\n").expect("write a/x");
    assert_cli_success(&run_libra_command(&["add", "a/x"], root), "t6415#5 add a/x");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "baseline", "--no-verify"], root),
        "t6415#5 commit baseline",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "baseline"], root),
        "t6415#5 tag baseline",
    );

    // t6415#15 (TC-1926): reset --hard, checkout baseline^0, create untracked
    // a/b/c/e inside directory a/b, then `merge -s recursive main`.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard"], root),
        "t6415#15 reset --hard",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "baseline^0"], root),
        "t6415#15 checkout baseline^0",
    );
    fs::write(root.join("a/b/c/e"), "untracked-precious\n").expect("write untracked a/b/c/e");

    let merge_out = run_libra_command(&["merge", "-s", "recursive", "main"], root);
    assert!(
        !merge_out.status.success(),
        "t6415#15 merge -s recursive main must exit non-zero when untracked a/b/c/e blocks dir->symlink takeover;\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&merge_out.stdout),
        String::from_utf8_lossy(&merge_out.stderr),
    );

    let untracked_meta =
        fs::symlink_metadata(root.join("a/b/c/e")).expect("untracked a/b/c/e must remain on disk");
    assert!(
        untracked_meta.file_type().is_file(),
        "a/b/c/e must remain a regular file"
    );
    assert_eq!(
        fs::read_to_string(root.join("a/b/c/e")).expect("read a/b/c/e"),
        "untracked-precious\n",
        "untracked a/b/c/e contents must be preserved intact"
    );

    let sibling_meta =
        fs::symlink_metadata(root.join("a/b-2/c/d")).expect("a/b-2/c/d must remain on disk");
    assert!(
        sibling_meta.file_type().is_file(),
        "a/b-2/c/d must remain a regular file"
    );
}

/// GAW-13 AC2 & AC3 (#1013, Comment #1 `t7512-status-help.sh` cascade chain):
/// `reset --hard main` succeeds across conflicted merge, detached HEAD,
/// conflicted cherry-pick, conflicted rebase, and branch switches without ever
/// triggering `refusing to reset to locked branch 'main'`, while genuinely
/// Libra-managed branches (`intent`, `traces`, `agent-traces`) remain locked.
#[test]
fn reset_hard_main_t7512_cascade_chain() {
    let repo = tempdir().expect("create t7512 cascade tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("shared.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch -c side",
    );
    fs::write(root.join("shared.txt"), "side\n").expect("write side");
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side change", "--no-verify"], root),
        "commit side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    fs::write(root.join("shared.txt"), "main\n").expect("write main");
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], root), "add main");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main change", "--no-verify"], root),
        "commit main",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout)
        .trim()
        .to_string();

    // 1. Conflicted merge -> `reset --hard main` succeeds and restores main.
    let merge_conflict = run_libra_command(&["merge", "side"], root);
    assert!(!merge_conflict.status.success(), "merge side must conflict");
    let reset_from_merge = run_libra_command(&["reset", "--hard", "main"], root);
    assert_cli_success(&reset_from_merge, "reset --hard main after merge conflict");
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).expect("read shared.txt"),
        "main\n"
    );

    // 2. Conflicted cherry-pick -> `reset --hard main` succeeds.
    let cp_conflict = run_libra_command(&["cherry-pick", "side"], root);
    assert!(
        !cp_conflict.status.success(),
        "cherry-pick side must conflict"
    );
    let reset_from_cp = run_libra_command(&["reset", "--hard", "main"], root);
    assert_cli_success(
        &reset_from_cp,
        "reset --hard main after cherry-pick conflict",
    );
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).expect("read shared.txt"),
        "main\n"
    );

    // 3. Detached HEAD at `side` -> `reset --hard main` succeeds.
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", "side"], root),
        "detach at side",
    );
    let reset_from_detached = run_libra_command(&["reset", "--hard", "main"], root);
    assert_cli_success(&reset_from_detached, "reset --hard main from detached HEAD");
    let head_after_detached =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after_detached, main_oid);

    // 4. Conflicted rebase on branch `topic` -> `rebase --abort` / `reset --hard main`.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic", "side"], root),
        "switch -c topic side",
    );
    let rebase_conflict = run_libra_command(&["rebase", "main"], root);
    assert!(
        !rebase_conflict.status.success(),
        "rebase main must conflict"
    );
    assert_cli_success(
        &run_libra_command(&["rebase", "--abort"], root),
        "rebase --abort",
    );
    let reset_from_topic = run_libra_command(&["reset", "--hard", "main"], root);
    assert_cli_success(&reset_from_topic, "reset --hard main from topic");
    assert_eq!(
        fs::read_to_string(root.join("shared.txt")).expect("read shared.txt"),
        "main\n"
    );

    // 5. Checked out on `main` -> `reset --hard main` succeeds.
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], root),
        "reset --hard main while on main",
    );

    // 6. AC3: Genuinely Libra-managed branches remain locked with LBR-CLI-003 (exit 129).
    for locked in ["intent", "traces", "agent-traces"] {
        let out = run_libra_command(&["reset", "--hard", locked], root);
        let (stderr, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(129),
            "locked branch {locked} must exit 129: {stderr}"
        );
        assert_eq!(
            report.error_code, "LBR-CLI-003",
            "locked branch {locked} must return LBR-CLI-003: {stderr}"
        );
    }
}

/// GAW-02 (#536 / AC1 / TC-2605 / t7107#9): unmatched pathspecs exit 0 as a
/// no-op leaving HEAD, index, and worktree unchanged, while escaping (`..`)
/// and invalid pathspec syntax remain refused.
#[test]
fn gaw02_unmatched_pathspec_exits_zero_tc2605() {
    let fx = rs_f_pff_with_list(b"\"file\\101.t\"\0");
    let root = &fx.root;
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    let index_before = fs::read(root.join(".libra/index")).expect("read index before");

    // 1. CLI `reset -- nosuch` exits 0 without touching HEAD or index.
    let cli_out = run_libra_command(&["reset", "--", "nosuch"], root);
    assert_cli_success(&cli_out, "reset -- nosuch");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        head_before
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).expect("read index after cli"),
        index_before
    );

    // 2. TC-2605 (`t7107-reset-pathspec-file.sh#9`): NUL-mode quoted item matches nothing -> exit 0.
    let nul_out = run_libra_command(
        &["reset", "--pathspec-from-file=list", "--pathspec-file-nul"],
        root,
    );
    assert_cli_success(
        &nul_out,
        "reset --pathspec-from-file=list --pathspec-file-nul",
    );
    assert_eq!(
        fs::read(root.join(".libra/index")).expect("read index after nul"),
        index_before
    );

    // 3. Escaping pathspec (`..`) still fails closed with LBR-CLI-002.
    let esc_out = run_libra_command(&["reset", "--", "../outside.txt"], root);
    assert!(!esc_out.status.success());
    let (_stderr, report) = parse_cli_error_stderr(&esc_out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");

    // 4. Invalid pathspec magic syntax still fails closed.
    let bad_magic = run_libra_command(&["reset", "--", ":(bogus)fileA.t"], root);
    assert!(!bad_magic.status.success());
}

/// GAW-02 (#536 / AC2 / AC3 / DEFER-RS-06 / TC-2539): invalid targets,
/// empty pathspec `""`, invalid `core.bare`, and `--end-of-options --hard`
/// exit 128 matching Git while retaining structured error codes; unknown
/// option `-o` (TC-2539) exits 129.
#[test]
fn gaw02_exit_128_alignment_and_tc2539_option_rejection() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // 1. Invalid revision -> exit 128 + LBR-CLI-003.
    let inv = run_libra_command(&["reset", "no-such-revision"], root);
    let (_stderr, report) = parse_cli_error_stderr(&inv.stderr);
    assert_eq!(inv.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CLI-003");

    // 2. Empty pathspec `""` on command line -> exit 128 + LBR-CLI-003.
    let empty_cli = run_libra_command(&["reset", "--", ""], root);
    let (stderr, report) = parse_cli_error_stderr(&empty_cli.stderr);
    assert_eq!(empty_cli.status.code(), Some(128), "stderr={stderr}");
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("empty string is not a valid pathspec"),
        "stderr={stderr}"
    );

    // 3. `--end-of-options --hard` -> exit 128 + LBR-CLI-003.
    let eoo = run_libra_command(&["reset", "--end-of-options", "--hard"], root);
    let (_stderr, report) = parse_cli_error_stderr(&eoo.stderr);
    assert_eq!(eoo.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CLI-003");

    // 4. Unknown option `-o` (TC-2539) -> exit 129.
    let bad_opt = run_libra_command(&["reset", "-o"], root);
    assert_eq!(
        bad_opt.status.code(),
        Some(129),
        "reset -o must exit 129, stderr={}",
        String::from_utf8_lossy(&bad_opt.stderr)
    );

    // 5. Invalid `core.bare=maybe` -> exit 128 + LBR-CLI-002.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.bare", "maybe"], root),
        "set core.bare=maybe",
    );
    let bare = run_libra_command(&["reset", "--hard", "HEAD"], root);
    let (_stderr, report) = parse_cli_error_stderr(&bare.stderr);
    assert_eq!(bare.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// GAW-02 (#536 / AC4 / Comment #4 TC-0077 / t4150-am.sh#75): `am` with
/// `.gitattributes` followed by `reset --hard main` succeeds cleanly without
/// locked-branch refusal and restores `main` state.
#[test]
fn gaw02_tc0077_am_gitattributes_reset_hard_main() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
        "init",
    );
    configure_identity_via_cli(root);

    fs::write(root.join(".gitattributes"), "*.txt text\n").expect("write .gitattributes");
    fs::write(root.join("file.txt"), "line1\n").expect("write file.txt");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "file.txt"], root),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout)
        .trim()
        .to_string();

    // Create a patch commit on a side branch and export it via `format-patch`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "patch-src"], root),
        "checkout -b patch-src",
    );
    fs::write(root.join("file.txt"), "line1\nline2\n").expect("update file.txt");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], root),
        "add file.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add line2", "--no-verify"], root),
        "commit line2",
    );
    let patch_dir = root.join("patches");
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "-o",
                patch_dir.to_string_lossy().as_ref(),
            ],
            root,
        ),
        "format-patch",
    );
    let patch_file = fs::read_dir(&patch_dir)
        .expect("read patches dir")
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|s| s.to_str()) == Some("patch"))
        .expect("generated patch file");

    // Return to `main`, branch `apply-target`, run `am`, then `reset --hard main`.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "apply-target", "main"], root),
        "checkout -b apply-target main",
    );
    assert_cli_success(
        &run_libra_command(&["am", patch_file.to_string_lossy().as_ref()], root),
        "am patch with .gitattributes",
    );
    let expected_worktree = if cfg!(windows) {
        "line1\r\nline2\r\n"
    } else {
        "line1\nline2\n"
    };
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).expect("read patched file.txt"),
        expected_worktree
    );
    let head_file = run_libra_command(&["show", "HEAD:file.txt"], root);
    assert_cli_success(&head_file, "show HEAD:file.txt after am");
    assert_eq!(
        String::from_utf8_lossy(&head_file.stdout),
        "line1\nline2\n",
        "am must store the canonical LF blob even when the worktree is CRLF-smudged"
    );

    // `reset --hard main` (the exact TC-0077 failure point) must succeed cleanly.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "main"], root),
        "reset --hard main",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout).trim(),
        main_oid
    );
    assert_eq!(
        fs::read_to_string(root.join("file.txt")).expect("read reset file.txt"),
        "line1\n"
    );
}

/// EOL conversion for `apply`/`am`: CRLF-smudged worktree bytes must be
/// cleaned before patch matching, written back with the configured smudge,
/// while the index and committed blobs stay canonical LF.
#[test]
fn apply_and_am_eol_crlf_keep_lf_index_and_clean_status() {
    let init_crlf_repo = || {
        let repo = tempdir().expect("tempdir");
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
            "init",
        );
        configure_identity_via_cli(root);
        fs::write(root.join(".gitattributes"), "*.txt text eol=crlf\n")
            .expect("write .gitattributes");
        fs::write(root.join("file.txt"), "line1\n").expect("write file.txt");
        assert_cli_success(
            &run_libra_command(&["add", ".gitattributes", "file.txt"], root),
            "add base",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
            "commit initial",
        );
        repo
    };
    let assert_index_blob = |root: &std::path::Path, expected: &[u8]| {
        let listing = run_libra_command(&["ls-files", "-s", "file.txt"], root);
        assert_cli_success(&listing, "ls-files -s file.txt");
        let listing = String::from_utf8_lossy(&listing.stdout);
        let oid = listing
            .split_whitespace()
            .nth(1)
            .unwrap_or_else(|| panic!("missing index oid in: {listing}"));
        let blob = run_libra_command(&["cat-file", "-p", oid], root);
        assert_cli_success(&blob, "cat-file -p indexed file.txt");
        assert_eq!(
            blob.stdout.as_slice(),
            expected,
            "index must store canonical LF bytes"
        );
    };

    // `apply` must clean the CRLF worktree base before matching the LF
    // patch and smudge the result on write.
    let apply_repo = init_crlf_repo();
    let apply_root = apply_repo.path();
    fs::write(apply_root.join("file.txt"), "line1\r\n").expect("write CRLF worktree file");
    let clean_before_apply = run_libra_command(&["status", "--porcelain"], apply_root);
    assert_cli_success(&clean_before_apply, "status before apply");
    assert!(
        clean_before_apply.stdout.is_empty(),
        "CRLF-smudged file must match its LF index entry"
    );
    let apply_patch_dir = tempdir().expect("apply patch dir");
    let apply_patch = apply_patch_dir.path().join("apply.patch");
    fs::write(
        &apply_patch,
        concat!(
            "diff --git a/file.txt b/file.txt\n",
            "--- a/file.txt\n",
            "+++ b/file.txt\n",
            "@@ -1 +1,2 @@\n",
            " line1\n",
            "+line2\n",
        ),
    )
    .expect("write apply patch");
    assert_cli_success(
        &run_libra_command(
            &["apply", apply_patch.to_string_lossy().as_ref()],
            apply_root,
        ),
        "apply with CRLF worktree",
    );
    assert_eq!(
        fs::read(apply_root.join("file.txt")).expect("read applied file.txt"),
        b"line1\r\nline2\r\n"
    );
    assert_index_blob(apply_root, b"line1\n");
    let apply_status = run_libra_command(&["status", "--porcelain"], apply_root);
    assert_cli_success(&apply_status, "status after apply");
    assert_eq!(
        String::from_utf8_lossy(&apply_status.stdout),
        " M file.txt\n",
        "unstaged apply must keep the LF index and report only a worktree change"
    );

    // `am` uses the same preparation/write path, then stages and commits the
    // canonical LF blob; the committed tree and index must both stay LF.
    let am_repo = init_crlf_repo();
    let am_root = am_repo.path();
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "patch-src"], am_root),
        "checkout -b patch-src",
    );
    fs::write(am_root.join("file.txt"), "line1\nline2\n").expect("write patch source");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], am_root),
        "add patch source",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add line2", "--no-verify"], am_root),
        "commit patch source",
    );
    let am_patch_dir = tempdir().expect("am patch dir");
    assert_cli_success(
        &run_libra_command(
            &[
                "format-patch",
                "-1",
                "-o",
                am_patch_dir.path().to_string_lossy().as_ref(),
            ],
            am_root,
        ),
        "format-patch",
    );
    let am_patch = fs::read_dir(am_patch_dir.path())
        .expect("read am patch dir")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("patch"))
        .expect("generated patch file");
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "apply-target", "main"], am_root),
        "checkout -b apply-target main",
    );
    fs::write(am_root.join("file.txt"), "line1\r\n").expect("write CRLF worktree file");
    let clean_before_am = run_libra_command(&["status", "--porcelain"], am_root);
    assert_cli_success(&clean_before_am, "status before am");
    assert!(
        clean_before_am.stdout.is_empty(),
        "CRLF-smudged file must match its LF index entry before am"
    );
    assert_cli_success(
        &run_libra_command(&["am", am_patch.to_string_lossy().as_ref()], am_root),
        "am with CRLF worktree",
    );
    assert_eq!(
        fs::read(am_root.join("file.txt")).expect("read am file.txt"),
        b"line1\r\nline2\r\n"
    );
    assert_index_blob(am_root, b"line1\nline2\n");
    let head_blob = run_libra_command(&["show", "HEAD:file.txt"], am_root);
    assert_cli_success(&head_blob, "show HEAD:file.txt after am");
    assert_eq!(head_blob.stdout.as_slice(), b"line1\nline2\n");
    let am_status = run_libra_command(&["status", "--porcelain"], am_root);
    assert_cli_success(&am_status, "status after am");
    assert!(
        am_status.stdout.is_empty(),
        "am must leave a clean status, got: {:?}",
        String::from_utf8_lossy(&am_status.stdout)
    );
}

/// GAW-02 (#536 / AC4 / Comment #5 18-TC roster verification): exercises
/// `t7107` setup (`commit --include`, `tag checkpoint`, `reset --hard checkpoint`,
/// and quoted/NUL/unmatched/stdin pathspec-from-file, `TC-2549`/`TC-2598..TC-2606`),
/// `--refresh` (`TC-2535`), tree-ish pathspec (`TC-2566`), and `--end-of-options`
/// (`TC-2567`) end-to-end.
#[test]
fn gaw02_comment5_t7107_and_roster_verification() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "-q", "--initial-branch=main"], root),
        "init",
    );
    configure_identity_via_cli(root);

    // t7107 setup: commit initial files with `--include` and tag `checkpoint`.
    fs::write(root.join("fileA.t"), "A\n").expect("write fileA.t");
    fs::write(root.join("fileB.t"), "B\n").expect("write fileB.t");
    assert_cli_success(
        &run_libra_command(&["add", "fileA.t", "fileB.t"], root),
        "add initial",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--include", ".", "-m", "Commit", "--no-verify"],
            root,
        ),
        "commit --include .",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "checkpoint"], root),
        "tag checkpoint",
    );

    // TC-2598..TC-2604: reset --hard checkpoint + pathspec-from-file (file, stdin, NUL, quoted).
    assert_cli_success(
        &run_libra_command(&["rm", "fileA.t", "fileB.t"], root),
        "rm both",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "checkpoint"], root),
        "reset --hard checkpoint",
    );
    assert_cli_success(&run_libra_command(&["rm", "fileA.t"], root), "rm fileA.t");
    fs::write(root.join("list"), "\"file\\101.t\"\n").expect("write quoted list");
    assert_cli_success(
        &run_libra_command(&["reset", "--pathspec-from-file=list"], root),
        "reset --pathspec-from-file quoted",
    );

    // TC-2605: NUL-separated quoted name does not match -> exit 0.
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "fileA.t"], root),
        "rm --cached fileA.t again",
    );
    fs::write(root.join("list_nul"), b"\"file\\101.t\"\0").expect("write nul list");
    assert_cli_success(
        &run_libra_command(
            &[
                "reset",
                "--pathspec-from-file=list_nul",
                "--pathspec-file-nul",
            ],
            root,
        ),
        "TC-2605 unmatched NUL pathspec exits 0",
    );

    // TC-2535: `--refresh` accepted and refreshes index stat cleanly.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "checkpoint"], root),
        "restore checkpoint",
    );
    assert_cli_success(
        &run_libra_command(&["rm", "--cached", "fileB.t"], root),
        "rm --cached fileB.t",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--refresh", "--mixed", "HEAD"], root),
        "TC-2535 reset --refresh --mixed HEAD",
    );
    let df = run_libra_command(&["diff-files", "--name-only"], root);
    assert_cli_success(&df, "diff-files after --refresh");
    assert!(
        df.stdout.is_empty(),
        "diff-files must be empty after reset --refresh: {}",
        String::from_utf8_lossy(&df.stdout)
    );

    // TC-2566: tree-ish target with pathspec (`HEAD^{tree} -- .`).
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD^{tree}", "--", "."], root),
        "TC-2566 reset tree-ish with pathspec",
    );

    // TC-2567: `--end-of-options` treats `--foo` as branch ref, not option.
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/--foo", &head_oid], root),
        "seed refs/heads/--foo",
    );
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "--end-of-options", "--foo"], root),
        "TC-2567 reset --hard --end-of-options --foo",
    );
}

/// GAW-02 (#536): CLI verification of `reset -N`/`--intent-to-add`,
/// `-U`/`--inter-hunk-context` without `-p` (exit 128), and
/// `--[no-]recurse-submodules`.
#[test]
fn gaw02_cli_intent_to_add_unified_and_recurse_submodules() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("added.txt"), "hello\n").expect("write added");
    assert_cli_success(&run_libra_command(&["add", "added.txt"], root), "add");
    assert_cli_success(
        &run_libra_command(&["reset", "-N", "HEAD"], root),
        "reset -N HEAD",
    );
    let status_out = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status_out, "status after reset -N");
    let status_str = String::from_utf8_lossy(&status_out.stdout);
    assert!(
        status_str.contains(" A added.txt"),
        "reset -N must retain removed staged file as intent-to-add (` A`), got:\n{status_str}"
    );

    // `-U` and `--inter-hunk-context` without `-p` fail with exit 128.
    let bad_u = run_libra_command(&["reset", "-U", "1", "HEAD"], root);
    assert_eq!(
        bad_u.status.code(),
        Some(128),
        "reset -U 1 without -p must exit 128:\n{}",
        String::from_utf8_lossy(&bad_u.stderr)
    );
    let bad_ihc = run_libra_command(&["reset", "--inter-hunk-context=1", "HEAD"], root);
    assert_eq!(
        bad_ihc.status.code(),
        Some(128),
        "reset --inter-hunk-context without -p must exit 128:\n{}",
        String::from_utf8_lossy(&bad_ihc.stderr)
    );

    // `--recurse-submodules` / `--no-recurse-submodules` accepted cleanly (last wins).
    assert_cli_success(
        &run_libra_command(
            &[
                "reset",
                "--recurse-submodules",
                "--no-recurse-submodules",
                "HEAD",
            ],
            root,
        ),
        "reset --recurse-submodules --no-recurse-submodules HEAD",
    );
}

#[test]
fn gaw02_reset_recurse_submodules_updates_active_submodule_and_fails_closed_on_git_only() {
    let parent = create_committed_repo_via_cli();
    let root = parent.path();

    // Initialize a real Libra submodule inside `sub/` with commits C1 and C2.
    let sub = root.join("sub");
    fs::create_dir_all(&sub).expect("create sub dir");
    init_repo_via_cli(&sub);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Sub Tester"], &sub),
        "sub user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "sub@example.com"], &sub),
        "sub user.email",
    );
    fs::write(sub.join("s.txt"), "v1\n").expect("write sub v1");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], &sub), "sub add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub c1", "--no-verify"], &sub),
        "sub commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub).stdout)
        .trim()
        .to_string();

    fs::write(sub.join("s.txt"), "v2\n").expect("write sub v2");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], &sub), "sub add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub c2", "--no-verify"], &sub),
        "sub commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &sub).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    // Record parent commit P1 (gitlink -> C1) and P2 (gitlink -> C2).
    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{c1},sub"),
            ],
            root,
        ),
        "stage gitlink c1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "P1", "--no-verify"], root),
        "commit P1",
    );
    let p1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{c2},sub"),
            ],
            root,
        ),
        "stage gitlink c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "P2", "--no-verify"], root),
        "commit P2",
    );
    let p2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    let rev_head = |dir: &std::path::Path| -> String {
        let out = run_libra_command(&["rev-parse", "HEAD"], dir);
        assert_cli_success(&out, "rev-parse HEAD");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // 1..5. Active Libra submodule recursion uses Linux `/proc/self/fd` handle anchoring;
    //       non-Linux platforms fail closed when an active Libra submodule is encountered.
    #[cfg(target_os = "linux")]
    {
        // 1. `--hard --recurse-submodules P1` resets BOTH parent HEAD to P1 AND
        //    active submodule HEAD (detached!) + worktree to C1, without rewriting
        //    submodule's `refs/heads/main`.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p1], root),
            "reset --hard --recurse-submodules P1",
        );
        assert_eq!(rev_head(root), p1);
        assert_eq!(rev_head(&sub), c1);
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read s.txt"),
            "v1\n"
        );
        let sub_sym = run_libra_command(&["symbolic-ref", "-q", "HEAD"], &sub);
        assert!(
            !sub_sym.status.success(),
            "submodule HEAD should be detached after recursive reset, got stdout={}",
            String::from_utf8_lossy(&sub_sym.stdout)
        );
        let sub_main = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/main"], &sub).stdout,
        )
        .trim()
        .to_string();
        assert_eq!(
            sub_main, c2,
            "submodule local branch 'main' must stay untouched at C2"
        );

        // Move back to P2 recursively so submodule is at C2.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root),
            "reset --hard --recurse-submodules P2",
        );
        assert_eq!(rev_head(root), p2);
        assert_eq!(rev_head(&sub), c2);
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read s.txt"),
            "v2\n"
        );

        // 2. `--hard --no-recurse-submodules P1` resets parent HEAD to P1 while
        //    leaving the active submodule at C2.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--no-recurse-submodules", &p1], root),
            "reset --hard --no-recurse-submodules P1",
        );
        assert_eq!(rev_head(root), p1);
        assert_eq!(rev_head(&sub), c2);
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read s.txt"),
            "v2\n"
        );

        // 3. `submodule.recurse = true` config activates recursion for `--hard`
        //    when no CLI flag is supplied, and `--no-recurse-submodules` overrides it.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root),
            "restore P2",
        );
        assert_cli_success(
            &run_libra_command(&["config", "submodule.recurse", "true"], root),
            "config submodule.recurse true",
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", &p1], root),
            "reset --hard P1 with submodule.recurse=true",
        );
        assert_eq!(rev_head(root), p1);
        assert_eq!(rev_head(&sub), c1);
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read s.txt"),
            "v1\n"
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--no-recurse-submodules", &p2], root),
            "reset --hard --no-recurse-submodules P2 overrides config",
        );
        assert_eq!(rev_head(root), p2);
        assert_eq!(rev_head(&sub), c1);
        assert_cli_success(
            &run_libra_command(&["config", "--unset", "submodule.recurse"], root),
            "unset submodule.recurse",
        );

        // 4. `--soft` and `--mixed` with `--recurse-submodules` do not touch
        //    submodule worktree (matching Git 2.56.0).
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root),
            "restore P2 before mixed/soft",
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--mixed", "--recurse-submodules", &p1], root),
            "reset --mixed --recurse-submodules P1",
        );
        assert_eq!(rev_head(root), p1);
        assert_eq!(rev_head(&sub), c2);
        assert_cli_success(
            &run_libra_command(&["reset", "--soft", "--recurse-submodules", &p2], root),
            "reset --soft --recurse-submodules P2",
        );
        assert_eq!(rev_head(root), p2);
        assert_eq!(rev_head(&sub), c2);

        // 5. `--keep` / `--merge` with `--recurse-submodules` refuse before mutating
        //    parent when the submodule has dirty tracked changes, and succeed cleanly
        //    once clean.
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root),
            "restore P2 before keep/merge",
        );
        fs::write(sub.join("s.txt"), "dirty\n").expect("dirty sub");
        let dirty_keep = run_libra_command(&["reset", "--keep", "--recurse-submodules", &p1], root);
        assert!(
            !dirty_keep.status.success(),
            "reset --keep --recurse-submodules must fail when submodule is dirty"
        );
        assert_eq!(rev_head(root), p2, "parent HEAD must remain at P2");
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read dirty s.txt"),
            "dirty\n"
        );
        fs::write(sub.join("s.txt"), "v2\n").expect("clean sub");
        assert_cli_success(
            &run_libra_command(&["reset", "--keep", "--recurse-submodules", &p1], root),
            "clean reset --keep --recurse-submodules P1",
        );
        assert_eq!(rev_head(root), p1);
        assert_eq!(rev_head(&sub), c1);
        assert_eq!(
            fs::read_to_string(sub.join("s.txt")).expect("read clean s.txt"),
            "v1\n"
        );
        assert_cli_success(
            &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root),
            "restore P2 before uninit test",
        );
    }
    #[cfg(not(target_os = "linux"))]
    {
        let unsupported =
            run_libra_command(&["reset", "--hard", "--recurse-submodules", &p1], root);
        assert_eq!(
            unsupported.status.code(),
            Some(128),
            "non-Linux active submodule recursion must fail closed"
        );
        let stderr = String::from_utf8_lossy(&unsupported.stderr);
        assert!(
            stderr.contains("handle-anchored submodule storage recursion is not supported"),
            "unexpected non-Linux stderr:\n{stderr}"
        );
        assert_eq!(rev_head(root), p2, "parent HEAD must remain at P2");
    }

    // 6. Uninitialized submodule directory (empty dir or missing dir) is skipped cleanly.
    fs::remove_dir_all(&sub).expect("remove sub");
    fs::create_dir_all(&sub).expect("create empty sub dir");
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "--recurse-submodules", &p1], root),
        "reset --hard --recurse-submodules P1 with uninitialized sub",
    );
    assert_eq!(rev_head(root), p1);

    // 7. Active `.git`-only submodule fails closed (exit 128) without moving parent HEAD.
    fs::create_dir_all(sub.join(".git")).expect("create .git dir");
    let git_only = run_libra_command(&["reset", "--hard", "--recurse-submodules", &p2], root);
    assert_eq!(
        git_only.status.code(),
        Some(128),
        "reset --hard --recurse-submodules must fail closed on .git-only submodule; stderr:\n{}",
        String::from_utf8_lossy(&git_only.stderr)
    );
    assert_eq!(
        rev_head(root),
        p1,
        "parent HEAD must not move when .git-only submodule preflight fails"
    );
}

#[test]
fn gaw02_mixed_reset_corrupt_index_fails_closed() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("keep.txt"), "v1\n").expect("write keep.txt");
    assert_cli_success(&run_libra_command(&["add", "keep.txt"], root), "add keep");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add keep", "--no-verify"], root),
        "commit keep",
    );
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();

    // Corrupt `.libra/index` on disk: mixed reset must fail closed with
    // `LBR-REPO-002` (ResetError::IndexLoad) instead of silently treating the
    // corrupt index as empty and overwriting it.
    let corrupt_bytes = b"not-a-valid-index-header";
    let index_path = root.join(".libra/index");
    fs::write(&index_path, corrupt_bytes).expect("write corrupt index");

    let out = run_libra_command(&["--json", "reset", "HEAD"], root);
    assert_eq!(
        out.status.code(),
        Some(128),
        "mixed reset on corrupt index must fail with exit 128; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("valid JSON error envelope");
    assert_eq!(json["ok"], false);
    assert_eq!(
        json["error_code"], "LBR-REPO-002",
        "expected RepoCorrupt (IndexLoad), got: {json}"
    );
    assert_eq!(
        fs::read(&index_path).expect("read index after failed reset"),
        corrupt_bytes,
        "failed mixed reset must leave corrupt index untouched"
    );
    let head_after =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_after, head_before, "HEAD must remain unchanged");

    // Conversely, when `.libra/index` is genuinely missing (NotFound), mixed
    // reset still succeeds and rebuilds the index from HEAD.
    fs::remove_file(&index_path).expect("remove index");
    assert_cli_success(
        &run_libra_command(&["reset", "HEAD"], root),
        "mixed reset with missing index rebuilds cleanly",
    );
    assert!(index_path.exists(), "rebuilt index must exist");
    let status = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status, "status after rebuilt index");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "status should be clean after rebuilding missing index, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Codex R5 #5: verify that a symlinked `.libra/index` (valid external target
/// and dangling) and a Unix FIFO at `.libra/index` fail closed immediately
/// without hanging across mixed reset, `--hard`, `--merge`, `--keep`, `--soft`,
/// and pathspec reset (`reset HEAD -- a.txt`).
#[cfg(unix)]
#[test]
fn gaw02_cli_reset_rejects_symlink_and_fifo_index_across_all_modes() {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, fs::FileTypeExt},
        process::Stdio,
        time::{Duration, Instant},
    };

    fn run_libra_with_timeout(
        args: &[&str],
        cwd: &std::path::Path,
        timeout: Duration,
    ) -> std::process::Output {
        let mut child = base_libra_command(args, cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn libra binary");
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait().expect("poll libra child") {
                Some(_) => return child.wait_with_output().expect("collect libra output"),
                None if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "libra {args:?} hung for more than {timeout:?} (likely blocked on FIFO)"
                    );
                }
                None => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }

    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    fs::write(root.join("a.txt"), "v1\n").expect("write a.txt v1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v1", "--no-verify"], root),
        "commit v1",
    );

    fs::write(root.join("a.txt"), "v2\n").expect("write a.txt v2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], root),
        "commit v2",
    );

    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    let index_path = root.join(".libra/index");
    let original_index_bytes = fs::read(&index_path).expect("read original index");

    let outside = tempdir().expect("outside tempdir");
    let external_index = outside.path().join("external.index");
    fs::write(&external_index, &original_index_bytes).expect("write external index");

    let mode_invocations: &[(&str, &[&str])] = &[
        ("mixed", &["--json", "reset", "HEAD~1"]),
        ("hard", &["--json", "reset", "--hard", "HEAD~1"]),
        ("merge", &["--json", "reset", "--merge", "HEAD~1"]),
        ("keep", &["--json", "reset", "--keep", "HEAD~1"]),
        ("soft", &["--json", "reset", "--soft", "HEAD~1"]),
        ("pathspec", &["--json", "reset", "HEAD", "--", "a.txt"]),
    ];

    // 1. Symlink `.libra/index` pointing to a valid external index file.
    fs::remove_file(&index_path).expect("remove real index");
    std::os::unix::fs::symlink(&external_index, &index_path).expect("symlink index");

    for (label, args) in mode_invocations {
        let out = run_libra_with_timeout(args, root, Duration::from_secs(15));
        assert_eq!(
            out.status.code(),
            Some(129),
            "symlink index ({label}): expected exit 129 (LBR-CLI-003), stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("valid JSON error envelope");
        assert_eq!(json["ok"], false, "symlink index ({label}): {json}");
        assert_eq!(
            json["error_code"], "LBR-CLI-003",
            "symlink index ({label}): expected LBR-CLI-003, got {json}"
        );
        assert!(
            json["message"]
                .as_str()
                .unwrap_or("")
                .contains("refusing to reset index: index is a symbolic link"),
            "symlink index ({label}): unexpected message {json}"
        );
        let head_after =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
                .trim()
                .to_string();
        assert_eq!(
            head_after, head_before,
            "symlink index ({label}): HEAD moved"
        );
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
            "v2\n",
            "symlink index ({label}): worktree mutated"
        );
        assert_eq!(
            fs::read(&external_index).expect("read external index"),
            original_index_bytes,
            "symlink index ({label}): external target mutated"
        );
        assert!(
            fs::symlink_metadata(&index_path)
                .expect("symlink metadata")
                .file_type()
                .is_symlink(),
            "symlink index ({label}): symlink was replaced"
        );
    }

    // 2. Dangling symlink `.libra/index`.
    fs::remove_file(&index_path).expect("remove symlink");
    std::os::unix::fs::symlink(outside.path().join("missing.index"), &index_path)
        .expect("dangling symlink index");

    for (label, args) in mode_invocations {
        let out = run_libra_with_timeout(args, root, Duration::from_secs(15));
        assert_eq!(
            out.status.code(),
            Some(129),
            "dangling symlink ({label}): expected exit 129 (LBR-CLI-003), stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("valid JSON error envelope");
        assert_eq!(json["ok"], false);
        assert_eq!(
            json["error_code"], "LBR-CLI-003",
            "dangling symlink ({label}): expected LBR-CLI-003, got {json}"
        );
    }

    // 3. Unix FIFO at `.libra/index` -> must fail closed immediately without blocking.
    fs::remove_file(&index_path).expect("remove dangling symlink");
    let c_index = CString::new(index_path.as_os_str().as_bytes()).expect("valid CString");
    // SAFETY: `c_index` is NUL-terminated and creates a FIFO at `.libra/index`.
    let rc = unsafe { libc::mkfifo(c_index.as_ptr(), 0o600) };
    assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

    for (label, args) in mode_invocations {
        let out = run_libra_with_timeout(args, root, Duration::from_secs(15));
        assert_eq!(
            out.status.code(),
            Some(128),
            "FIFO index ({label}): expected exit 128, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("valid JSON error envelope");
        assert_eq!(json["ok"], false, "FIFO index ({label}): {json}");
        assert_eq!(
            json["error_code"], "LBR-REPO-002",
            "FIFO index ({label}): expected LBR-REPO-002, got {json}"
        );
        assert!(
            json["message"]
                .as_str()
                .unwrap_or("")
                .contains("not a regular file"),
            "FIFO index ({label}): expected 'not a regular file', got {json}"
        );
        let head_after =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
                .trim()
                .to_string();
        assert_eq!(head_after, head_before, "FIFO index ({label}): HEAD moved");
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
            "v2\n",
            "FIFO index ({label}): worktree mutated"
        );
        assert!(
            fs::symlink_metadata(&index_path)
                .expect("fifo metadata")
                .file_type()
                .is_fifo(),
            "FIFO index ({label}): FIFO was replaced"
        );
    }
}

/// Codex R8 P1: CLI end-to-end verification that a pre-existing
/// `.libra/index.lock` causes both `libra reset --hard` and `libra reset --mixed`
/// to fail closed with a clear error, leaving `.libra/index`, `HEAD`, the
/// worktree, and the pre-existing `.libra/index.lock` completely untouched.
/// Once `.libra/index.lock` is removed, `libra reset --hard` succeeds and
/// leaves no stale `.libra/index.lock` behind.
#[test]
fn test_reset_cli_respects_git_index_lock_hard_and_mixed() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();

    assert!(
        run_libra_command(&["init", "-q", "--initial-branch=main"], root)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.name", "Tester"], root)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["config", "user.email", "tester@example.com"], root)
            .status
            .success()
    );

    fs::write(root.join("a.txt"), "v1\n").expect("write a.txt v1");
    assert!(run_libra_command(&["add", "a.txt"], root).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], root)
            .status
            .success()
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    fs::write(root.join("a.txt"), "v2\n").expect("write a.txt v2");
    assert!(run_libra_command(&["add", "a.txt"], root).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "c2", "--no-verify"], root)
            .status
            .success()
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_ne!(c1, c2);

    let index_path = root.join(".libra/index");
    let lock_path = root.join(".libra/index.lock");
    let index_before = fs::read(&index_path).expect("read original .libra/index");
    let sentinel = b"external-git-index-lock\n";
    fs::write(&lock_path, sentinel).expect("create pre-existing .libra/index.lock");

    for (label, args) in [
        ("hard", &["reset", "--hard", "HEAD~1"][..]),
        ("mixed", &["reset", "--mixed", "HEAD~1"][..]),
    ] {
        let out = run_libra_command(args, root);
        assert!(
            !out.status.success(),
            "mode {label}: expected failure when .libra/index.lock exists"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("index.lock") && stderr.contains("File exists"),
            "mode {label}: expected clear index.lock error on stderr, got:\n{stderr}"
        );
        assert_eq!(
            fs::read(&index_path).expect("read .libra/index after refusal"),
            index_before,
            "mode {label}: .libra/index must remain byte-for-byte unchanged"
        );
        assert_eq!(
            fs::read(&lock_path).expect("read .libra/index.lock after refusal"),
            sentinel,
            "mode {label}: pre-existing .libra/index.lock must remain intact"
        );
        let head_after =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
                .trim()
                .to_string();
        assert_eq!(head_after, c2, "mode {label}: HEAD must remain unchanged");
        assert_eq!(
            fs::read_to_string(root.join("a.txt")).expect("read a.txt"),
            "v2\n",
            "mode {label}: worktree file must remain unchanged"
        );
    }

    // Remove external `.libra/index.lock` and verify `reset --hard HEAD~1`
    // succeeds cleanly without leaving a stale `.libra/index.lock`.
    fs::remove_file(&lock_path).expect("remove external .libra/index.lock");
    let ok = run_libra_command(&["reset", "--hard", "HEAD~1"], root);
    assert!(
        ok.status.success(),
        "reset --hard HEAD~1 must succeed after removing .libra/index.lock; stderr:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    let head_final =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    assert_eq!(head_final, c1, "HEAD must advance to c1 after reset --hard");
    assert_eq!(
        fs::read_to_string(root.join("a.txt")).expect("read a.txt after reset"),
        "v1\n",
        "worktree must reflect c1 after reset --hard"
    );
    assert!(
        !lock_path.exists(),
        "successful reset --hard must not leave a stale .libra/index.lock behind"
    );
}

/// CSR2-14 (`t/t7104-reset-hard.sh#2-#3`, TC-2555..2556):
/// `reset --hard` restores an unmerged stage-2 file (or symlink) `hello` over
/// a non-empty non-submodule directory `hello/` (including nested subdirs and
/// untracked files), keeps index/cache-tree consistent, and refuses to delete
/// a directory containing nested `.git` / `.libra` repository metadata.
#[test]
fn reset_hard_replaces_non_empty_dir_over_unmerged_stage2_t7104_csr214() {
    // 1. Exact `t7104#2-#3` scenario: unmerged D/F conflict leaves `hello` in stage 2
    //    and non-empty directory `hello/` on disk -> `reset --hard` replaces `hello/`
    //    with file `hello`, and `add before hello later && write-tree` matches `HEAD^{tree}`.
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("before"), "before\n").unwrap();
    fs::write(root.join("hello"), "hello file\n").unwrap();
    fs::write(root.join("later"), "later\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], root),
        "switch side",
    );
    assert_cli_success(&run_libra_command(&["rm", "hello"], root), "rm hello");
    fs::create_dir_all(root.join("hello/sub")).unwrap();
    fs::write(root.join("hello/world"), "world\n").unwrap();
    fs::write(root.join("hello/sub/deep"), "deep\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], root), "add side");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "hello becomes dir", "--no-verify"], root),
        "commit side",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    fs::write(root.join("hello"), "hello modified on main\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "hello"], root),
        "add modified hello",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "modify hello", "--no-verify"], root),
        "commit main",
    );
    let head_tree =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], root).stdout)
            .trim()
            .to_string();

    // Merge creates a file/directory conflict where `hello` has stage 2 and `hello/` dir exists.
    let merge_out = run_libra_command(&["merge", "side"], root);
    assert!(!merge_out.status.success(), "D/F merge must conflict");
    // Also place an untracked file inside the blocking `hello/` directory.
    fs::create_dir_all(root.join("hello/untracked_sub")).unwrap();
    fs::write(root.join("hello/untracked_sub/junk"), "junk\n").unwrap();

    let reset_out = run_libra_command(&["reset", "--hard"], root);
    assert_cli_success(&reset_out, "t7104 reset --hard over non-empty hello/");

    let meta = fs::symlink_metadata(root.join("hello")).expect("lstat hello");
    assert!(
        meta.is_file(),
        "hello must be a regular file after reset --hard"
    );
    assert_eq!(
        fs::read_to_string(root.join("hello")).unwrap(),
        "hello modified on main\n"
    );
    assert_cli_success(
        &run_libra_command(&["add", "before", "hello", "later"], root),
        "add before hello later",
    );
    let written_tree = String::from_utf8_lossy(&run_libra_command(&["write-tree"], root).stdout)
        .trim()
        .to_string();
    assert_eq!(
        written_tree, head_tree,
        "t7104#3: write-tree after reset --hard must match HEAD^{{tree}}"
    );

    // 2. Symlink target replacing a non-empty blocking directory.
    #[cfg(unix)]
    {
        let repo_sym = tempdir().expect("tempdir sym");
        let r = repo_sym.path();
        init_repo_via_cli(r);
        configure_identity_via_cli(r);
        std::os::unix::fs::symlink("dest", r.join("hello")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "hello"], r), "add symlink");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "symlink hello", "--no-verify"], r),
            "commit symlink",
        );
        fs::remove_file(r.join("hello")).unwrap();
        fs::create_dir_all(r.join("hello/nested")).unwrap();
        fs::write(r.join("hello/nested/file"), "x\n").unwrap();

        assert_cli_success(
            &run_libra_command(&["reset", "--hard"], r),
            "reset --hard symlink over non-empty dir",
        );
        assert!(
            fs::symlink_metadata(r.join("hello"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(r.join("hello")).unwrap(), Path::new("dest"));
    }

    // 3. Safety invariant: a blocking directory containing nested `.git` or `.libra`
    //    must be REFUSED rather than silently deleted.
    for marker in [".git", ".libra"] {
        let repo_nested = tempdir().expect("tempdir nested");
        let r = repo_nested.path();
        init_repo_via_cli(r);
        configure_identity_via_cli(r);
        fs::write(r.join("hello"), "tracked\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "hello"], r), "add hello");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "hello", "--no-verify"], r),
            "commit hello",
        );
        fs::remove_file(r.join("hello")).unwrap();
        fs::create_dir_all(r.join("hello").join(marker)).unwrap();
        fs::write(r.join("hello").join(marker).join("sentinel"), "precious\n").unwrap();

        let refused = run_libra_command(&["reset", "--hard"], r);
        assert!(
            !refused.status.success(),
            "reset --hard must refuse deleting nested repo directory with {marker}"
        );
        assert_eq!(
            fs::read_to_string(r.join("hello").join(marker).join("sentinel")).unwrap(),
            "precious\n",
            "nested {marker} sentinel must survive refusal"
        );
    }
}

fn gaw05_init_t4151_base_repo() -> (tempfile::TempDir, String) {
    let repo = tempdir().expect("create t4151 repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("file-1"), "1-base\n").expect("write file-1");
    fs::write(p.join("file-2"), "2-base\n").expect("write file-2");
    assert_cli_success(&run_libra_command(&["add", "."], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );
    let base = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    (repo, base)
}

#[test]
fn gaw05_t4151_12_unborn_orphan_reset_am_3way_conflict_and_abort() {
    let (repo, _base) = gaw05_init_t4151_base_repo();
    let p = repo.path();

    fs::write(p.join("file-1"), "1-changed\n").expect("write file-1");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add file-1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change file-1", "--no-verify"], p),
        "commit change",
    );
    let fp = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], p);
    assert_cli_success(&fp, "format-patch");
    let patch_dir = tempdir().expect("patch dir");
    let patch_file = patch_dir.path().join("0001-change.patch");
    fs::write(&patch_file, &fp.stdout).expect("write patch");

    // 1. Exact upstream t4151#12 (TC-0081): checkout -f --orphan, reset, am -3.
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "--orphan", "orphan"], p),
        "checkout -f --orphan orphan",
    );
    assert_cli_success(&run_libra_command(&["reset"], p), "unborn mixed reset");
    let staged = run_libra_command(&["ls-files"], p);
    assert_cli_success(&staged, "ls-files after unborn reset");
    assert!(
        staged.stdout.is_empty(),
        "index must be empty after unborn reset"
    );

    let am = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
    assert!(
        !am.status.success(),
        "am -3 must stop on conflict/overwrite on unborn branch"
    );
    assert_eq!(
        fs::read_to_string(p.join("file-1")).expect("read file-1"),
        "1-changed\n",
        "untracked file-1 must not be overwritten"
    );
    let abort = run_libra_command(&["am", "--abort"], p);
    assert_cli_success(&abort, "am --abort on unborn branch");
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success(),
        "HEAD must stay unborn after abort"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["symbolic-ref", "HEAD"], p).stdout).trim(),
        "refs/heads/orphan"
    );
    assert_eq!(
        fs::read_to_string(p.join("file-1")).expect("read file-1 after abort"),
        "1-changed\n",
        "pre-existing untracked file-1 must survive abort"
    );

    // 2. Clean-worktree unborn variant: remove file-1, am -3 pauses, am --abort restores unborn state.
    fs::remove_file(p.join("file-1")).expect("remove file-1");
    let am2 = run_libra_command(&["am", "-3", patch_file.to_str().unwrap()], p);
    assert!(
        !am2.status.success(),
        "am -3 must pause when target missing on unborn branch"
    );
    assert_cli_success(
        &run_libra_command(&["am", "--abort"], p),
        "abort second unborn am",
    );
    assert!(
        !run_libra_command(&["rev-parse", "HEAD"], p)
            .status
            .success()
    );
}

#[test]
fn gaw05_t4151_17_and_18_am_skip_and_abort_preserve_index_stat_info() {
    use std::time::{Duration, UNIX_EPOCH};

    let (repo, base) = gaw05_init_t4151_base_repo();
    let p = repo.path();

    fs::write(p.join("file-1"), "1-patch\n").expect("write patch");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch file-1", "--no-verify"], p),
        "commit patch",
    );
    let fp = run_libra_command(&["format-patch", "-1", "--stdout", "HEAD"], p);
    assert_cli_success(&fp, "format-patch");
    let patch_dir = tempdir().expect("patch dir");
    let patch_file = patch_dir.path().join("0001.patch");
    fs::write(&patch_file, &fp.stdout).expect("write patch");

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &base], p),
        "reset base",
    );
    fs::write(p.join("file-1"), "1-diverged\n").expect("write diverged");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add diverged");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "diverge file-1", "--no-verify"], p),
        "commit diverged",
    );

    // Pin file-2 mtime to a fixed past epoch timestamp and refresh the index.
    let fixed_mtime = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    fs::File::options()
        .write(true)
        .open(p.join("file-2"))
        .expect("open file-2")
        .set_modified(fixed_mtime)
        .expect("set file-2 mtime");
    assert_cli_success(
        &run_libra_command(&["update-index", "--refresh"], p),
        "update-index --refresh",
    );
    let idx_before = git_internal::internal::index::Index::load(p.join(".libra/index"))
        .expect("load index before");
    let entry_before = idx_before.get("file-2", 0).expect("file-2 entry before");
    let before_mtime = entry_before.mtime.clone();
    let before_ctime = entry_before.ctime.clone();

    // t4151#17 (TC-0098): `am --skip` preserves index stat info on file-2.
    assert!(
        !run_libra_command(&["am", patch_file.to_str().unwrap()], p)
            .status
            .success()
    );
    assert_cli_success(&run_libra_command(&["am", "--skip"], p), "am --skip");
    let idx_after_skip = git_internal::internal::index::Index::load(p.join(".libra/index"))
        .expect("load index after skip");
    let entry_after_skip = idx_after_skip
        .get("file-2", 0)
        .expect("file-2 entry after skip");
    assert_eq!(
        entry_after_skip.mtime, before_mtime,
        "am --skip must preserve mtime"
    );
    assert_eq!(
        entry_after_skip.ctime, before_ctime,
        "am --skip must preserve ctime"
    );
    assert_cli_success(
        &run_libra_command(&["diff-files", "--exit-code", "--quiet"], p),
        "diff-files clean after am --skip",
    );

    // t4151#18 (TC-0111): `am --abort` preserves index stat info on file-2.
    assert!(
        !run_libra_command(&["am", patch_file.to_str().unwrap()], p)
            .status
            .success()
    );
    assert_cli_success(&run_libra_command(&["am", "--abort"], p), "am --abort");
    let idx_after_abort = git_internal::internal::index::Index::load(p.join(".libra/index"))
        .expect("load index after abort");
    let entry_after_abort = idx_after_abort
        .get("file-2", 0)
        .expect("file-2 entry after abort");
    assert_eq!(
        entry_after_abort.mtime, before_mtime,
        "am --abort must preserve mtime"
    );
    assert_eq!(
        entry_after_abort.ctime, before_ctime,
        "am --abort must preserve ctime"
    );
    assert_cli_success(
        &run_libra_command(&["diff-files", "--exit-code", "--quiet"], p),
        "diff-files clean after am --abort",
    );
}

#[test]
fn gaw05_t4151_19_am_abort_fails_cleanly_keeping_blocking_dir() {
    let (repo, base) = gaw05_init_t4151_base_repo();
    let p = repo.path();

    // Patch 1 modifies file-2; Patch 2 modifies file-1 (will conflict).
    fs::write(p.join("file-2"), "2-from-patch1\n").expect("write file-2");
    assert_cli_success(&run_libra_command(&["add", "file-2"], p), "add p1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch 1", "--no-verify"], p),
        "commit p1",
    );
    fs::write(p.join("file-1"), "1-from-patch2\n").expect("write file-1");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add p2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch 2", "--no-verify"], p),
        "commit p2",
    );
    let mbox = run_libra_command(&["format-patch", "--stdout", &format!("{base}..HEAD")], p);
    assert_cli_success(&mbox, "format-patch series");
    let patch_dir = tempdir().expect("patch dir");
    let series = patch_dir.path().join("series.mbox");
    fs::write(&series, &mbox.stdout).expect("write series");

    // Diverge file-1 so patch 1 applies and patch 2 pauses.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &base], p),
        "reset base",
    );
    fs::write(p.join("file-1"), "1-diverged\n").expect("write diverged");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add diverged");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "diverged", "--no-verify"], p),
        "commit diverged",
    );
    let pre_am_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert!(
        !run_libra_command(&["am", series.to_str().unwrap()], p)
            .status
            .success()
    );
    let paused_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_ne!(
        paused_head, pre_am_head,
        "patch 1 must have committed before patch 2 paused"
    );

    // Replace file-2 with a directory `file-2/` containing user data (t4151#19 / TC-0084).
    fs::remove_file(p.join("file-2")).expect("rm file-2");
    fs::create_dir_all(p.join("file-2")).expect("mkdir file-2");
    fs::write(p.join("file-2/keep.txt"), "precious\n").expect("write keep.txt");

    let blocked = run_libra_command(&["am", "--abort"], p);
    assert_eq!(
        blocked.status.code(),
        Some(128),
        "am --abort must fail cleanly when blocked by file-2/"
    );
    assert_eq!(
        fs::read_to_string(p.join("file-2/keep.txt")).expect("keep.txt preserved"),
        "precious\n"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        paused_head,
        "HEAD must stay unchanged when clean_index fails"
    );

    // Once blocking directory is removed and file-2 restored to paused HEAD, abort succeeds.
    fs::remove_dir_all(p.join("file-2")).expect("remove blocking dir");
    fs::write(p.join("file-2"), "2-from-patch1\n").expect("restore p1 file-2");
    assert_cli_success(
        &run_libra_command(&["am", "--abort"], p),
        "abort after clearing blocker",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        pre_am_head
    );
    assert_eq!(
        fs::read_to_string(p.join("file-2")).expect("restored base file-2"),
        "2-base\n"
    );
}

#[test]
fn gaw05_t4151_20_am_abort_cleans_new_file_keeping_modified_file_2() {
    let (repo, base) = gaw05_init_t4151_base_repo();
    let p = repo.path();

    // Patch 1 adds `new-file` (leaving `file-2` untouched); Patch 2 conflicts on `file-1`.
    fs::write(p.join("new-file"), "brand-new\n").expect("write new-file");
    assert_cli_success(&run_libra_command(&["add", "new-file"], p), "add new-file");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add new-file", "--no-verify"], p),
        "commit p1",
    );
    fs::write(p.join("file-1"), "1-from-patch2\n").expect("write file-1");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add p2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "patch 2", "--no-verify"], p),
        "commit p2",
    );
    let mbox = run_libra_command(&["format-patch", "--stdout", &format!("{base}..HEAD")], p);
    assert_cli_success(&mbox, "format-patch series");
    let patch_dir = tempdir().expect("patch dir");
    let series = patch_dir.path().join("series.mbox");
    fs::write(&series, &mbox.stdout).expect("write series");

    assert_cli_success(
        &run_libra_command(&["reset", "--hard", &base], p),
        "reset base",
    );
    fs::write(p.join("file-1"), "1-diverged\n").expect("write diverged");
    assert_cli_success(&run_libra_command(&["add", "file-1"], p), "add diverged");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "diverged", "--no-verify"], p),
        "commit diverged",
    );
    let pre_am_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert!(
        !run_libra_command(&["am", series.to_str().unwrap()], p)
            .status
            .success()
    );
    assert!(
        p.join("new-file").exists(),
        "patch 1 must have created new-file"
    );

    // Modify untouched file-2 locally while paused (t4151#20 / TC-0085).
    fs::write(p.join("file-2"), "2-local-edit\n").expect("edit file-2");

    assert_cli_success(&run_libra_command(&["am", "--abort"], p), "am --abort");
    assert!(
        !p.join("new-file").exists(),
        "new-file from patch 1 must be removed"
    );
    assert_eq!(
        fs::read_to_string(p.join("file-2")).expect("read file-2"),
        "2-local-edit\n",
        "local edit on untouched file-2 must be preserved"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout).trim(),
        pre_am_head,
        "HEAD must return to pre-am commit"
    );
}

/// GIC-17 (#987 / TC-2569 / `t7103-reset-bare.sh#7`): `GIT_DIR` + `GIT_WORK_TREE`
/// (and `--git-dir` + `--work-tree`) override `core.bare=true` so `reset --hard`
/// populates the explicit worktree instead of failing with `WorkTreeRequired`.
///
/// Requires the coordinator `src/command/reset.rs` join-pass routing
/// `reset::is_bare_repository()` through `util::is_effective_bare_repository()`.
#[test]
fn gic17_tc2569_reset_hard_with_explicit_work_tree_over_core_bare() {
    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("file"), "hello bare worktree\n").expect("write file");
    assert_cli_success(&run_libra_command(&["add", "file"], &src), "add file");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "initial bare commit", "--no-verify"],
            &src,
        ),
        "commit initial",
    );

    let bare = root.path().join("bare.libra");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().expect("utf-8 src"),
                bare.to_str().expect("utf-8 bare"),
            ],
            root.path(),
        ),
        "clone --bare",
    );

    // Without GIT_WORK_TREE / --work-tree, bare `reset --hard` must still fail.
    let bare_refusal = run_libra_command(&["reset", "--hard"], &bare);
    assert!(!bare_refusal.status.success());
    let bare_stderr = String::from_utf8_lossy(&bare_refusal.stderr);
    assert!(
        bare_stderr.contains("this operation must be run in a work tree"),
        "expected WorkTreeRequired without GIT_WORK_TREE, got:\n{bare_stderr}"
    );

    // 1. Env vars: `GIT_WORK_TREE=$PWD/wt_env GIT_DIR=$PWD/bare.libra libra reset --hard`
    let wt_env = root.path().join("wt_env");
    fs::create_dir_all(&wt_env).expect("mkdir wt_env");
    let env_reset = run_libra_command_with_env(
        &["reset", "--hard"],
        root.path(),
        &[
            ("GIT_DIR", bare.to_str().expect("utf-8 bare")),
            ("GIT_WORK_TREE", wt_env.to_str().expect("utf-8 wt_env")),
        ],
    );
    assert_cli_success(&env_reset, "TC-2569 env GIT_WORK_TREE reset --hard");
    let env_stdout = String::from_utf8_lossy(&env_reset.stdout);
    assert!(
        env_stdout.contains("HEAD is now at") && env_stdout.contains("initial bare commit"),
        "unexpected reset --hard stdout:\n{env_stdout}"
    );
    assert_eq!(
        fs::read_to_string(wt_env.join("file")).expect("read wt_env/file"),
        "hello bare worktree\n"
    );

    let env_status = run_libra_command_with_env(
        &["status", "--short", "--no-branch"],
        root.path(),
        &[
            ("GIT_DIR", bare.to_str().expect("utf-8 bare")),
            ("GIT_WORK_TREE", wt_env.to_str().expect("utf-8 wt_env")),
        ],
    );
    assert_cli_success(&env_status, "status after TC-2569 env reset --hard");
    assert!(
        String::from_utf8_lossy(&env_status.stdout)
            .trim()
            .is_empty(),
        "expected clean status after reset --hard, got:\n{}",
        String::from_utf8_lossy(&env_status.stdout)
    );

    // 2. CLI flags: `libra --git-dir=<bare> --work-tree=<wt_cli> reset --hard`
    let wt_cli = root.path().join("wt_cli");
    fs::create_dir_all(&wt_cli).expect("mkdir wt_cli");
    let cli_reset = run_libra_command(
        &[
            "--git-dir",
            bare.to_str().expect("utf-8 bare"),
            "--work-tree",
            wt_cli.to_str().expect("utf-8 wt_cli"),
            "reset",
            "--hard",
        ],
        root.path(),
    );
    assert_cli_success(&cli_reset, "TC-2569 CLI --work-tree reset --hard");
    let cli_stdout = String::from_utf8_lossy(&cli_reset.stdout);
    assert!(
        cli_stdout.contains("HEAD is now at") && cli_stdout.contains("initial bare commit"),
        "unexpected CLI reset --hard stdout:\n{cli_stdout}"
    );
    assert_eq!(
        fs::read_to_string(wt_cli.join("file")).expect("read wt_cli/file"),
        "hello bare worktree\n"
    );
}
