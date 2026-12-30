//! Tests for the show command, verifying correct display of commits and tags.
//! Tests use CLI commands via the libra binary.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, path::PathBuf, process::Command};

use git_internal::internal::object::{commit::Commit, tree::Tree};
#[cfg(feature = "storage-sqlite")]
use libra::internal::{db::get_db_conn_instance, model::reference};
use libra::{
    command::load_object,
    internal::head::Head,
    utils::{
        error::StableErrorCode, object_ext::TreeExt, output::OutputConfig, test::ChangeDirGuard,
    },
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use serial_test::serial;

use super::{
    assert_cli_success, create_committed_repo_via_cli, loose_object_path, parse_cli_error_stderr,
    parse_json_stdout, run_libra_command, run_libra_command_with_stdin,
};

/// Initialize a temporary CLI repository without real-user signing keys.
fn init_temp_repo() -> tempfile::TempDir {
    let temp_dir = tempfile::tempdir().expect("Failed to create temporary directory");
    let temp_path = temp_dir.path();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["init", "--vault", "false"])
        .output()
        .expect("Failed to execute libra binary");

    if !output.status.success() {
        panic!(
            "Failed to initialize libra repository: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    temp_dir
}

/// Configure user identity for commits using CLI.
fn configure_user_identity(temp_path: &std::path::Path) {
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["config", "user.name", "Test User"])
        .output()
        .expect("Failed to configure user.name");

    if !output.status.success() {
        panic!(
            "Failed to configure user.name: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["config", "user.email", "test@example.com"])
        .output()
        .expect("Failed to configure user.email");

    if !output.status.success() {
        panic!(
            "Failed to configure user.email: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Create a commit with a file using CLI.
fn create_commit(temp_path: &std::path::Path, filename: &str, content: &str, message: &str) {
    // Create file
    std::fs::write(temp_path.join(filename), content).expect("Failed to create file");

    // Add file
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["add", filename])
        .output()
        .expect("Failed to add file");

    if !output.status.success() {
        panic!(
            "Failed to add file: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    // Commit
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["commit", "-m", message, "--no-verify"])
        .output()
        .expect("Failed to commit");

    if !output.status.success() {
        panic!(
            "Failed to commit: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Create a lightweight tag using CLI.
fn create_lightweight_tag(temp_path: &std::path::Path, tag_name: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["tag", tag_name])
        .output()
        .expect("Failed to create lightweight tag");

    if !output.status.success() {
        panic!(
            "Failed to create tag: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// Create an annotated tag using CLI.
fn create_annotated_tag(temp_path: &std::path::Path, tag_name: &str, message: &str) {
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["tag", tag_name, "-m", message])
        .output()
        .expect("Failed to create annotated tag");

    if !output.status.success() {
        panic!(
            "Failed to create annotated tag: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn test_show_cli_badref_returns_cli_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["show", "badref"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(stderr.contains("fatal: bad revision 'badref'"));
    assert!(stderr.contains("Error-Code: LBR-CLI-003"));
    assert!(stderr.contains("Hint: use 'libra log --oneline' to see available commits"));
}

#[test]
fn test_show_patch_with_stat_emits_stat_then_patch() {
    // `--patch-with-stat` (Git's `-p --stat`) emits the diffstat summary line AND
    // the full patch body, with the stat appearing before the patch.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("tracked.txt"), "first\nsecond\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "stage edit");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "edit tracked", "--no-verify"], p),
        "commit edit",
    );

    let output = run_libra_command(&["show", "--patch-with-stat", "HEAD"], p);
    assert_cli_success(&output, "show --patch-with-stat HEAD");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();

    let stat_pos = stdout
        .find("file changed")
        .expect("diffstat summary line is present");
    let patch_pos = stdout.find("@@ ").expect("patch hunk header is present");
    assert!(
        stdout.contains("diff --git"),
        "the full patch is emitted: {stdout}"
    );
    assert!(
        stat_pos < patch_pos,
        "the diffstat appears before the patch: {stdout}"
    );

    // The stat block matches `show --stat` (the flag reuses the same diffstat).
    let stat_only = run_libra_command(&["show", "--stat", "HEAD"], p);
    let stat_only_out = String::from_utf8_lossy(&stat_only.stdout);
    let summary_line = stat_only_out
        .lines()
        .find(|l| l.contains("file changed"))
        .expect("show --stat summary line");
    assert!(
        stdout.contains(summary_line),
        "--patch-with-stat reuses the --stat summary line ({summary_line:?}): {stdout}"
    );
}

#[test]
fn test_show_summary_reports_created_files() {
    // The initial commit creates `tracked.txt`, so `show --summary` on the root
    // commit (diffed against the empty tree) must list it as a create-mode entry
    // and must not emit the full patch body.
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["show", "--summary", "HEAD"], repo.path());
    assert_cli_success(&output, "show --summary HEAD");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("create mode") && stdout.contains("tracked.txt"),
        "show --summary should list the created file: {stdout}"
    );
    assert!(
        !stdout.contains("\n+") && !stdout.contains("@@ "),
        "show --summary should not print the patch body: {stdout}"
    );
}

#[test]
fn test_show_pretty_custom_format() {
    let repo = create_committed_repo_via_cli();

    // -s skips the patch so only the formatted header is emitted.
    let output = run_libra_command(
        &["show", "-s", "--pretty=format:HASH=%h SUBJECT=%s", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&output, "show -s --pretty=format:...");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("HASH=") && stdout.contains("SUBJECT="),
        "custom pretty template should drive the header, got: {stdout}"
    );
    // The default "commit <40-hex>\nAuthor:" header must NOT appear under --pretty.
    assert!(
        !stdout.contains("Author:"),
        "--pretty should replace the default header, got: {stdout}"
    );
}

#[test]
fn test_show_cli_outside_repository_returns_repo_not_found() {
    let temp = tempfile::tempdir().expect("failed to create tempdir");

    let output = run_libra_command(&["show", "HEAD"], temp.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-001");
    assert_eq!(report.category, "repo");
    assert!(
        stderr.contains("fatal: not a libra repository"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_show_json_commit_output_includes_type_and_files() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "show", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "commit");
    assert_eq!(json["data"]["subject"], "base");
    assert!(json["data"]["files"].as_array().is_some());
}

#[test]
fn test_show_quiet_suppresses_human_output() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--quiet", "show", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "unexpected stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_show_non_quiet_uses_forced_pager() {
    if cfg!(windows) {
        return;
    }

    use libra::{
        command::show::{ShowArgs, execute_safe},
        utils::{
            pager::LIBRA_PAGER_ENV,
            test::{ChangeDirGuard, ScopedEnvVar},
        },
    };

    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let missing_bin_dir = tempfile::tempdir().expect("failed to create missing-bin dir");
    let _path = ScopedEnvVar::set("PATH", missing_bin_dir.path());
    let _git_pager = ScopedEnvVar::unset("GIT_PAGER");
    let _env_pager = ScopedEnvVar::unset("PAGER");
    let _pager = ScopedEnvVar::set(LIBRA_PAGER_ENV, "always");

    let args = ShowArgs {
        diff_filter: None,
        textconv: false,
        no_textconv: false,
        color_moved: None,
        no_color_moved: false,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        full_diff: false,
        word_diff: None,
        word_diff_regex: None,
        color_words: None,
        patience: false,
        anchored: Vec::new(),
        no_abbrev_commit: false,
        show_signature: false,
        no_show_signature: false,
        no_expand_tabs: false,
        no_notes: false,
        notes: None,
        show_notes: None,
        dirstat: None,
        dirstat_by_file: None,
        no_mailmap: false,
        object: Some("HEAD".to_string()),
        no_patch: true,
        oneline: false,
        pretty: None,
        format: None,
        date: None,
        abbrev_commit: false,
        name_only: false,
        name_status: false,
        raw: false,
        stat: false,
        patch_with_stat: false,
        summary: false,
        pathspec: vec![],
        pathspec_separator: false,
    };

    let err = execute_safe(args, &OutputConfig::default())
        .await
        .expect_err("forced pager should be initialized for non-quiet show output");
    assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
    assert!(
        err.message().contains("failed to execute pager"),
        "unexpected pager error: {}",
        err.message()
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_show_quiet_still_validates_patch_generation() {
    use libra::command::show::{ShowArgs, execute_safe};

    let repo = create_committed_repo_via_cli();

    let tracked_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let commit: Commit = load_object(&head).expect("expected HEAD commit object");
        let tree: Tree = load_object(&commit.tree_id).expect("expected HEAD tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in HEAD tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &tracked_blob))
        .expect("failed to delete committed blob");
    std::fs::write(
        repo.path().join("tracked.txt"),
        "mutated worktree fallback\n",
    )
    .expect("failed to mutate worktree file");

    let _guard = ChangeDirGuard::new(repo.path());
    let args = ShowArgs {
        diff_filter: None,
        textconv: false,
        no_textconv: false,
        color_moved: None,
        no_color_moved: false,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        full_diff: false,
        word_diff: None,
        word_diff_regex: None,
        color_words: None,
        patience: false,
        anchored: Vec::new(),
        no_abbrev_commit: false,
        show_signature: false,
        no_show_signature: false,
        no_expand_tabs: false,
        no_notes: false,
        notes: None,
        show_notes: None,
        dirstat: None,
        dirstat_by_file: None,
        no_mailmap: false,
        object: Some("HEAD".to_string()),
        no_patch: false,
        oneline: false,
        pretty: None,
        format: None,
        date: None,
        abbrev_commit: false,
        name_only: false,
        name_status: false,
        raw: false,
        stat: false,
        patch_with_stat: false,
        summary: false,
        pathspec: vec![],
        pathspec_separator: false,
    };
    let output = OutputConfig {
        quiet: true,
        ..OutputConfig::default()
    };

    let err = execute_safe(args, &output)
        .await
        .expect_err("quiet show should still validate patch generation");
    assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
    assert!(
        err.message().contains("failed to load blob object"),
        "unexpected error: {}",
        err.message()
    );
}

/// Quiet --stat uses tree-level comparison (same as human --stat), so missing
/// blob contents do not cause a failure — matching the human path semantics.
#[tokio::test]
#[serial(cwd)]
async fn test_show_quiet_stat_succeeds_with_missing_blob_like_human_path() {
    use libra::command::show::{ShowArgs, execute_safe};

    let repo = create_committed_repo_via_cli();

    let tracked_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let commit: Commit = load_object(&head).expect("expected HEAD commit object");
        let tree: Tree = load_object(&commit.tree_id).expect("expected HEAD tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in HEAD tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &tracked_blob))
        .expect("failed to delete committed blob");

    let _guard = ChangeDirGuard::new(repo.path());
    let args = ShowArgs {
        diff_filter: None,
        textconv: false,
        no_textconv: false,
        color_moved: None,
        no_color_moved: false,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        full_diff: false,
        word_diff: None,
        word_diff_regex: None,
        color_words: None,
        patience: false,
        anchored: Vec::new(),
        no_abbrev_commit: false,
        show_signature: false,
        no_show_signature: false,
        no_expand_tabs: false,
        no_notes: false,
        notes: None,
        show_notes: None,
        dirstat: None,
        dirstat_by_file: None,
        no_mailmap: false,
        object: Some("HEAD".to_string()),
        no_patch: false,
        oneline: false,
        pretty: None,
        format: None,
        date: None,
        abbrev_commit: false,
        name_only: false,
        name_status: false,
        raw: false,
        stat: true,
        patch_with_stat: false,
        summary: false,
        pathspec: vec![],
        pathspec_separator: false,
    };
    let output = OutputConfig {
        quiet: true,
        ..OutputConfig::default()
    };

    // --stat only needs tree-level file lists, not blob contents, so quiet
    // mode should succeed even when the blob object is missing.
    execute_safe(args, &output)
        .await
        .expect("quiet show --stat should succeed with tree-only validation");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_show_json_commit_refs_are_best_effort_on_corrupt_branch_metadata() {
    let repo = create_committed_repo_via_cli();

    let create_branch = run_libra_command(&["branch", "topic"], repo.path());
    assert!(
        create_branch.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&create_branch.stderr)
    );

    let _guard = ChangeDirGuard::new(repo.path());
    let db = get_db_conn_instance().await;
    let topic = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq("topic"))
        .filter(reference::Column::Remote.is_null())
        .one(&db)
        .await
        .unwrap()
        .expect("expected topic branch row");
    let mut topic: reference::ActiveModel = topic.into();
    topic.commit = Set(Some("not-a-valid-hash".to_string()));
    topic.update(&db).await.unwrap();

    let output = run_libra_command(&["--json", "show", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "commit");
    let refs = json["data"]["refs"]
        .as_array()
        .expect("refs should be an array");
    assert!(
        refs.iter().any(|value| value == "HEAD -> main"),
        "expected HEAD ref to survive best-effort ref collection, got: {refs:?}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_show_patch_fails_when_commit_blob_is_missing() {
    let repo = create_committed_repo_via_cli();

    let tracked_blob = {
        let _guard = ChangeDirGuard::new(repo.path());
        let head = Head::current_commit().await.expect("expected HEAD commit");
        let commit: Commit = load_object(&head).expect("expected HEAD commit object");
        let tree: Tree = load_object(&commit.tree_id).expect("expected HEAD tree");
        tree.get_plain_items()
            .expect("storage")
            .into_iter()
            .find(|(path, _)| path == &PathBuf::from("tracked.txt"))
            .map(|(_, hash)| hash.to_string())
            .expect("expected tracked.txt blob in HEAD tree")
    };
    std::fs::remove_file(loose_object_path(repo.path(), &tracked_blob))
        .expect("failed to delete committed blob");
    std::fs::write(
        repo.path().join("tracked.txt"),
        "mutated worktree fallback\n",
    )
    .expect("failed to mutate worktree file");

    let output = run_libra_command(&["show", "HEAD"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to load blob object"),
        "expected repo corruption error, got: {stderr}"
    );
}

#[test]
fn test_show_json_annotated_tag_hash_preserves_tag_schema() {
    let repo = init_temp_repo();
    configure_user_identity(repo.path());
    create_commit(repo.path(), "tracked.txt", "tracked\n", "base");
    create_annotated_tag(repo.path(), "v1.0.0", "release notes");

    let show_ref = run_libra_command(&["show-ref", "--tags", "v1.0.0"], repo.path());
    assert!(
        show_ref.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&show_ref.stderr)
    );
    let stdout = String::from_utf8_lossy(&show_ref.stdout);
    let tag_hash = stdout
        .split_whitespace()
        .next()
        .expect("show-ref should return the tag object hash");

    let output = run_libra_command(&["--json", "show", tag_hash], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "tag");
    assert_eq!(json["data"]["tag_name"], "v1.0.0");
    assert_eq!(json["data"]["message"], "release notes");
    assert_eq!(json["data"]["target_type"], "commit");
    assert!(json["data"]["tagger_name"].as_str().is_some());
}

#[test]
fn test_show_hex_like_tag_name_falls_back_to_ref_resolution() {
    let repo = init_temp_repo();
    configure_user_identity(repo.path());
    create_commit(repo.path(), "tracked.txt", "tracked\n", "base");

    let hex_like_tag = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    create_lightweight_tag(repo.path(), hex_like_tag);

    let human_output = run_libra_command(&["show", hex_like_tag], repo.path());
    assert!(
        human_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human_output.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&human_output.stdout);
    assert!(
        human_stdout.contains("base"),
        "expected human output to resolve the tag ref, got: {human_stdout}"
    );

    let json_output = run_libra_command(&["--json", "show", hex_like_tag], repo.path());
    assert!(
        json_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&json_output.stderr)
    );
    let json = parse_json_stdout(&json_output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "commit");
    assert_eq!(json["data"]["subject"], "base");
}

#[test]
fn test_show_json_commit_output_respects_pathspec_filters() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "tracked\nupdated\n")
        .expect("failed to update tracked file");
    std::fs::write(repo.path().join("other.txt"), "other\n").expect("failed to create other file");

    let add_output = run_libra_command(&["add", "tracked.txt", "other.txt"], repo.path());
    assert!(
        add_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&add_output.stderr)
    );

    let commit_output = run_libra_command(&["commit", "-m", "update", "--no-verify"], repo.path());
    assert!(
        commit_output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&commit_output.stderr)
    );

    let unfiltered = run_libra_command(&["--json", "show", "HEAD"], repo.path());
    assert!(
        unfiltered.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&unfiltered.stderr)
    );
    let unfiltered_json = parse_json_stdout(&unfiltered);
    assert_eq!(
        unfiltered_json["data"]["files"]
            .as_array()
            .expect("files should be an array")
            .len(),
        2
    );

    let filtered = run_libra_command(&["--json", "show", "HEAD", "tracked.txt"], repo.path());
    assert!(
        filtered.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&filtered.stderr)
    );

    let filtered_json = parse_json_stdout(&filtered);
    let files = filtered_json["data"]["files"]
        .as_array()
        .expect("files should be an array");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0]["path"], "tracked.txt");
    assert_eq!(files[0]["status"], "modified");
}

#[tokio::test]
#[serial(cwd)]
async fn test_show_tree_output_uses_git_modes_and_types() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let head = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head).unwrap();
    let tree_hash = commit.tree_id.to_string();

    let human = run_libra_command(&["show", &tree_hash], repo.path());
    assert!(
        human.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&human.stderr)
    );
    let human_stdout = String::from_utf8_lossy(&human.stdout);
    // ADR-LG-05 item 3 / M-SHOWTREE: human `show <tree>` prints Git's short
    // form (`tree <name>`, blank line, entry names only), while `--json`
    // keeps the mode/type/hash schema.
    assert!(
        human_stdout.contains(&format!("tree {tree_hash}\n\ntracked.txt\n")),
        "expected Git-style tree output, got: {human_stdout}"
    );
    assert!(
        !human_stdout.contains("100644 blob"),
        "human tree output no longer prints modes/types: {human_stdout}"
    );

    let output = run_libra_command(&["--json", "show", &tree_hash], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "tree");
    let tracked_entry = json["data"]["entries"]
        .as_array()
        .expect("tree entries should be an array")
        .iter()
        .find(|entry| entry["name"] == "tracked.txt")
        .expect("tracked.txt should be present in tree output");
    assert_eq!(tracked_entry["mode"], "100644");
    assert_eq!(tracked_entry["object_type"], "blob");
}

/// Test that show can display a lightweight tag.
#[tokio::test]
async fn test_show_lightweight_tag() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "file.txt", "content", "Initial commit");

    // Create a lightweight tag
    create_lightweight_tag(temp_path, "v1.0-light");

    // Show the tag via CLI
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["show", "v1.0-light", "--no-patch"])
        .output()
        .expect("Failed to execute show command");

    assert!(
        output.status.success(),
        "show command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("commit"),
        "Output should contain 'commit': {}",
        stdout
    );
    assert!(
        stdout.contains("Initial commit"),
        "Output should contain commit message: {}",
        stdout
    );
}

/// Test that show displays an annotated tag with its metadata.
#[tokio::test]
async fn test_show_annotated_tag() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "file.txt", "content", "Initial commit");

    // Create an annotated tag with a message
    create_annotated_tag(temp_path, "v1.0-annotated", "Release v1.0.0");

    // Show the annotated tag via CLI
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["show", "v1.0-annotated", "--no-patch"])
        .output()
        .expect("Failed to execute show command");

    assert!(
        output.status.success(),
        "show command failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);

    // Annotated tag should show tag info
    assert!(
        stdout.contains("tag"),
        "Output should contain 'tag': {}",
        stdout
    );
    assert!(
        stdout.contains("v1.0-annotated"),
        "Output should contain tag name: {}",
        stdout
    );
    assert!(
        stdout.contains("Release v1.0.0"),
        "Output should contain tag message: {}",
        stdout
    );
    assert!(
        stdout.contains("Test User"),
        "Output should contain tagger name: {}",
        stdout
    );
}

/// Test that show can handle multiple commits with different tags.
#[tokio::test]
async fn test_show_multiple_tags() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "file.txt", "content v1", "Feature one");

    // Create first tag on initial commit
    create_lightweight_tag(temp_path, "v0.1.0");

    // Make second commit
    create_commit(temp_path, "file.txt", "content v2", "Feature two");

    // Create second tag on latest commit
    create_lightweight_tag(temp_path, "v0.2.0");

    // Show first tag via CLI
    let output1 = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["show", "v0.1.0", "--no-patch"])
        .output()
        .expect("Failed to execute show command");

    assert!(
        output1.status.success(),
        "show v0.1.0 failed: {}",
        String::from_utf8_lossy(&output1.stderr)
    );

    let stdout1 = String::from_utf8_lossy(&output1.stdout);
    assert!(
        stdout1.contains("Feature one"),
        "v0.1.0 should show 'Feature one': {}",
        stdout1
    );

    // Show second tag via CLI
    let output2 = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["show", "v0.2.0", "--no-patch"])
        .output()
        .expect("Failed to execute show command");

    assert!(
        output2.status.success(),
        "show v0.2.0 failed: {}",
        String::from_utf8_lossy(&output2.stderr)
    );

    let stdout2 = String::from_utf8_lossy(&output2.stdout);
    assert!(
        stdout2.contains("Feature two"),
        "v0.2.0 should show 'Feature two': {}",
        stdout2
    );
}

/// Test that show handles non-existent tags gracefully.
#[tokio::test]
async fn test_show_nonexistent_tag() {
    let temp_dir = init_temp_repo();
    let temp_path = temp_dir.path();

    configure_user_identity(temp_path);
    create_commit(temp_path, "file.txt", "content", "Initial commit");

    // Show a non-existent tag via CLI
    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp_path))
        .current_dir(temp_path)
        .args(["show", "nonexistent-tag"])
        .output()
        .expect("Failed to execute show command");

    // Should fail with error
    assert!(
        !output.status.success(),
        "show command should fail for non-existent tag"
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("bad revision") || stderr.contains("fatal"),
        "Error output should indicate bad revision: {}",
        stderr
    );
}

/// Test that `show::execute_safe` returns a structured `CliError` for an
/// invalid object reference when called through the API.
#[tokio::test]
#[serial(cwd)]
async fn test_show_execute_safe_bad_ref_returns_cli_error() {
    use libra::{
        command::show::{ShowArgs, execute_safe},
        utils::test::{self, ChangeDirGuard},
    };
    use tempfile::tempdir;

    let temp = tempdir().expect("failed to create temp dir");
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = ChangeDirGuard::new(temp.path());

    let args = ShowArgs {
        diff_filter: None,
        textconv: false,
        no_textconv: false,
        color_moved: None,
        no_color_moved: false,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        full_diff: false,
        word_diff: None,
        word_diff_regex: None,
        color_words: None,
        patience: false,
        anchored: Vec::new(),
        no_abbrev_commit: false,
        show_signature: false,
        no_show_signature: false,
        no_expand_tabs: false,
        no_notes: false,
        notes: None,
        show_notes: None,
        dirstat: None,
        dirstat_by_file: None,
        no_mailmap: false,
        object: Some("nonexistent_ref_abc123".to_string()),
        no_patch: false,
        oneline: false,
        pretty: None,
        format: None,
        date: None,
        abbrev_commit: false,
        name_only: false,
        name_status: false,
        raw: false,
        stat: false,
        patch_with_stat: false,
        summary: false,
        pathspec: vec![],
        pathspec_separator: false,
    };
    let result = execute_safe(args, &OutputConfig::default()).await;
    assert!(result.is_err(), "execute_safe should fail for bad ref");
    let err = result.unwrap_err();
    assert_eq!(
        err.exit_code(),
        129,
        "bad revision should map to the invalid-target exit code"
    );
    assert_eq!(err.stable_code().as_str(), "LBR-CLI-003");
    assert!(
        err.message().contains("bad revision") || err.message().contains("unknown revision"),
        "error should mention bad revision, got: {}",
        err.message()
    );
}

/// Test that `show::execute_safe` returns a structured `CliError` for an
/// invalid `<rev>:<path>` pattern.
#[tokio::test]
#[serial(cwd)]
async fn test_show_execute_safe_bad_rev_path_returns_cli_error() {
    use libra::{
        command::show::{ShowArgs, execute_safe},
        utils::test::{self, ChangeDirGuard},
    };
    use tempfile::tempdir;

    let temp = tempdir().expect("failed to create temp dir");
    test::setup_with_new_libra_in(temp.path()).await;
    let _guard = ChangeDirGuard::new(temp.path());

    let args = ShowArgs {
        diff_filter: None,
        textconv: false,
        no_textconv: false,
        color_moved: None,
        no_color_moved: false,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        full_diff: false,
        word_diff: None,
        word_diff_regex: None,
        color_words: None,
        patience: false,
        anchored: Vec::new(),
        no_abbrev_commit: false,
        show_signature: false,
        no_show_signature: false,
        no_expand_tabs: false,
        no_notes: false,
        notes: None,
        show_notes: None,
        dirstat: None,
        dirstat_by_file: None,
        no_mailmap: false,
        object: Some("HEAD:nonexistent_file.txt".to_string()),
        no_patch: false,
        oneline: false,
        pretty: None,
        format: None,
        date: None,
        abbrev_commit: false,
        name_only: false,
        name_status: false,
        raw: false,
        stat: false,
        patch_with_stat: false,
        summary: false,
        pathspec: vec![],
        pathspec_separator: false,
    };
    let result = execute_safe(args, &OutputConfig::default()).await;
    assert!(result.is_err(), "execute_safe should fail for bad rev:path");
}

#[test]
fn test_show_machine_output_is_single_line_json() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--machine", "show", "HEAD"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let non_empty_lines: Vec<&str> = stdout.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        non_empty_lines.len(),
        1,
        "machine output should be exactly one non-empty line, got: {stdout}"
    );

    let parsed: serde_json::Value =
        serde_json::from_str(non_empty_lines[0]).expect("machine output should be valid JSON");
    assert_eq!(parsed["command"], "show");
    assert_eq!(parsed["data"]["type"], "commit");
}

#[tokio::test]
#[serial(cwd)]
async fn test_show_json_blob_output_includes_content() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let head = Head::current_commit().await.unwrap();
    let commit: Commit = load_object(&head).unwrap();
    let tree: Tree = load_object(&commit.tree_id).unwrap();
    let blob_hash = tree
        .get_plain_items()
        .expect("storage")
        .into_iter()
        .find(|(path, _)| path == &PathBuf::from("tracked.txt"))
        .map(|(_, hash)| hash.to_string())
        .expect("expected tracked.txt blob");

    let output = run_libra_command(&["--json", "show", &blob_hash], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show");
    assert_eq!(json["data"]["type"], "blob");
    assert!(!json["data"]["is_binary"].as_bool().unwrap());
    assert!(
        json["data"]["content"].as_str().is_some(),
        "text blob should have content"
    );
    assert!(json["data"]["size"].as_u64().unwrap() > 0);
}

#[test]
fn test_show_json_bad_revision_returns_error() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "show", "nonexistent_ref"], repo.path());
    assert!(!output.status.success());
    assert_eq!(output.status.code(), Some(129));

    let (_stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
    assert!(report.message.contains("bad revision"));
}

#[test]
fn test_show_json_lightweight_tag_resolves_to_commit() {
    let repo = init_temp_repo();
    configure_user_identity(repo.path());
    create_commit(repo.path(), "file.txt", "content\n", "Initial commit");
    create_lightweight_tag(repo.path(), "v0.1");

    let output = run_libra_command(&["--json", "show", "v0.1"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["type"], "commit");
    assert_eq!(json["data"]["subject"], "Initial commit");
}

#[test]
fn test_show_name_status_reports_modified() {
    let repo = create_committed_repo_via_cli();
    std::fs::write(repo.path().join("tracked.txt"), "tracked\nmore\n").unwrap();
    let add = run_libra_command(&["add", "tracked.txt"], repo.path());
    assert!(
        add.status.success(),
        "add: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let commit = run_libra_command(&["commit", "-m", "modify", "--no-verify"], repo.path());
    assert!(
        commit.status.success(),
        "commit: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let out = run_libra_command(&["show", "--name-status", "HEAD"], repo.path());
    assert!(
        out.status.success(),
        "show: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("M\ttracked.txt"),
        "expected 'M<tab>tracked.txt', got: {stdout}"
    );
}

#[test]
fn test_show_name_status_reports_added() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["show", "--name-status", "HEAD"], repo.path());
    assert!(
        out.status.success(),
        "show: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("A\ttracked.txt"),
        "base commit adds tracked.txt with status A, got: {stdout}"
    );
}

#[test]
fn show_format_aliases_pretty_and_abbrev_commit_shortens_hash() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let full_hash = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // --format aliases --pretty.
    let fmt = run_libra_command(&["show", "--no-patch", "--format=%s", "HEAD"], p);
    assert_cli_success(&fmt, "show --format=%s");
    let pretty = run_libra_command(&["show", "--no-patch", "--pretty=%s", "HEAD"], p);
    assert_cli_success(&pretty, "show --pretty=%s");
    assert_eq!(
        String::from_utf8_lossy(&fmt.stdout),
        String::from_utf8_lossy(&pretty.stdout),
        "--format must alias --pretty"
    );
    assert!(
        String::from_utf8_lossy(&fmt.stdout).contains("base"),
        "subject rendered: {}",
        String::from_utf8_lossy(&fmt.stdout)
    );
    // ADR-LG-05 item 2: `--oneline`, `--pretty`, and `--format` are
    // last-one-wins rather than mutually exclusive.
    let pretty_last = run_libra_command(
        &["show", "--no-patch", "--format=%H", "--pretty=%s", "HEAD"],
        p,
    );
    assert_cli_success(&pretty_last, "show --format then --pretty");
    assert_eq!(
        String::from_utf8_lossy(&pretty_last.stdout).trim(),
        "base",
        "--pretty after --format wins"
    );
    let format_last = run_libra_command(
        &["show", "--no-patch", "--pretty=%s", "--format=%H", "HEAD"],
        p,
    );
    assert_cli_success(&format_last, "show --pretty then --format");
    assert_eq!(
        String::from_utf8_lossy(&format_last.stdout).trim(),
        full_hash,
        "--format after --pretty wins"
    );

    // --abbrev-commit shortens the default header's commit hash.
    let abbrev = run_libra_command(&["show", "--no-patch", "--abbrev-commit", "HEAD"], p);
    assert_cli_success(&abbrev, "show --abbrev-commit");
    let abbrev_s = String::from_utf8_lossy(&abbrev.stdout).into_owned();
    assert!(
        abbrev_s.contains(&format!("commit {}", &full_hash[..7])),
        "abbreviated header present: {abbrev_s:?}"
    );
    assert!(
        !abbrev_s.contains(&full_hash),
        "full 40-char hash must not appear: {abbrev_s:?}"
    );

    // `--no-abbrev-commit` shows the full hash (the default); `--abbrev-commit
    // --no-abbrev-commit` (last wins) countermands `--abbrev-commit`, so the
    // full 40-char hash appears.
    let full = run_libra_command(&["show", "--no-patch", "--no-abbrev-commit", "HEAD"], p);
    assert_cli_success(&full, "show --no-abbrev-commit");
    assert!(
        String::from_utf8_lossy(&full.stdout).contains(&format!("commit {full_hash}")),
        "full hash header present with --no-abbrev-commit"
    );
    let override_full = run_libra_command(
        &[
            "show",
            "--no-patch",
            "--abbrev-commit",
            "--no-abbrev-commit",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&override_full, "show --abbrev-commit --no-abbrev-commit");
    assert!(
        String::from_utf8_lossy(&override_full.stdout).contains(&format!("commit {full_hash}")),
        "--no-abbrev-commit countermands --abbrev-commit (full hash)"
    );
}

#[test]
fn show_log_display_no_op_flags_are_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let plain = run_libra_command(&["show"], p);
    assert_cli_success(&plain, "show");
    let plain_hdr = String::from_utf8_lossy(&plain.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .to_string();
    assert!(
        plain_hdr.starts_with("commit "),
        "show prints a commit header"
    );

    // `--no-expand-tabs`/`--no-notes`/`--no-mailmap`/`--no-show-signature`
    // (Git's log/show display options) are accepted no-ops: Libra's show expands
    // no tabs, displays no notes inline, applies no mailmap, and never displays
    // commit signatures inline. They are parsed-but-unread, so each still
    // produces the same commit header. (The per-file diff ordering of `show`
    // itself is not stable across invocations, so only the header is compared.)
    for flag in [
        "--no-expand-tabs",
        "--no-notes",
        "--no-mailmap",
        "--no-show-signature",
    ] {
        let out = run_libra_command(&["show", flag], p);
        assert_cli_success(&out, &format!("show {flag}"));
        let hdr = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert_eq!(hdr, plain_hdr, "show {flag} prints the same commit header");
    }
}

/// `show --raw` renders the raw diff format (`:<old-mode> <new-mode> <old-sha>
/// <new-sha> <status>\t<path>`) instead of a patch, matching `git show --raw`.
#[cfg(unix)]
#[test]
fn test_show_raw_diff_format() {
    use std::{fs, os::unix::fs::PermissionsExt};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // First commit: a regular file `f` and a file `d` to be deleted later.
    fs::write(p.join("f"), "one\n").expect("write f");
    fs::write(p.join("d"), "old\n").expect("write d");
    assert_cli_success(&run_libra_command(&["add", "f", "d"], p), "add f d");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );

    // Second commit: modify `f`, add an executable `g`, delete `d`.
    fs::write(p.join("f"), "two\n").expect("modify f");
    fs::write(p.join("g"), "new\n").expect("write g");
    fs::set_permissions(p.join("g"), fs::Permissions::from_mode(0o755)).expect("chmod g");
    fs::remove_file(p.join("d")).expect("rm d");
    assert_cli_success(
        &run_libra_command(&["add", "f", "g", "d"], p),
        "stage changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    let out = run_libra_command(&["show", "--raw", "HEAD"], p);
    assert_cli_success(&out, "show --raw");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let raw: Vec<&str> = stdout.lines().filter(|l| l.starts_with(':')).collect();

    // Modified regular file: both modes 100644, both ids present, status M.
    let modified = raw
        .iter()
        .find(|l| l.ends_with("M\tf"))
        .unwrap_or_else(|| panic!("modified line for f: {stdout}"));
    assert!(
        modified.starts_with(":100644 100644 "),
        "modified f modes: {modified}"
    );

    // Added executable: old side zeroed, new mode 100755, status A.
    let added = raw
        .iter()
        .find(|l| l.ends_with("A\tg"))
        .unwrap_or_else(|| panic!("added line for g: {stdout}"));
    assert!(
        added.starts_with(":000000 100755 0000000 "),
        "added g modes/old-zero: {added}"
    );

    // Deleted file: old mode 100644, new side zeroed, status D.
    let deleted = raw
        .iter()
        .find(|l| l.ends_with("D\td"))
        .unwrap_or_else(|| panic!("deleted line for d: {stdout}"));
    assert!(
        deleted.starts_with(":100644 000000 "),
        "deleted d modes: {deleted}"
    );
    assert!(
        deleted.contains(" 0000000 D\td"),
        "deleted d new-id zeroed: {deleted}"
    );

    // The commit header/message still precede the raw lines (no patch body).
    assert!(
        stdout.contains("commit "),
        "raw still shows the commit header"
    );
    assert!(
        !stdout.contains("diff --git"),
        "--raw replaces the patch: {stdout}"
    );
}

#[test]
fn test_show_literal_pathspecs_global() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "paths", "--no-verify"], p),
        "commit",
    );
    let out = run_libra_command(
        &[
            "--literal-pathspecs",
            "show",
            "--stat",
            "HEAD",
            "--",
            literal_name,
        ],
        p,
    );
    assert_cli_success(&out, "show literal");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(literal_name), "{text}");
    assert!(!text.contains("x.txt"), "{text}");
}

/// FIX-AD-01: `show -- <pathspec>` filters through the shared pathspec engine,
/// so a glob covers `x.txt` as well as the literal glob name (Git parity).
#[test]
fn test_show_pathspec_glob_filters_stat() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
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
        &run_libra_command(&["commit", "-m", "paths", "--no-verify"], p),
        "commit",
    );

    // Glob: the stat covers the literal glob name and `x.txt`, never `notes.md`.
    let glob = run_libra_command(&["show", "--stat", "HEAD", "--", "*.txt"], p);
    assert_cli_success(&glob, "show glob");
    let text = String::from_utf8_lossy(&glob.stdout);
    assert!(text.contains("x.txt"), "x.txt matched by the glob: {text}");
    assert!(
        text.contains(literal_name),
        "{literal_name} matched: {text}"
    );
    assert!(!text.contains("notes.md"), "notes.md excluded: {text}");

    // A spec matching nothing renders no diffstat at all.
    let none = run_libra_command(&["show", "--stat", "HEAD", "--", "nope.rs"], p);
    assert_cli_success(&none, "show non-matching");
    let text = String::from_utf8_lossy(&none.stdout);
    assert!(!text.contains("file changed"), "no diffstat: {text}");
}

/// FIX-AD-01: `show -- <pathspec>` with no revision means `HEAD` limited to the
/// pathspec (Git parity); without `--`, an unresolvable token stays a bad
/// revision.
#[test]
fn test_show_separator_pathspec_implies_head() {
    let literal_name = super::LITERAL_GLOB_NAME;
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("x.txt"), "x\n").unwrap();
    std::fs::write(p.join(literal_name), "star\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["--literal-pathspecs", "add", "x.txt", literal_name], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "paths", "--no-verify"], p),
        "commit",
    );

    // `--` + glob pathspec, no revision: HEAD is implied.
    let out = run_libra_command(&["show", "--stat", "--", "*.txt"], p);
    assert_cli_success(&out, "show -- pathspec");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("x.txt") && text.contains(literal_name),
        "{text}"
    );
    assert!(text.contains("files changed"), "{text}");

    // Without `--`, an unresolvable token stays a bad revision.
    let bad = run_libra_command(&["show", "--stat", "not-a-rev"], p);
    assert_eq!(
        bad.status.code(),
        Some(129),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("bad revision"),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );

    // A trailing `--` carries no pathspec, so HEAD must stay the revision
    // (FIX-AD-01 review P1-2).
    let trailing = run_libra_command(&["show", "--stat", "HEAD", "--"], p);
    assert_cli_success(&trailing, "show HEAD --");
    let text = String::from_utf8_lossy(&trailing.stdout);
    assert!(
        text.contains("files changed"),
        "the full stat must render: {text}"
    );
}

#[test]
fn show_storage_read_error_is_not_bad_revision() {
    let repo = create_committed_repo_via_cli();
    let repo_path = repo.path();
    let pack_dir = repo_path.join(".libra/objects/pack");
    std::fs::create_dir_all(&pack_dir).expect("pack dir");
    std::fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");
    let output = run_libra_command(
        &["show", "0123456789abcdef0123456789abcdef01234567"],
        repo_path,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (_message, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "{stderr}");
    assert!(
        !stderr.contains("bad revision"),
        "a storage read failure must not be a missing revision: {stderr}"
    );
}

/// LG-02 (M-NOTES N1): `show` displays default notes and honors the switches.
#[test]
#[serial(cwd)]
fn test_show_displays_default_notes() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["notes", "add", "-m", "note body"], p),
        "add note",
    );

    let default_show = run_libra_command(&["show", "-s", "HEAD"], p);
    assert_cli_success(&default_show, "show -s");
    let text = String::from_utf8_lossy(&default_show.stdout);
    assert!(text.contains("\nNotes:\n"), "{text:?}");
    assert!(text.contains("    note body"), "{text:?}");

    let hidden = run_libra_command(&["show", "-s", "HEAD", "--no-notes"], p);
    assert_cli_success(&hidden, "show --no-notes");
    assert!(!String::from_utf8_lossy(&hidden.stdout).contains("Notes:"));

    let alias = run_libra_command(&["show", "-s", "HEAD", "--show-notes"], p);
    assert_cli_success(&alias, "show --show-notes");
    assert!(String::from_utf8_lossy(&alias.stdout).contains("Notes:"));
}

/// LG-04 (M-STAT S1): `show --stat` renders the shared diffstat bars/summary.
#[test]
#[serial(cwd)]
fn test_show_stat_matches_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "tracked\nadded line\n").unwrap();
    fs::write(p.join("extra.txt"), "one\ntwo\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt", "extra.txt"], p),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "stat commit", "--no-verify"], p),
        "commit",
    );

    let out = run_libra_command(&["show", "--stat", "HEAD"], p);
    assert_cli_success(&out, "show --stat");
    let text = String::from_utf8_lossy(&out.stdout);
    // Git-style bar lines: ` path | N +++-` (path column padded to widest entry).
    assert!(text.contains("tracked.txt | 1 +"), "{text}");
    assert!(text.contains("extra.txt   | 2 ++"), "{text}");
    assert!(text.contains('+'), "{text}");
    // Shared summary line.
    assert!(
        text.contains("files changed") && text.contains("insertions(+)"),
        "{text}"
    );
    // The old A/M/D status lines must be gone.
    assert!(!text.contains("A  extra.txt"), "{text}");
}

/// LG-04 (M-STAT S2): `show --stat` and `log --stat -1` agree on counts.
#[test]
#[serial(cwd)]
fn test_log_and_diff_stat_counts_consistent() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    fs::write(p.join("tracked.txt"), "tracked\none\ntwo\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "counts", "--no-verify"], p),
        "commit",
    );

    let summary_line = |text: &str| -> String {
        text.lines()
            .find(|line| line.contains("file") && line.contains("changed"))
            .unwrap_or("")
            .to_string()
    };
    let show = run_libra_command(&["show", "--stat", "HEAD"], p);
    assert_cli_success(&show, "show --stat");
    let log = run_libra_command(&["log", "--stat", "-1"], p);
    assert_cli_success(&log, "log --stat");
    assert_eq!(
        summary_line(&String::from_utf8_lossy(&show.stdout)),
        summary_line(&String::from_utf8_lossy(&log.stdout)),
        "show/log summary counts must match"
    );
}

/// LG-05 (M-LAYOUT L2): `show` keeps the blank line between the header and the
/// indented message.
#[test]
#[serial(cwd)]
fn test_show_header_blank_line() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["show", "-s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s HEAD");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let date_line = text
        .lines()
        .find(|line| line.starts_with("Date:"))
        .expect("Date header");
    assert!(
        text.contains(&format!("{date_line}\n\n    base")),
        "blank line between header and message: {text:?}"
    );
}

/// LG-06 (M-SHOWTREE T1/T2): `^{tree}`, `<rev>:<dir>`, and bare tree ids use
/// Git's short tree form (name, blank line, entry names, `/` for subtrees).
#[test]
#[serial(cwd)]
fn test_show_tree_objects_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("dir1/sub")).unwrap();
    std::fs::create_dir_all(p.join("dir2")).unwrap();
    std::fs::write(p.join("a.txt"), "a\n").unwrap();
    std::fs::write(p.join("dir1/b.txt"), "b\n").unwrap();
    std::fs::write(p.join("dir1/sub/c.txt"), "c\n").unwrap();
    std::fs::write(p.join("dir2/d.txt"), "d\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add -A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "tree matrix", "--no-verify"], p),
        "commit",
    );

    // T1: `<rev>^{tree}` keeps the user-supplied name and lists only entry
    // names, non-recursively, with a trailing `/` for subtrees.
    let tree = run_libra_command(&["show", "HEAD^{tree}"], p);
    assert_cli_success(&tree, "show HEAD^{tree}");
    let text = String::from_utf8_lossy(&tree.stdout).into_owned();
    assert_eq!(
        text, "tree HEAD^{tree}\n\na.txt\ndir1/\ndir2/\ntracked.txt\n",
        "canonical tree listing"
    );

    // T2: `<rev>:<dir>` renders the subtree, including a trailing slash form.
    for spec in ["HEAD:dir1", "HEAD:dir1/"] {
        let out = run_libra_command(&["show", spec], p);
        assert_cli_success(&out, "show HEAD:dir1");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert_eq!(
            text,
            format!("tree {spec}\n\nb.txt\nsub/\n"),
            "subtree listing for {spec}"
        );
    }

    // T2: a bare tree id renders `tree <oid>` plus entries (no mode columns).
    let oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD^{tree}"], p).stdout)
        .trim()
        .to_string();
    let bare = run_libra_command(&["show", &oid], p);
    assert_cli_success(&bare, "show <tree oid>");
    let text = String::from_utf8_lossy(&bare.stdout).into_owned();
    assert!(text.starts_with(&format!("tree {oid}\n\n")), "{text:?}");
    assert!(text.contains("dir1/\n"), "{text:?}");
    assert!(!text.contains("100644"), "{text:?}");

    // T4 regression: `<rev>:<file>` still prints blob content, not a header.
    let blob = run_libra_command(&["show", "HEAD:dir1/b.txt"], p);
    assert_cli_success(&blob, "show HEAD:dir1/b.txt");
    assert_eq!(String::from_utf8_lossy(&blob.stdout), "b\n");
}

/// LG-06 (M-SHOWTREE T3): upstream `t7007` show-tree ports.
#[test]
#[serial(cwd)]
fn test_t7007_show_tree_ports() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("dir1/sub")).unwrap();
    std::fs::write(p.join("dir1/b.txt"), "b\n").unwrap();
    std::fs::write(p.join("dir1/sub/c.txt"), "c\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add -A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t7007", "--no-verify"], p),
        "commit",
    );

    // t7007:41 — showing a tree prints the header and its entries.
    let shown = run_libra_command(&["show", "HEAD^{tree}"], p);
    assert_cli_success(&shown, "t7007 showing a tree");
    let text = String::from_utf8_lossy(&shown.stdout).into_owned();
    assert!(text.starts_with("tree HEAD^{tree}\n\n"), "{text:?}");
    assert!(text.contains("dir1/\n"), "{text:?}");

    // t7007:51 — two trees in one invocation? Git's `show` takes one object, so
    // the port exercises the same tree through both spellings.
    let via_rev = run_libra_command(&["show", "HEAD:dir1"], p);
    assert_cli_success(&via_rev, "t7007 two trees");
    let via_peel = run_libra_command(&["show", "HEAD^{tree}"], p);
    assert_cli_success(&via_peel, "t7007 two trees peel");
    assert!(
        String::from_utf8_lossy(&via_rev.stdout).contains("b.txt"),
        "subtree entries present"
    );

    // t7007:66 — the default listing is not recursive: `dir1/sub` appears as a
    // directory entry, never as a nested path.
    let not_recursive = run_libra_command(&["show", "HEAD^{tree}"], p);
    assert_cli_success(&not_recursive, "t7007 not recursive");
    let text = String::from_utf8_lossy(&not_recursive.stdout).into_owned();
    assert!(!text.contains("dir1/sub/c.txt"), "{text:?}");
    assert!(!text.contains("c.txt"), "{text:?}");

    // T4 regression: peeling to a commit still renders the commit header.
    let commit = run_libra_command(&["show", "-s", "HEAD^{commit}"], p);
    assert_cli_success(&commit, "show HEAD^{commit}");
    assert!(String::from_utf8_lossy(&commit.stdout).contains("t7007"));
}

/// LG-08 (M-DIRSTAT R5): `show --dirstat` and `log --dirstat` share the diff
/// renderer's output.
#[test]
#[serial(cwd)]
fn test_show_dirstat() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::create_dir_all(p.join("dir1/sub")).unwrap();
    std::fs::create_dir_all(p.join("dir2")).unwrap();
    std::fs::write(p.join("dir1/sub/x"), "a\n").unwrap();
    std::fs::write(p.join("dir2/z"), "a\nb\nc\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    std::fs::write(p.join("dir1/sub/x"), "a\nb\n").unwrap();
    std::fs::write(p.join("dir2/z"), "a\nb\nc\nd\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "-A"], p), "add change");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "change", "--no-verify"], p),
        "commit change",
    );

    let show = run_libra_command(&["show", "--dirstat", "HEAD"], p);
    assert_cli_success(&show, "show --dirstat");
    let text = String::from_utf8_lossy(&show.stdout).into_owned();
    assert!(text.contains("% dir1/sub/"), "{text}");
    assert!(text.contains("% dir2/"), "{text}");

    let log = run_libra_command(&["log", "--dirstat", "-1"], p);
    assert_cli_success(&log, "log --dirstat");
    let text = String::from_utf8_lossy(&log.stdout).into_owned();
    assert!(text.contains("\n\n  50.0% dir1/sub/"), "{text}");
    assert!(text.contains("% dir2/"), "{text}");
}

// ============================================================================
// Issue #1043: I1043-01 (<rev>:./path, <rev>:../path), I1043-02 (quiet format),
//              I1043-03 (:<path> index errors & :./path)
// ============================================================================

/// Helper for I1043-01 AC6–AC8: create a repo whose HEAD commit points to a
/// nonexistent tree OID so any tree lookup fails with an object-load error,
/// proving outside-repository rejection runs before tree loading.
fn setup_issue1043_missing_tree_head_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let raw_commit = concat!(
        "tree 1111111111111111111111111111111111111111\n",
        "author Test User <test@example.com> 1700000000 +0000\n",
        "committer Test User <test@example.com> 1700000000 +0000\n",
        "\n",
        "commit with missing root tree\n",
    );
    let hashed = run_libra_command_with_stdin(
        &[
            "hash-object",
            "-w",
            "--literally",
            "-t",
            "commit",
            "--stdin",
        ],
        p,
        raw_commit,
    );
    assert_cli_success(&hashed, "hash-object --literally missing-tree commit");
    let commit_oid = String::from_utf8_lossy(&hashed.stdout).trim().to_string();
    assert_eq!(commit_oid.len(), 40, "expected SHA-1 oid, got {commit_oid}");

    let sym = run_libra_command(&["symbolic-ref", "HEAD"], p);
    assert_cli_success(&sym, "symbolic-ref HEAD");
    let head_ref = String::from_utf8_lossy(&sym.stdout).trim().to_string();
    let updated = run_libra_command(&["update-ref", &head_ref, &commit_oid], p);
    assert_cli_success(&updated, "update-ref current branch to missing-tree commit");
    repo
}

/// Helper for I1043-03: commit `first.t` with `"committed\n"`, then stage `"staged\n"`.
fn setup_issue1043_staged_first_t_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("first.t"), "committed\n").expect("write committed first.t");
    assert_cli_success(
        &run_libra_command(&["add", "first.t"], p),
        "add committed first.t",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add first.t", "--no-verify"], p),
        "commit first.t",
    );

    fs::write(p.join("first.t"), "staged\n").expect("write staged first.t");
    assert_cli_success(
        &run_libra_command(&["add", "first.t"], p),
        "stage modified first.t",
    );
    repo
}

#[test]
fn show_issue1043_outside_repo_failure() {
    // First verify valid `./` and `../` lookups resolve against cwd cleanly.
    let valid_repo = setup_issue1043_staged_first_t_repo();
    let vp = valid_repo.path();
    let dot = run_libra_command(&["show", "HEAD:./first.t"], vp);
    assert_cli_success(&dot, "show HEAD:./first.t");
    assert_eq!(String::from_utf8_lossy(&dot.stdout), "committed\n");

    let sub = vp.join("sub");
    fs::create_dir_all(&sub).expect("create subdir");
    let dotdot = run_libra_command(&["show", "HEAD:../first.t"], &sub);
    assert_cli_success(&dotdot, "show HEAD:../first.t from subdir");
    assert_eq!(String::from_utf8_lossy(&dotdot.stdout), "committed\n");

    // AC6: On a commit with a missing root tree, outside-repository rejection wins.
    let repo = setup_issue1043_missing_tree_head_repo();
    let out = run_libra_command(&["show", "HEAD:../first.t"], repo.path());
    assert!(!out.status.success(), "expected failure for outside path");
    assert!(
        out.stdout.is_empty(),
        "stdout must stay empty on outside error: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is outside repository"),
        "expected outside-repository diagnostic before tree load, got: {stderr}"
    );
    assert!(
        !stderr.contains("failed to load object"),
        "must reject before loading missing tree, got: {stderr}"
    );
}

#[test]
fn show_issue1043_quiet_outside_repo() {
    let repo = setup_issue1043_missing_tree_head_repo();
    let out = run_libra_command(&["--quiet", "show", "HEAD:../first.t"], repo.path());
    assert!(
        !out.status.success(),
        "expected quiet failure for outside path"
    );
    assert!(
        out.stdout.is_empty(),
        "quiet stdout must stay empty on outside error: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is outside repository"),
        "expected outside-repository diagnostic in quiet mode, got: {stderr}"
    );
    assert!(
        !stderr.contains("failed to load object"),
        "quiet mode must reject before loading missing tree, got: {stderr}"
    );
}

#[test]
fn show_issue1043_json_outside_repo() {
    let repo = setup_issue1043_missing_tree_head_repo();
    let out = run_libra_command(&["--json", "show", "HEAD:../first.t"], repo.path());
    assert!(
        !out.status.success(),
        "expected JSON failure for outside path"
    );
    assert!(
        out.stdout.is_empty(),
        "JSON stdout must stay empty on outside error: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let (_, err) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(err.error_code, "LBR-CLI-003");
    assert!(
        err.message.contains("is outside repository"),
        "expected outside-repository error in JSON envelope, got: {}",
        err.message
    );
}

#[test]
fn show_issue1043_quiet_oneline_one_line() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // AC2: `--quiet show --oneline HEAD` prints exactly one line.
    let oneline = run_libra_command(&["--quiet", "show", "--oneline", "HEAD"], p);
    assert_cli_success(&oneline, "--quiet show --oneline HEAD");
    let stdout = String::from_utf8_lossy(&oneline.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "expected exactly one line for --quiet --oneline, got: {stdout:?}"
    );
    assert!(
        lines[0].ends_with(" base"),
        "expected short hash + subject `base`, got: {:?}",
        lines[0]
    );

    // AC1 parity check: `--quiet show --format=%s HEAD` prints subject only.
    let fmt = run_libra_command(&["--quiet", "show", "--format=%s", "HEAD"], p);
    assert_cli_success(&fmt, "--quiet show --format=%s HEAD");
    assert_eq!(String::from_utf8_lossy(&fmt.stdout), "base\n");
}

#[test]
fn show_issue1043_quiet_pretty_medium_header() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["--quiet", "show", "--pretty=medium", "HEAD"], repo.path());
    assert_cli_success(&out, "--quiet show --pretty=medium HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first_line = stdout.lines().next().unwrap_or("");
    assert!(
        first_line.starts_with("commit "),
        "expected first line to start with `commit `, got: {stdout:?}"
    );
    assert!(
        !stdout.contains("diff --git"),
        "quiet mode must suppress diff even with --pretty=medium: {stdout:?}"
    );
}

#[test]
fn show_issue1043_quiet_config_pretty_empty() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let cfg = run_libra_command(&["config", "set", "format.pretty", "oneline"], p);
    assert_cli_success(&cfg, "config set format.pretty oneline");

    let out = run_libra_command(&["--quiet", "show", "HEAD"], p);
    assert_cli_success(&out, "--quiet show HEAD with format.pretty config");
    assert!(
        out.stdout.is_empty(),
        "format.pretty config must not trigger stdout in --quiet mode: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn show_issue1043_quiet_format_stat_header_only() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["--quiet", "show", "--format=%s", "--stat", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "--quiet show --format=%s --stat HEAD");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "base\n",
        "quiet with explicit format + --stat must print only the format header"
    );
}

#[test]
fn show_issue1043_quiet_format_annotated_tag_empty() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let tagged = run_libra_command(&["tag", "-a", "v1.0", "-m", "annotated release"], p);
    assert_cli_success(&tagged, "create annotated tag v1.0");

    let out = run_libra_command(&["--quiet", "show", "--format=%s", "v1.0"], p);
    assert_cli_success(&out, "--quiet show --format=%s v1.0");
    assert!(
        out.stdout.is_empty(),
        "annotated tag in --quiet mode must produce empty stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn show_issue1043_quiet_format_validates_patch() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Resolve the blob hash of tracked.txt in HEAD via CLI (dual-backend clean, no ChangeDirGuard).
    let blob_out = run_libra_command(&["rev-parse", "HEAD:tracked.txt"], p);
    assert_cli_success(&blob_out, "rev-parse HEAD:tracked.txt");
    let blob_oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    fs::remove_file(loose_object_path(p, &blob_oid))
        .expect("remove committed tracked.txt blob object");

    let out = run_libra_command(&["--quiet", "show", "--format=%s", "HEAD"], p);
    assert!(
        !out.status.success(),
        "--quiet show --format=%s HEAD must fail when HEAD's changed blob is missing"
    );
    assert!(
        out.stdout.is_empty(),
        "stdout must stay empty when validation fails: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn show_issue1043_index_path_staged() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["show", ":first.t"], repo.path());
    assert_cli_success(&out, "show :first.t");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "staged\n");
}

#[test]
fn show_issue1043_index_stage_zero() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["show", ":0:first.t"], repo.path());
    assert_cli_success(&out, "show :0:first.t");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "staged\n");
}

#[test]
fn show_issue1043_index_dot_slash() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["show", ":./first.t"], repo.path());
    assert_cli_success(&out, "show :./first.t");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "staged\n");
}

#[test]
fn show_issue1043_index_missing_message() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["show", ":missing"], repo.path());
    assert!(!out.status.success(), "show :missing must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not in the index"),
        "expected `is not in the index` in stderr, got: {stderr}"
    );
}

#[test]
fn show_issue1043_index_missing_not_bad_revision() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["show", ":missing"], repo.path());
    assert!(!out.status.success(), "show :missing must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("bad revision"),
        "show :missing must not rewrite error to `bad revision`: {stderr}"
    );
}

#[test]
fn show_issue1043_index_missing_quiet() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["--quiet", "show", ":missing"], repo.path());
    assert!(!out.status.success(), "--quiet show :missing must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("is not in the index"),
        "expected `is not in the index` in quiet stderr, got: {stderr}"
    );
}

#[test]
fn show_issue1043_index_missing_json_message() {
    let repo = setup_issue1043_staged_first_t_repo();
    let out = run_libra_command(&["--json", "show", ":missing"], repo.path());
    assert!(!out.status.success(), "--json show :missing must fail");
    let (_, err) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(err.error_code, "LBR-CLI-003");
    assert!(
        err.message.contains("is not in the index"),
        "expected `is not in the index` in JSON error message, got: {}",
        err.message
    );
}

#[test]
fn show_issue1043_index_read_failure_io_code() {
    let repo = setup_issue1043_staged_first_t_repo();
    let p = repo.path();

    // Truncate `.libra/index` to 3 bytes so Index::load fails to read it.
    fs::write(p.join(".libra").join("index"), b"DIR").expect("truncate .libra/index");

    let out = run_libra_command(&["--json", "show", ":first.t"], p);
    assert!(
        !out.status.success(),
        "--json show :first.t must fail on truncated index"
    );
    let (_, err) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(
        err.error_code, "LBR-IO-001",
        "truncated index read failure must map to LBR-IO-001, got: {err:?}"
    );
}

// ============================================================================
// Issue #1055 (I1055-01 & I1055-02): Colons inside `^{/<pattern>}`
// ============================================================================

fn setup_issue1055_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("create issue1055 repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init issue1055 repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Issue1055"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "issue1055@example.invalid"], p),
        "config user.email",
    );

    fs::create_dir_all(p.join("dir")).expect("create dir");
    fs::write(p.join("hello"), "hello\n").expect("write hello");
    fs::write(p.join("dir").join("file"), "nested").expect("write dir/file");
    fs::write(p.join("a}b"), "brace").expect("write a}b");

    assert_cli_success(&run_libra_command(&["add", "."], p), "add fixture files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "testing: just a bunch of junk",
                "--no-verify",
            ],
            p,
        ),
        "commit other",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], p),
        "create branch other",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "unique-head-sample",
                "--no-verify",
            ],
            p,
        ),
        "commit head",
    );
    repo
}

// --- I1055-01 CLI regression tests (shared `split_tree_path_spec` via cat-file & rev-parse) ---

#[test]
fn cat_file_issue1055_colon_path() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let got = run_libra_command(&["cat-file", "-p", "other^{/testing:}:hello"], p);
    assert_cli_success(&got, "cat-file -p other^{/testing:}:hello");
    let want = run_libra_command(&["cat-file", "-p", "HEAD:hello"], p);
    assert_cli_success(&want, "cat-file -p HEAD:hello");
    assert_eq!(got.stdout, want.stdout);
}

#[test]
fn cat_file_issue1055_invalid_regex() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["cat-file", "-t", "HEAD^{/(:}"], repo.path());
    assert!(!out.status.success(), "invalid regex in ^{{/}} must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Not a valid object name"),
        "expected `Not a valid object name` in stderr, got: {stderr}"
    );
}

#[test]
fn rev_parse_issue1055_brace_path() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let got = run_libra_command(&["rev-parse", "HEAD:a}b"], p);
    assert_cli_success(&got, "rev-parse HEAD:a}b");
    let want = run_libra_command(&["hash-object", "a}b"], p);
    assert_cli_success(&want, "hash-object a}b");
    assert_eq!(
        String::from_utf8_lossy(&got.stdout).trim(),
        String::from_utf8_lossy(&want.stdout).trim()
    );
}

#[test]
fn rev_parse_issue1055_missing() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["rev-parse", "HEAD^{/testing:}:missing"], repo.path());
    assert!(!out.status.success(), "missing tree path must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("path 'missing' does not exist in"),
        "expected missing-path diagnostic, got: {stderr}"
    );
}

#[test]
fn rev_parse_issue1055_nomatch() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["rev-parse", "HEAD^{/no-such:}"], repo.path());
    assert!(!out.status.success(), "unmatched message search must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid reference: HEAD^{/no-such:}"),
        "expected `invalid reference: HEAD^{{/no-such:}}`, got: {stderr}"
    );
}

#[test]
fn rev_parse_issue1055_unclosed() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["rev-parse", "HEAD^{/testing:"], repo.path());
    assert!(!out.status.success(), "unclosed ^{{/}} must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("invalid reference: HEAD^{/testing:"),
        "expected `invalid reference: HEAD^{{/testing:`, got: {stderr}"
    );
}

#[test]
fn rev_parse_issue1055_negated() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let got = run_libra_command(&["rev-parse", "HEAD^{/!-testing:}"], p);
    assert_cli_success(&got, "rev-parse HEAD^{/!-testing:}");
    let want = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&want, "rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&got.stdout).trim(),
        String::from_utf8_lossy(&want.stdout).trim()
    );
}

#[test]
fn rev_parse_issue1055_literal_bang() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["rev-parse", "HEAD^{/!!testing:}"], repo.path());
    assert!(
        !out.status.success(),
        "literal `!testing:` must not match any commit"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("not a valid object name"),
        "expected `not a valid object name`, got: {stderr}"
    );
}

// --- I1055-02 show consumer tests (AC1–AC8) ---

#[test]
fn show_issue1055_colon_path() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let got = run_libra_command(&["show", "other^{/testing:}:hello"], p);
    assert_cli_success(&got, "show other^{/testing:}:hello");
    let want = run_libra_command(&["show", "HEAD:hello"], p);
    assert_cli_success(&want, "show HEAD:hello");
    assert_eq!(got.stdout, want.stdout);
}

#[test]
fn show_issue1055_quiet() {
    let repo = setup_issue1055_repo();
    let out = run_libra_command(&["show", "--quiet", "HEAD^{/testing:}:hello"], repo.path());
    assert_cli_success(&out, "show --quiet HEAD^{/testing:}:hello");
}

#[test]
fn show_issue1055_json() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let oid_out = run_libra_command(&["rev-parse", "HEAD:hello"], p);
    assert_cli_success(&oid_out, "rev-parse HEAD:hello");
    let oid = String::from_utf8_lossy(&oid_out.stdout).trim().to_string();

    let out = run_libra_command(&["show", "--json", "HEAD^{/testing:}:hello"], p);
    assert_cli_success(&out, "show --json HEAD^{/testing:}:hello");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&oid),
        "expected full blob OID `{oid}` in JSON stdout:\n{stdout}"
    );
}

#[test]
fn show_issue1055_commit_pretty() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "format.pretty", "oneline"], p),
        "set format.pretty=oneline",
    );
    let other_short_out = run_libra_command(&["rev-parse", "--short", "other"], p);
    assert_cli_success(&other_short_out, "rev-parse --short other");
    let other_short = String::from_utf8_lossy(&other_short_out.stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["show", "HEAD^{/testing:}"], p);
    assert_cli_success(&out, "show HEAD^{/testing:} with format.pretty=oneline");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with(&other_short),
        "expected stdout to start with other short ID `{other_short}`, got:\n{stdout}"
    );
}

#[test]
fn show_issue1055_colon_slash() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let head_oid_out = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&head_oid_out, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head_oid_out.stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["show", "--json", ":/unique-head"], p);
    assert_cli_success(&out, "show --json :/unique-head");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&head_oid),
        "expected HEAD full OID `{head_oid}` in JSON stdout:\n{stdout}"
    );
}

#[test]
fn show_issue1055_flat_match() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    let show_out = run_libra_command(&["show", "HEAD:dir/file"], p);
    assert_cli_success(&show_out, "show HEAD:dir/file");
    let cat_out = run_libra_command(&["cat-file", "-p", "HEAD:dir/file"], p);
    assert_cli_success(&cat_out, "cat-file -p HEAD:dir/file");
    assert_eq!(show_out.stdout, cat_out.stdout);
    assert_eq!(show_out.stdout, b"nested");
}

#[test]
fn show_issue1055_colon_slash_pretty() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "format.pretty", "oneline"], p),
        "set format.pretty=oneline",
    );
    let head_short_out = run_libra_command(&["rev-parse", "--short", "HEAD"], p);
    assert_cli_success(&head_short_out, "rev-parse --short HEAD");
    let head_short = String::from_utf8_lossy(&head_short_out.stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["show", ":/unique-head"], p);
    assert_cli_success(&out, "show :/unique-head with format.pretty=oneline");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with(&head_short),
        "expected stdout to start with HEAD short ID `{head_short}`, got:\n{stdout}"
    );
}

#[test]
fn show_issue1055_index_path_pretty() {
    let repo = setup_issue1055_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "format.pretty", "oneline"], p),
        "set format.pretty=oneline",
    );

    let out = run_libra_command(&["show", ":hello"], p);
    assert_cli_success(&out, "show :hello with format.pretty=oneline");
    assert_eq!(out.stdout, b"hello\n");
}

// ---------------------------------------------------------------------------
// I979-01 (#979): `--pretty=format:` must not append a terminating newline
// ---------------------------------------------------------------------------

fn setup_i979_single_commit_repo(message: &str) -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    super::configure_identity_via_cli(repo.path());
    fs::write(repo.path().join("f"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], repo.path()), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-verify"], repo.path()),
        "commit",
    );
    repo
}

#[test]
fn format_body_without_body_is_zero_bytes() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=format:%b", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=format:%b HEAD");
    assert_eq!(out.stdout, b"", "AC7: %b without body must be 0 bytes");
}

#[test]
fn format_subject_has_no_trailing_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=format:%s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=format:%s HEAD");
    assert_eq!(out.stdout, b"only subject");
}

#[test]
fn tformat_subject_has_one_trailing_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=tformat:%s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=tformat:%s HEAD");
    assert_eq!(out.stdout, b"only subject\n");
}

#[test]
fn format_alias_matches_pretty_format() {
    let repo = setup_i979_single_commit_repo("only subject");
    let via_format = run_libra_command(&["show", "-s", "--format=format:%s", "HEAD"], repo.path());
    let via_pretty = run_libra_command(&["show", "-s", "--pretty=format:%s", "HEAD"], repo.path());
    assert_cli_success(&via_format, "show --format=format:%s");
    assert_cli_success(&via_pretty, "show --pretty=format:%s");
    assert_eq!(via_format.stdout, via_pretty.stdout);
}

#[test]
fn default_output_unchanged_by_terminator_work() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--color=never", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s default");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.starts_with("commit "), "{text}");
    assert!(text.contains("\nAuthor: "), "{text}");
    assert!(text.contains("\nDate:   "), "{text}");
    assert!(text.ends_with("\n\n    only subject\n"), "{text}");
}

#[test]
fn oneline_output_unchanged_by_terminator_work() {
    let repo = setup_i979_single_commit_repo("only subject");
    let short_hash = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "--short", "HEAD"], repo.path()).stdout,
    )
    .trim()
    .to_string();
    let out = run_libra_command(
        &["show", "-s", "--oneline", "--color=never", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&out, "show -s --oneline");
    assert_eq!(
        out.stdout,
        format!("{short_hash} only subject\n").as_bytes()
    );
}

#[test]
fn format_raw_body_single_commit_keeps_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=format:%B", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=format:%B HEAD");
    assert_eq!(out.stdout, b"only subject\n");
}

#[test]
fn bare_template_subject_has_one_trailing_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=%s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=%s HEAD");
    assert_eq!(out.stdout, b"only subject\n");
}

#[test]
fn format_alias_has_no_trailing_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--format=format:%s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --format=format:%s HEAD");
    assert_eq!(out.stdout, b"only subject");
}

#[test]
fn pretty_format_has_no_trailing_newline() {
    let repo = setup_i979_single_commit_repo("only subject");
    let out = run_libra_command(&["show", "-s", "--pretty=format:%s", "HEAD"], repo.path());
    assert_cli_success(&out, "show -s --pretty=format:%s HEAD");
    assert_eq!(out.stdout, b"only subject");
}

// ============================================================================
// LSD-04 (#857 / TC-1302 / t4065#7): `show --patience --anchored=<text>`
// ============================================================================

#[test]
fn show_patience_anchored_matches_git_tc1302() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    // Commit 1 (root): create `f` with a/b/c and `other` with x/y/z.
    fs::write(p.join("f"), "a\nb\nc\n").expect("write f v1");
    fs::write(p.join("other"), "x\ny\nz\n").expect("write other v1");
    assert_cli_success(&run_libra_command(&["add", "f", "other"], p), "add v1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit v1",
    );

    // Commit 2: move `c` before `a/b` (reproducing t/t4065-diff-anchored.sh#7).
    fs::write(p.join("f"), "c\na\nb\n").expect("write f v2");
    fs::write(p.join("other"), "z\nx\ny\n").expect("write other v2");
    assert_cli_success(&run_libra_command(&["add", "f", "other"], p), "add v2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "move c", "--no-verify"], p),
        "commit v2",
    );

    // Plain `show` does NOT anchor on `c`, so `+c` / `-c` is emitted (no `+a`).
    let plain = run_libra_command(&["show", "--format=", "HEAD", "--", "f"], p);
    assert_cli_success(&plain, "plain show");
    let plain_text = String::from_utf8_lossy(&plain.stdout);
    assert!(
        plain_text.contains("\n+c\n") && !plain_text.contains("\n+a\n"),
        "expected plain diff to move c, got:\n{plain_text}"
    );

    // AC1: `show --patience --anchored=c` anchors on `c`, emitting `-a/-b/ c/+a/+b`.
    let anchored = run_libra_command(
        &["show", "--format=", "--patience", "--anchored=c", "HEAD"],
        p,
    );
    assert_cli_success(&anchored, "show --patience --anchored=c");
    let anchored_text = String::from_utf8_lossy(&anchored.stdout);
    assert!(
        anchored_text.contains("\n-a\n-b\n c\n+a\n+b\n"),
        "TC-1302 expected anchored patience diff containing +a, got:\n{anchored_text}"
    );

    // AC2: repeatable `--anchored` anchors both `f` (on `c`) and `other` (on `z`).
    let multi = run_libra_command(
        &[
            "show",
            "--format=",
            "--patience",
            "--anchored=c",
            "--anchored=z",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&multi, "show repeated --anchored");
    let multi_text = String::from_utf8_lossy(&multi.stdout);
    assert!(
        multi_text.contains("\n-a\n-b\n c\n+a\n+b\n"),
        "repeated --anchored should anchor f on c:\n{multi_text}"
    );
    assert!(
        multi_text.contains("\n-x\n-y\n z\n+x\n+y\n"),
        "repeated --anchored should anchor other on z:\n{multi_text}"
    );

    // AC3: pathspec-filtered `show --patience --anchored=c HEAD -- f` filters to `f`
    // while preserving anchored patience hunks.
    let pathspec = run_libra_command(
        &[
            "show",
            "--format=",
            "--patience",
            "--anchored=c",
            "HEAD",
            "--",
            "f",
        ],
        p,
    );
    assert_cli_success(&pathspec, "show --patience --anchored=c HEAD -- f");
    let pathspec_text = String::from_utf8_lossy(&pathspec.stdout);
    assert!(
        pathspec_text.contains("\n-a\n-b\n c\n+a\n+b\n"),
        "pathspec-filtered anchored diff:\n{pathspec_text}"
    );
    assert!(
        !pathspec_text.contains("diff --git a/other b/other"),
        "pathspec filter must exclude other:\n{pathspec_text}"
    );

    // AC3: root commit also succeeds with `--patience --anchored=...`.
    let root = run_libra_command(
        &["show", "--format=", "--patience", "--anchored=c", "HEAD~1"],
        p,
    );
    assert_cli_success(&root, "root commit show --patience --anchored=c");
    let root_text = String::from_utf8_lossy(&root.stdout);
    assert!(
        root_text.contains("\n+a\n+b\n+c\n"),
        "root commit patch:\n{root_text}"
    );
}

// ============================================================================
// LSD-05 (#858 / LS-24 / TC-1304 / t4015#119): `--color-moved` validation &
// inertness under `--word-diff`
// ============================================================================

#[test]
fn color_moved_with_word_diff() {
    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    super::init_repo_via_cli(p);
    super::configure_identity_via_cli(p);

    // Root commit with two files.
    fs::write(
        p.join("moved.txt"),
        "alpha_moved_block_0123456789\nbravo_moved_block_9876543210\nkeepA\nkeepB\nkeepC\n",
    )
    .expect("write moved v1");
    fs::write(p.join("other.txt"), "one\ntwo\n").expect("write other v1");
    assert_cli_success(
        &run_libra_command(&["add", "moved.txt", "other.txt"], p),
        "add v1",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], p),
        "commit v1",
    );

    // Second commit swaps two >=20-alnum moved blocks below `keep*` so every
    // `--color-moved` mode (`default`, `plain`, `blocks`, `zebra`, `dimmed-zebra`)
    // visibly recolors moved lines when `--word-diff` is NOT active.
    fs::write(
        p.join("moved.txt"),
        "keepA\nkeepB\nkeepC\nbravo_moved_block_9876543210\nalpha_moved_block_0123456789\n",
    )
    .expect("write moved v2");
    fs::write(p.join("other.txt"), "two\none\n").expect("write other v2");
    assert_cli_success(
        &run_libra_command(&["add", "moved.txt", "other.txt"], p),
        "add v2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "move lines", "--no-verify"], p),
        "commit v2",
    );

    // AC1: `show --color-moved --word-diff` == `show --word-diff` byte-for-byte
    // across normal, root, pathspec-filtered commits, with and without `--color=always`.
    let cases: &[(&[&str], &[&str], &str)] = &[
        (
            &["show", "--color-moved", "--word-diff", "HEAD"],
            &["show", "--word-diff", "HEAD"],
            "normal without color",
        ),
        (
            &[
                "--color=always",
                "show",
                "--color-moved",
                "--word-diff",
                "HEAD",
            ],
            &["--color=always", "show", "--word-diff", "HEAD"],
            "normal with --color=always",
        ),
        (
            &[
                "--color=always",
                "show",
                "--color-moved=zebra",
                "--word-diff",
                "HEAD~1",
            ],
            &["--color=always", "show", "--word-diff", "HEAD~1"],
            "root commit with --color=always",
        ),
        (
            &[
                "--color=always",
                "show",
                "--color-moved",
                "--word-diff",
                "HEAD",
                "--",
                "moved.txt",
            ],
            &[
                "--color=always",
                "show",
                "--word-diff",
                "HEAD",
                "--",
                "moved.txt",
            ],
            "pathspec-filtered with --color=always",
        ),
        (
            &[
                "--color=always",
                "show",
                "--color-moved",
                "--color-words",
                "HEAD",
                "--",
                "moved.txt",
            ],
            &[
                "--color=always",
                "show",
                "--color-words",
                "HEAD",
                "--",
                "moved.txt",
            ],
            "--color-words with pathspec",
        ),
        (
            &[
                "--color=always",
                "show",
                "--color-moved",
                "--word-diff-regex=\\w+",
                "HEAD",
            ],
            &["--color=always", "show", "--word-diff-regex=\\w+", "HEAD"],
            "--word-diff-regex",
        ),
    ];
    for (with_moved, without_moved, label) in cases {
        let out_with = run_libra_command(with_moved, p);
        let out_without = run_libra_command(without_moved, p);
        assert_cli_success(&out_with, label);
        assert_cli_success(&out_without, label);
        assert_eq!(
            out_with.stdout,
            out_without.stdout,
            "AC1 mismatch for {label}:\nwith:\n{}\nwithout:\n{}",
            String::from_utf8_lossy(&out_with.stdout),
            String::from_utf8_lossy(&out_without.stdout)
        );
    }

    // AC2: invalid `--color-moved` and `--color-moved-ws` fail upfront with LBR-CLI-002.
    for bad_argv in [
        &["show", "--color-moved=bogus", "HEAD"][..],
        &["show", "--color-moved-ws=bogus", "HEAD"][..],
        &["show", "--color-moved=bogus", "--no-patch", "HEAD"][..],
    ] {
        let out = run_libra_command(bad_argv, p);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{bad_argv:?} should exit 129: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{bad_argv:?} must not emit stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002"),
            "{bad_argv:?} must emit LBR-CLI-002: {stderr}"
        );
    }

    // AC3: without `--word-diff`, valid `--color-moved` modes color moved lines,
    // and `--color-moved=no` / `--no-color-moved` (last-one-wins) disable it.
    let plain_colored = run_libra_command(&["--color=always", "show", "--format=", "HEAD"], p);
    assert_cli_success(&plain_colored, "plain colored show");

    for mode in ["default", "plain", "blocks", "zebra", "dimmed-zebra"] {
        let flag = format!("--color-moved={mode}");
        let out = run_libra_command(&["--color=always", "show", "--format=", &flag, "HEAD"], p);
        assert_cli_success(&out, &flag);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("1;36") || text.contains("1;35"),
            "{flag} should color moved lines: {text:?}"
        );
    }

    let disabled_by_flag = run_libra_command(
        &[
            "--color=always",
            "show",
            "--format=",
            "--color-moved",
            "--no-color-moved",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&disabled_by_flag, "--color-moved --no-color-moved");
    assert_eq!(disabled_by_flag.stdout, plain_colored.stdout);

    let disabled_by_no = run_libra_command(
        &[
            "--color=always",
            "show",
            "--format=",
            "--color-moved=no",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&disabled_by_no, "--color-moved=no");
    assert_eq!(disabled_by_no.stdout, plain_colored.stdout);

    let reenabled = run_libra_command(
        &[
            "--color=always",
            "show",
            "--format=",
            "--no-color-moved",
            "--color-moved",
            "HEAD",
        ],
        p,
    );
    assert_cli_success(&reenabled, "--no-color-moved --color-moved");
    let reenabled_text = String::from_utf8_lossy(&reenabled.stdout);
    assert!(
        reenabled_text.contains("1;36") || reenabled_text.contains("1;35"),
        "last-one-wins --no-color-moved --color-moved should color moved lines: {reenabled_text:?}"
    );
}

// ============================================================================
// SAA-07 (#731 / DEFER-SA-15): show format matrix parity on normal & empty commits
// ============================================================================

#[test]
fn show_defer_sa15_format_matrix_matches_git() {
    use std::process::Command;

    let work = tempfile::tempdir().expect("work dir");
    let libra_repo = work.path().join("libra_repo");
    let git_repo = work.path().join("git_repo");
    let home = work.path().join("home");
    fs::create_dir_all(&libra_repo).expect("mkdir libra repo");
    fs::create_dir_all(&git_repo).expect("mkdir git repo");
    fs::create_dir_all(&home).expect("mkdir home");

    let fixed_date = "1700000000 +0000";

    // Build identical histories with a non-empty commit (`main`) and an
    // `--empty=keep` empty cherry-pick commit (`HEAD` on detached `fork^0`).
    super::init_repo_via_cli(&libra_repo);
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "A"], &libra_repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "a@a"], &libra_repo),
        "user.email",
    );
    let libra_commit = |msg: &str| {
        assert_cli_success(
            &super::run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                &libra_repo,
                &[
                    ("GIT_AUTHOR_DATE", fixed_date),
                    ("GIT_COMMITTER_DATE", fixed_date),
                ],
            ),
            msg,
        );
    };
    fs::write(libra_repo.join("a.txt"), "base\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &libra_repo), "add a");
    libra_commit("base");
    fs::write(libra_repo.join("a.txt"), "changed\n").expect("write changed");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], &libra_repo),
        "add changed",
    );
    libra_commit("main change");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "fork", "HEAD~1"], &libra_repo),
        "switch fork",
    );
    fs::write(libra_repo.join("a.txt"), "changed\n").expect("write fork");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt"], &libra_repo),
        "add fork",
    );
    libra_commit("fork change");
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "fork"], &libra_repo),
        "detach fork",
    );
    assert_cli_success(
        &super::run_libra_command_with_env(
            &["cherry-pick", "--empty=keep", "main"],
            &libra_repo,
            &[
                ("GIT_AUTHOR_DATE", fixed_date),
                ("GIT_COMMITTER_DATE", fixed_date),
            ],
        ),
        "libra cherry-pick --empty=keep main",
    );

    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(&git_repo)
            .env("HOME", &home)
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@a")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@a")
            .env("GIT_AUTHOR_DATE", fixed_date)
            .env("GIT_COMMITTER_DATE", fixed_date);
        let out = cmd.output().expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    git(&["init", "-q", "-b", "main", "."]);
    fs::write(git_repo.join("a.txt"), "base\n").expect("write git a");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "base"]);
    fs::write(git_repo.join("a.txt"), "changed\n").expect("write git changed");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "main change"]);
    git(&["checkout", "-q", "-b", "fork", "HEAD~1"]);
    fs::write(git_repo.join("a.txt"), "changed\n").expect("write git fork");
    git(&["add", "a.txt"]);
    git(&["commit", "-q", "-m", "fork change"]);
    git(&["checkout", "-q", "fork^0"]);
    git(&["cherry-pick", "--empty=keep", "main"]);

    let rev_oid = |is_libra: bool, rev: &str| {
        if is_libra {
            let out = run_libra_command(&["rev-parse", rev], &libra_repo);
            assert_cli_success(&out, "libra rev-parse");
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        } else {
            String::from_utf8_lossy(&git(&["rev-parse", rev]).stdout)
                .trim()
                .to_string()
        }
    };
    let libra_main = rev_oid(true, "main");
    let libra_head = rev_oid(true, "HEAD");
    let git_main = rev_oid(false, "main");
    let git_head = rev_oid(false, "HEAD");

    let normalize_oids = |bytes: &[u8], full_main: &str, full_head: &str| {
        String::from_utf8_lossy(bytes)
            .replace(full_main, "<MAIN>")
            .replace(&full_main[..7], "<MAIN7>")
            .replace(full_head, "<HEAD>")
            .replace(&full_head[..7], "<HEAD7>")
    };

    // Byte-for-byte DEFER-SA-15 format matrix across both normal (`main`) and empty (`HEAD`) commits.
    for (rev, label) in [("main", "non-empty"), ("HEAD", "empty")] {
        for show_args in [
            vec!["show", "--no-patch", "--pretty=format:%B", rev],
            vec!["show", "--no-patch", "--pretty=tformat:%B", rev],
            vec!["show", "--no-patch", "--format=%B", rev],
            vec!["show", "--no-patch", "--pretty=medium", rev],
            vec!["show", "--no-patch", "--oneline", rev],
            vec!["show", "--pretty=format:%B", "--stat", rev],
            vec!["show", "--pretty=format:%B", rev],
            vec!["show", "--pretty=tformat:%B", rev],
            vec!["show", "--format=%B", rev],
            vec!["show", "--pretty=format:%s", "--stat", rev],
            vec!["show", "--pretty=format:%s", rev],
            vec!["show", "--pretty=medium", rev],
        ] {
            let mut libra_argv = vec!["--color=never"];
            libra_argv.extend_from_slice(&show_args);
            let l_out = run_libra_command(&libra_argv, &libra_repo);
            assert_cli_success(&l_out, &format!("libra {label} {show_args:?}"));
            let g_out = git(&show_args);
            assert_eq!(
                normalize_oids(&l_out.stdout, &libra_main, &libra_head),
                normalize_oids(&g_out.stdout, &git_main, &git_head),
                "DEFER-SA-15 {label} {show_args:?} must match Git byte-for-byte"
            );
        }
    }

    // Empty commit `--oneline` (no diff block) also matches Git byte-for-byte.
    let l_oneline_empty =
        run_libra_command(&["--color=never", "show", "--oneline", "HEAD"], &libra_repo);
    assert_cli_success(&l_oneline_empty, "libra show --oneline HEAD");
    let g_oneline_empty = git(&["show", "--oneline", "HEAD"]);
    assert_eq!(
        normalize_oids(&l_oneline_empty.stdout, &libra_main, &libra_head),
        normalize_oids(&g_oneline_empty.stdout, &git_main, &git_head),
        "DEFER-SA-15 empty --oneline must match Git byte-for-byte"
    );
}

/// CSN-10 (#783 / `t/t7510-signed-commit.sh#28` `TC-0914`):
/// `gpg.program` via absolute path, `~/fake-gpg`, and `$PATH`-resolved `fake-gpg`
/// creates `sign.file` on `commit -S` and `verify.file` on `show --show-signature`,
/// displays `gpg:` verification lines, honors `--no-show-signature` & `log.showSignature`,
/// populates `--json` signature metadata, and propagates failing `gpg.program` stderr.
#[cfg(unix)]
#[test]
fn show_signature_invokes_gpg_program_and_t7510_tc0914() {
    use std::os::unix::fs::PermissionsExt;

    use super::{
        assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("repo");
    let home = work.path().join("home");
    let path_bin = work.path().join("bin");
    fs::create_dir_all(&repo).expect("mkdir repo");
    fs::create_dir_all(&home).expect("mkdir home");
    fs::create_dir_all(&path_bin).expect("mkdir bin");

    init_repo_via_cli(&repo);
    configure_identity_via_cli(&repo);

    let fake_gpg_script = "\
#!/bin/sh
case \"$*\" in
*--verify*)
    touch verify.file
    echo '[GNUPG:] NEWSIG'
    echo '[GNUPG:] GOODSIG 13B6F51ECDDE430D C O Mitter <committer@example.com>'
    echo '[GNUPG:] VALIDSIG 13B6F51ECDDE430D13B6F51ECDDE430D13B6F51E 2020-01-01 1577836800 0 4 0 1 8 00 13B6F51ECDDE430D13B6F51ECDDE430D13B6F51E'
    echo '[GNUPG:] TRUST_ULTIMATE 0 pgp'
    echo 'gpg: Signature made Thu Jan  1 00:00:00 1970 UTC' >&2
    echo 'gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]' >&2
    exit 0
    ;;
*)
    touch sign.file
    echo '[GNUPG:] SIG_CREATED D 1 2 00 1234567890 13B6F51ECDDE430D' >&2
    echo '-----BEGIN PGP SIGNATURE-----'
    echo ''
    echo 'fake-signature-body'
    echo '-----END PGP SIGNATURE-----'
    exit 0
    ;;
esac
";

    let abs_gpg = work.path().join("abs-fake-gpg");
    let tilde_gpg = home.join("fake-gpg");
    let path_gpg = path_bin.join("fake-gpg");
    for script_path in [&abs_gpg, &tilde_gpg, &path_gpg] {
        fs::write(script_path, fake_gpg_script).expect("write fake-gpg");
        fs::set_permissions(script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod fake-gpg");
    }

    let failing_gpg = work.path().join("failing-gpg");
    fs::write(
        &failing_gpg,
        "#!/bin/sh\necho 'zOMG signing failed!' >&2\nexit 1\n",
    )
    .expect("write failing-gpg");
    fs::set_permissions(&failing_gpg, fs::Permissions::from_mode(0o755))
        .expect("chmod failing-gpg");

    let custom_path = format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", path_bin.display());
    let home_str = home.to_str().expect("utf8 home").to_string();
    let base_env = [("HOME", home_str.as_str()), ("PATH", custom_path.as_str())];

    let abs_gpg_str = abs_gpg.to_str().expect("utf8 abs_gpg").to_string();
    for (label, program_value) in [
        ("absolute path", abs_gpg_str.as_str()),
        ("tilde ~/fake-gpg", "~/fake-gpg"),
        ("PATH-resolved fake-gpg", "fake-gpg"),
    ] {
        let _ = fs::remove_file(repo.join("sign.file"));
        let _ = fs::remove_file(repo.join("verify.file"));
        assert_cli_success(
            &run_libra_command(&["config", "set", "gpg.program", program_value], &repo),
            &format!("set gpg.program ({label})"),
        );

        let commit_out = run_libra_command_with_env(
            &[
                "commit",
                "-S",
                "--allow-empty",
                "--no-verify",
                "-m",
                "signed-commit",
            ],
            &repo,
            &base_env,
        );
        assert_cli_success(&commit_out, &format!("commit -S ({label})"));
        assert!(
            repo.join("sign.file").exists(),
            "{label}: commit -S must invoke gpg.program and create sign.file"
        );

        let show_out =
            run_libra_command_with_env(&["show", "--show-signature", "HEAD"], &repo, &base_env);
        assert_cli_success(&show_out, &format!("show --show-signature ({label})"));
        assert!(
            repo.join("verify.file").exists(),
            "{label}: show --show-signature must invoke gpg.program and create verify.file"
        );
        let stdout = String::from_utf8_lossy(&show_out.stdout);
        assert!(
            stdout.contains("gpg: Signature made Thu Jan  1 00:00:00 1970 UTC")
                && stdout.contains(
                    "gpg: Good signature from \"C O Mitter <committer@example.com>\" [ultimate]"
                ),
            "{label}: show --show-signature must display GPG output, got:\n{stdout}"
        );
    }

    // `--no-show-signature` countermands `--show-signature` and `log.showSignature=true`.
    let _ = fs::remove_file(repo.join("verify.file"));
    let suppressed = run_libra_command_with_env(
        &[
            "-c",
            "log.showSignature=true",
            "show",
            "--show-signature",
            "--no-show-signature",
            "HEAD",
        ],
        &repo,
        &base_env,
    );
    assert_cli_success(&suppressed, "show --no-show-signature");
    assert!(
        !repo.join("verify.file").exists(),
        "--no-show-signature must not invoke gpg.program"
    );
    assert!(
        !String::from_utf8_lossy(&suppressed.stdout).contains("gpg: Good signature"),
        "--no-show-signature must omit signature lines"
    );

    // `log.showSignature=true` enables verification on `show` without flag.
    let via_cfg = run_libra_command_with_env(
        &["-c", "log.showSignature=true", "show", "HEAD"],
        &repo,
        &base_env,
    );
    assert_cli_success(&via_cfg, "show with log.showSignature=true");
    assert!(
        String::from_utf8_lossy(&via_cfg.stdout).contains("gpg: Good signature"),
        "log.showSignature=true must render signature in show"
    );

    // `--oneline` and `--format=%s` with `--show-signature`.
    let oneline = run_libra_command_with_env(
        &[
            "show",
            "--show-signature",
            "--oneline",
            "--no-patch",
            "HEAD",
        ],
        &repo,
        &base_env,
    );
    assert_cli_success(&oneline, "show --show-signature --oneline");
    assert!(
        String::from_utf8_lossy(&oneline.stdout).contains("gpg: Good signature"),
        "show --show-signature --oneline must include signature"
    );

    let custom_fmt = run_libra_command_with_env(
        &[
            "show",
            "--show-signature",
            "--format=%s",
            "--no-patch",
            "HEAD",
        ],
        &repo,
        &base_env,
    );
    assert_cli_success(&custom_fmt, "show --show-signature --format=%s");
    assert!(
        String::from_utf8_lossy(&custom_fmt.stdout).contains("gpg: Good signature"),
        "show --show-signature --format=%s must include signature"
    );

    // `--json` emits structured signature metadata when `--show-signature` is active.
    let json_out = run_libra_command_with_env(
        &["--json", "show", "--show-signature", "HEAD"],
        &repo,
        &base_env,
    );
    assert_cli_success(&json_out, "show --json --show-signature");
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid JSON output");
    assert_eq!(json["data"]["signature"]["status"], "good");
    assert_eq!(
        json["data"]["signature"]["signer"],
        "C O Mitter <committer@example.com>"
    );

    // Invalid `log.showSignature=bogus` fails closed with `LBR-CLI-002`.
    let bad_cfg = run_libra_command_with_env(
        &["-c", "log.showSignature=bogus", "show", "HEAD"],
        &repo,
        &base_env,
    );
    assert!(
        !bad_cfg.status.success(),
        "invalid log.showSignature must fail"
    );
    assert!(
        String::from_utf8_lossy(&bad_cfg.stderr).contains("LBR-CLI-002"),
        "expected LBR-CLI-002 for bad log.showSignature: {}",
        String::from_utf8_lossy(&bad_cfg.stderr)
    );

    // Failing `gpg.program` propagates stderr (`zOMG signing failed!`) and leaves HEAD unchanged.
    let head_before =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
            .trim()
            .to_string();
    let fail_out = run_libra_command_with_env(
        &[
            "-c",
            &format!("gpg.program={}", failing_gpg.display()),
            "commit",
            "-S",
            "--allow-empty",
            "--no-verify",
            "-m",
            "should-fail",
        ],
        &repo,
        &base_env,
    );
    assert!(
        !fail_out.status.success(),
        "failing gpg.program must abort commit"
    );
    assert!(
        String::from_utf8_lossy(&fail_out.stderr).contains("zOMG signing failed!"),
        "failing gpg.program stderr must be propagated, got: {}",
        String::from_utf8_lossy(&fail_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout).trim(),
        head_before,
        "HEAD must be unchanged after failed signing"
    );
}

/// LSD-06 (TC-1332 / TC-1333 / t4030#12,#13): `show --textconv <rev>:<path>`
/// invokes `diff.<driver>.textconv` on blobs, while `show --no-textconv` and
/// plain `show <rev>:<path>` emit the exact raw binary blob bytes verbatim.
#[cfg(unix)]
#[test]
fn show_textconv_and_no_textconv_blob_tc1332_tc1333() {
    use std::os::unix::fs::PermissionsExt;

    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("repo");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Test"], &repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "test@example.com"], &repo),
        "user.email",
    );

    let conv = work.path().join("conv.sh");
    std::fs::write(&conv, "#!/bin/sh\ntr '\\000\\001' '01' < \"$1\"\n").expect("write conv.sh");
    let mut perms = std::fs::metadata(&conv).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&conv, perms).expect("chmod conv.sh");

    let override_conv = work.path().join("override-conv.sh");
    std::fs::write(&override_conv, "#!/bin/sh\necho overridden\n").expect("write override");
    let mut perms2 = std::fs::metadata(&override_conv)
        .expect("meta2")
        .permissions();
    perms2.set_mode(0o755);
    std::fs::set_permissions(&override_conv, perms2).expect("chmod override");

    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "diff.test.textconv",
                conv.to_str().expect("conv path"),
            ],
            &repo,
        ),
        "config diff.test.textconv",
    );

    std::fs::write(
        repo.join(".gitattributes"),
        "file diff=test\nbin2 diff=test\n",
    )
    .expect("write .gitattributes");
    let raw_file: &[u8] = b"\x00\n\x01\n";
    let raw_non_utf8: &[u8] = b"\x80\xff\x00\n";
    std::fs::write(repo.join("file"), raw_file).expect("write file");
    std::fs::write(repo.join("bin2"), raw_non_utf8).expect("write bin2");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "file", "bin2"], &repo),
        "add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );

    // AC1 (TC-1332 / t4030#12): explicit `--textconv` runs textconv on `<rev>:<path>`.
    let tc = run_libra_command(&["show", "--textconv", "HEAD:file"], &repo);
    assert_cli_success(&tc, "show --textconv HEAD:file");
    assert_eq!(tc.stdout, b"0\n1\n");

    // AC2 (TC-1333 / t4030#13): `--no-textconv` emits raw bytes verbatim.
    let no_tc = run_libra_command(&["show", "--no-textconv", "HEAD:file"], &repo);
    assert_cli_success(&no_tc, "show --no-textconv HEAD:file");
    assert_eq!(no_tc.stdout, raw_file);

    // AC2 non-UTF-8 binary blob: raw bytes preserved with zero UTF-8 lossy or summary text.
    let no_tc_bin = run_libra_command(&["show", "--no-textconv", "HEAD:bin2"], &repo);
    assert_cli_success(&no_tc_bin, "show --no-textconv HEAD:bin2");
    assert_eq!(no_tc_bin.stdout, raw_non_utf8);

    // AC3: plain `show HEAD:file` / `show HEAD:bin2` does NOT run textconv and outputs raw bytes.
    let plain = run_libra_command(&["show", "HEAD:file"], &repo);
    assert_cli_success(&plain, "show HEAD:file");
    assert_eq!(plain.stdout, raw_file);
    let plain_bin = run_libra_command(&["show", "HEAD:bin2"], &repo);
    assert_cli_success(&plain_bin, "show HEAD:bin2");
    assert_eq!(plain_bin.stdout, raw_non_utf8);

    // AC4: last-one-wins precedence for `--textconv` / `--no-textconv`.
    let tc_then_no =
        run_libra_command(&["show", "--textconv", "--no-textconv", "HEAD:file"], &repo);
    assert_cli_success(&tc_then_no, "show --textconv --no-textconv HEAD:file");
    assert_eq!(tc_then_no.stdout, raw_file);

    let no_then_tc =
        run_libra_command(&["show", "--no-textconv", "--textconv", "HEAD:file"], &repo);
    assert_cli_success(&no_then_tc, "show --no-textconv --textconv HEAD:file");
    assert_eq!(no_then_tc.stdout, b"0\n1\n");

    // Index blob `:<path>` also supports `--textconv`.
    let idx_tc = run_libra_command(&["show", "--textconv", ":file"], &repo);
    assert_cli_success(&idx_tc, "show --textconv :file");
    assert_eq!(idx_tc.stdout, b"0\n1\n");

    // Cascaded `-c diff.<driver>.textconv=...` override applies to blob `--textconv`.
    let cli_override = run_libra_command(
        &[
            "-c",
            &format!("diff.test.textconv={}", override_conv.display()),
            "show",
            "--textconv",
            "HEAD:file",
        ],
        &repo,
    );
    assert_cli_success(
        &cli_override,
        "-c diff.test.textconv show --textconv HEAD:file",
    );
    assert_eq!(cli_override.stdout, b"overridden\n");

    // Commit patch (`show HEAD`) still enables textconv by default unless `--no-textconv`.
    let commit_default = run_libra_command(&["show", "HEAD", "--", "file"], &repo);
    assert_cli_success(&commit_default, "show HEAD -- file");
    let commit_default_str = String::from_utf8_lossy(&commit_default.stdout);
    assert!(
        commit_default_str.contains("+0\n+1\n"),
        "default commit show should apply textconv: {commit_default_str}"
    );
    let commit_no_tc = run_libra_command(&["show", "--no-textconv", "HEAD", "--", "file"], &repo);
    assert_cli_success(&commit_no_tc, "show --no-textconv HEAD -- file");
    let commit_no_tc_str = String::from_utf8_lossy(&commit_no_tc.stdout);
    assert!(
        commit_no_tc_str.contains("Binary files"),
        "--no-textconv commit show should skip textconv: {commit_no_tc_str}"
    );
}

/// DFP-28 (#913): `libra show` honors per-driver `diff.<driver>.xfuncname` and
/// `diff.<driver>.funcname` (including `-c` overrides) while keeping default
/// `utils::funcname` heuristic when no custom driver matches.
#[test]
fn dfp28_show_custom_driver_xfuncname_and_funcname() {
    let work = tempfile::tempdir().expect("tempdir");
    let repo = work.path();
    assert_cli_success(&run_libra_command(&["init", "."], repo), "init");
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Show Func"], repo),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.email", "show@example.com"], repo),
        "user.email",
    );

    fs::write(repo.join(".gitattributes"), "*.custom diff=mycustom\n")
        .expect("write .gitattributes");
    fs::write(
        repo.join("demo.custom"),
        "top_default\n  == FUNC Main ==\nl1\nl2\nl3\nl4\nl5\n",
    )
    .expect("write base demo.custom");
    fs::write(repo.join("plain.txt"), "DefaultFn\n 1\n 2\n 3\n 4\n 5\n")
        .expect("write base plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", ".gitattributes", "demo.custom", "plain.txt"], repo),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], repo),
        "commit base",
    );

    fs::write(
        repo.join("demo.custom"),
        "top_default\n  == FUNC Main ==\nl1\nl2\nl3\nl4\nl5_mod\n",
    )
    .expect("edit demo.custom");
    fs::write(
        repo.join("plain.txt"),
        "DefaultFn\n 1\n 2\n 3\n 4\n 5_mod\n",
    )
    .expect("edit plain.txt");
    assert_cli_success(
        &run_libra_command(&["add", "demo.custom", "plain.txt"], repo),
        "add edit",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "edit", "--no-verify"], repo),
        "commit edit",
    );

    // 1. `diff.mycustom.xfuncname` in repo config.
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.xfuncname", "^  == .* ==$"],
            repo,
        ),
        "set xfuncname",
    );
    let show_x = run_libra_command(&["show", "HEAD"], repo);
    assert_cli_success(&show_x, "show HEAD with xfuncname");
    let show_x_str = String::from_utf8_lossy(&show_x.stdout);
    assert!(
        show_x_str.contains("@@   == FUNC Main ==\n"),
        "show must emit custom xfuncname header:\n{show_x_str}"
    );
    assert!(
        show_x_str.contains("@@ DefaultFn\n"),
        "show must keep default funcname for plain.txt:\n{show_x_str}"
    );

    // 2. Fallback to `diff.mycustom.funcname`.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.xfuncname"], repo),
        "unset xfuncname",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "set", "diff.mycustom.funcname", "^  == .* ==$"],
            repo,
        ),
        "set funcname",
    );
    let show_f = run_libra_command(&["show", "HEAD"], repo);
    assert_cli_success(&show_f, "show HEAD with funcname");
    assert!(
        String::from_utf8_lossy(&show_f.stdout).contains("@@   == FUNC Main ==\n"),
        "show must honor funcname fallback:\n{}",
        String::from_utf8_lossy(&show_f.stdout)
    );

    // 3. `-c diff.mycustom.xfuncname=...` override.
    assert_cli_success(
        &run_libra_command(&["config", "unset", "diff.mycustom.funcname"], repo),
        "unset funcname",
    );
    let show_cli = run_libra_command(
        &["-c", "diff.mycustom.xfuncname=^  == .* ==$", "show", "HEAD"],
        repo,
    );
    assert_cli_success(&show_cli, "show HEAD with -c xfuncname");
    assert!(
        String::from_utf8_lossy(&show_cli.stdout).contains("@@   == FUNC Main ==\n"),
        "show must honor -c xfuncname:\n{}",
        String::from_utf8_lossy(&show_cli.stdout)
    );
}

#[test]
fn show_full_diff_ignores_pathspec_for_patch() {
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);

    std::fs::write(repo.join("a.txt"), "a1\n").expect("write a1");
    std::fs::write(repo.join("b.txt"), "b1\n").expect("write b1");
    std::fs::write(repo.join("untouched.txt"), "u1\n").expect("write u1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &repo),
        "commit c1",
    );

    std::fs::write(repo.join("a.txt"), "a2\n").expect("write a2");
    std::fs::write(repo.join("b.txt"), "b2\n").expect("write b2");
    assert_cli_success(
        &run_libra_command(&["add", "a.txt", "b.txt"], &repo),
        "add c2",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &repo),
        "commit c2",
    );

    // Without `--full-diff`, pathspec limits patch to `a.txt`.
    let scoped = run_libra_command(&["show", "--format=%s", "HEAD", "--", "a.txt"], &repo);
    assert_cli_success(&scoped, "show scoped");
    let scoped_out = String::from_utf8_lossy(&scoped.stdout);
    assert!(scoped_out.contains("diff --git a/a.txt b/a.txt"));
    assert!(!scoped_out.contains("diff --git a/b.txt b/b.txt"));

    // With `--full-diff`, pathspec matches HEAD and renders ALL changed files.
    let full = run_libra_command(
        &["show", "--full-diff", "--format=%s", "HEAD", "--", "a.txt"],
        &repo,
    );
    assert_cli_success(&full, "show --full-diff matching pathspec");
    let full_out = String::from_utf8_lossy(&full.stdout);
    assert!(
        full_out.contains("diff --git a/a.txt b/a.txt")
            && full_out.contains("diff --git a/b.txt b/b.txt"),
        "--full-diff must include all commit files:\n{full_out}"
    );

    // With `--full-diff` and a non-matching pathspec, show emits nothing.
    let miss = run_libra_command(
        &[
            "show",
            "--full-diff",
            "--format=%s",
            "HEAD",
            "--",
            "untouched.txt",
        ],
        &repo,
    );
    assert_cli_success(&miss, "show --full-diff non-matching pathspec");
    assert!(
        miss.stdout.is_empty(),
        "expected empty output when pathspec does not match commit, got:\n{}",
        String::from_utf8_lossy(&miss.stdout)
    );
}

#[test]
fn show_diff_filter_root_commit_and_hyphen_value() {
    let work = tempfile::tempdir().expect("work dir");
    let repo = work.path().join("r");
    std::fs::create_dir_all(&repo).expect("mkdir repo");
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &repo);
    run_libra_command(&["config", "set", "user.email", "t@t"], &repo);

    std::fs::write(repo.join("a.txt"), "a1\n").expect("write a1");
    std::fs::write(repo.join("b.txt"), "b1\n").expect("write b1");
    assert_cli_success(&run_libra_command(&["add", "."], &repo), "add root");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "root", "--no-verify"], &repo),
        "commit root",
    );
    let root = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo).stdout)
        .trim()
        .to_string();

    // Root commit only adds files (`A`): `--diff-filter=M` exits 0 with empty output.
    let root_m = run_libra_command(&["show", "--diff-filter=M", &root], &repo);
    assert_cli_success(&root_m, "show --diff-filter=M root");
    assert!(
        root_m.stdout.is_empty(),
        "show --diff-filter=M on root must emit empty stdout, got:\n{}",
        String::from_utf8_lossy(&root_m.stdout)
    );

    // Root commit matches `--diff-filter=A`.
    let root_a = run_libra_command(&["show", "--diff-filter=A", &root], &repo);
    assert_cli_success(&root_a, "show --diff-filter=A root");
    let root_a_out = String::from_utf8_lossy(&root_a.stdout);
    assert!(
        root_a_out.contains("root") && root_a_out.contains("a.txt"),
        "show --diff-filter=A on root must show root commit:\n{root_a_out}"
    );

    // Second commit modifies `a.txt` and deletes `b.txt`: per-file filtering
    // applies across `--name-only`, `--name-status`, `--stat`, `--raw`, and `-p`.
    std::fs::write(repo.join("a.txt"), "a2\n").expect("write a2");
    assert_cli_success(&run_libra_command(&["rm", "b.txt"], &repo), "rm b");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "mixed", "--no-verify"], &repo),
        "commit mixed",
    );

    for format_flag in ["--name-only", "--name-status", "--stat", "--raw"] {
        let out = run_libra_command(&["show", "--diff-filter=M", format_flag, "HEAD"], &repo);
        assert_cli_success(&out, &format!("show --diff-filter=M {format_flag}"));
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("a.txt"),
            "{format_flag} missing a.txt:\n{text}"
        );
        assert!(
            !text.contains("b.txt"),
            "{format_flag} leaked deleted b.txt:\n{text}"
        );
    }

    // Invalid `--diff-filter=bogus` and separate-token hyphen value `--diff-filter --format=%s`.
    let bogus = run_libra_command(&["show", "--diff-filter=bogus", "HEAD"], &repo);
    assert_eq!(bogus.status.code(), Some(129));
    let bogus_err = String::from_utf8_lossy(&bogus.stderr);
    assert!(bogus_err.contains("LBR-CLI-002"), "{bogus_err}");
    assert!(
        bogus_err.contains("unknown change class 'o' in --diff-filter=bogus"),
        "expected Git diagnostic, got: {bogus_err}"
    );

    let hyphen = run_libra_command(&["show", "--diff-filter", "--format=%s", "HEAD"], &repo);
    assert_eq!(hyphen.status.code(), Some(129));
    let hyphen_err = String::from_utf8_lossy(&hyphen.stderr);
    assert!(hyphen_err.contains("LBR-CLI-002"), "{hyphen_err}");
    assert!(
        hyphen_err.contains("unknown change class '-' in --diff-filter=--format=%s"),
        "expected Git hyphen diagnostic, got: {hyphen_err}"
    );

    // `--no-color-moved-ws` is accepted with last-one-wins semantics on `show` (LSD-25).
    let no_ws = run_libra_command(
        &[
            "show",
            "--color=always",
            "--color-moved=zebra",
            "--color-moved-ws=ignore-all-space",
            "--no-color-moved-ws",
            "HEAD",
        ],
        &repo,
    );
    assert_cli_success(&no_ws, "show --no-color-moved-ws");
}
