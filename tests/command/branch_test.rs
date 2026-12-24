//! Tests `libra branch` for creation, listing, deletion, renaming,
//! upstream tracking, and `--contains`/`--no-contains` filtering.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Fixture conventions:
//! - CLI cases use `create_committed_repo_via_cli()` and exercise the
//!   binary so we cover error-code/exit-code surfaces (`LBR-CLI-003`,
//!   `LBR-REPO-002`, `LBR-REPO-003`, `LBR-IO-002`).
//! - In-process cases call `setup_with_new_libra_in()` plus an empty
//!   commit chain (`commit::execute` with `allow_empty=true`,
//!   `disable_pre=true`) and assert against `Branch::find_branch` /
//!   `Head::current()`.
//! - The `--contains` test builds a divergent two-branch graph (master:
//!   base/m1/m2, dev: base/d1/d2) and exhaustively exercises filter
//!   semantics. Several Unix-only cases force `permission-denied` writes
//!   on the SQLite file, so they `skip_permission_denied_test_if_root`.

#![cfg(test)]

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{collections::HashSet, fs};

use git_internal::hash::{ObjectHash, get_hash_kind};
use libra::internal::config::ConfigKv;
use serial_test::serial;
use tempfile::tempdir;

use super::*;

/// Scenario: `libra branch <new> <bad-ref>` must reject the invalid start
/// point with exit 129 and a structured `LBR-CLI-003` error. Pins the CLI
/// usage error envelope.
#[test]
fn test_branch_cli_invalid_start_point_returns_cli_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["branch", "new", "badref"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert!(stderr.contains("fatal: not a valid object name: 'badref'"));
    assert!(stderr.contains("Error-Code: LBR-CLI-003"));
}

#[test]
fn column_verbose_conflict() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], repo.path()),
        "branch topic fixture",
    );

    let conflict = run_libra_command(&["branch", "--column", "-v"], repo.path());
    assert_eq!(
        conflict.status.code(),
        Some(128),
        "stderr: {}",
        String::from_utf8_lossy(&conflict.stderr)
    );
    let stderr = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        stderr.contains("options '--column' and '--verbose' cannot be used together"),
        "stderr: {stderr}"
    );
    assert!(
        conflict.stdout.is_empty(),
        "the conflict must be refused before any listing output: {}",
        String::from_utf8_lossy(&conflict.stdout)
    );

    let create_conflict =
        run_libra_command(&["branch", "--column", "-v", "must-not-exist"], repo.path());
    assert_eq!(create_conflict.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&create_conflict.stderr)
            .contains("options '--column' and '--verbose' cannot be used together")
    );
    let created = run_libra_command(
        &["rev-parse", "--verify", "refs/heads/must-not-exist"],
        repo.path(),
    );
    assert!(
        !created.status.success(),
        "the conflict must be refused before branch creation: {}",
        String::from_utf8_lossy(&created.stdout)
    );

    let delete_conflict =
        run_libra_command(&["branch", "--column", "-v", "-d", "topic"], repo.path());
    assert_eq!(delete_conflict.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&delete_conflict.stderr)
            .contains("options '--column' and '--verbose' cannot be used together")
    );
    let still_there =
        run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], repo.path());
    assert_cli_success(&still_there, "rev-parse --verify refs/heads/topic");

    let always = run_libra_command(&["branch", "--column=always", "-v"], repo.path());
    assert_eq!(
        always.status.code(),
        Some(128),
        "stderr: {}",
        String::from_utf8_lossy(&always.stderr)
    );
    assert!(
        String::from_utf8_lossy(&always.stderr)
            .contains("options '--column' and '--verbose' cannot be used together"),
        "stderr: {}",
        String::from_utf8_lossy(&always.stderr)
    );

    assert_cli_success(
        &run_libra_command(&["branch", "--column", "--no-column", "-v"], repo.path()),
        "branch --column --no-column -v",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--column=never", "-v"], repo.path()),
        "branch --column=never -v",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--column"], repo.path()),
        "branch --column",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--column=auto", "-v"], repo.path()),
        "branch --column=auto -v",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-v"], repo.path()),
        "branch -v",
    );
}

/// Scenario: `--json branch <name>` must emit `command="branch"`,
/// `data.action="create"`, `data.name=<name>` and a non-empty
/// `data.commit`. Schema pin for branch-create JSON output.
#[test]
fn test_branch_json_create_output_reports_branch() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "branch", "feature"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "branch");
    assert_eq!(json["data"]["action"], "create");
    assert_eq!(json["data"]["name"], "feature");
    assert!(json["data"]["commit"].as_str().is_some());
}

/// Scenario: human-readable branch creation must print "Created branch
/// 'feature' at <hash>" on stdout. Pins the confirmation message format.
#[test]
fn test_branch_create_outputs_confirmation() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&output, "branch feature");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Created branch 'feature' at "),
        "unexpected stdout: {stdout}"
    );
}

/// Scenario: in a freshly initialised repo with no commits but registered
/// remote refs, `branch -a` must still display the unborn HEAD (`* main`)
/// plus the remote ref. Regression guard against treating "unborn" as
/// "no branches".
#[tokio::test]
#[serial(cwd)]
async fn test_branch_all_shows_unborn_head_even_with_remote_refs() {
    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = ChangeDirGuard::new(repo.path());

    let remote_add = run_libra_command(
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        repo.path(),
    );
    assert_cli_success(&remote_add, "remote add origin");

    Branch::update_branch(
        "refs/remotes/origin/main",
        &ObjectHash::zero_str(get_hash_kind()),
        Some("origin"),
    )
    .await
    .unwrap();

    let output = run_libra_command(&["branch", "-a"], repo.path());
    assert_cli_success(&output, "branch -a on unborn repo with remotes");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("* main"),
        "expected unborn HEAD marker in stdout: {stdout}"
    );
    assert!(
        stdout.contains("origin/main"),
        "expected remote branch in stdout: {stdout}"
    );
}

/// Scenario: when `branch -d` targets a misspelled branch, the structured
/// error must include a "did you mean" suggestion based on existing branch
/// names. Pins the typo-suggestion contract (`LBR-CLI-003`, exit 1).
#[test]
fn test_branch_not_found_suggests_similar_name() {
    let repo = create_committed_repo_via_cli();

    let create = run_libra_command(&["branch", "featur"], repo.path());
    assert_cli_success(&create, "branch featur");

    let output = run_libra_command(&["branch", "-d", "feature"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 1);
    assert!(
        stderr.contains("did you mean 'featur'?"),
        "expected suggestion in stderr, got: {stderr}"
    );
}

/// Scenario: `branch --set-upstream-to` from detached HEAD must fail with
/// `LBR-REPO-003` (exit 128) and the message must mention "HEAD is
/// detached" plus a "checkout a branch first" hint. Pins both the error
/// tag and the user-facing remediation.
#[test]
fn test_branch_set_upstream_detached_head_returns_repo_state_error() {
    let repo = create_committed_repo_via_cli();

    let detach = run_libra_command(&["switch", "--detach", "HEAD"], repo.path());
    assert!(
        detach.status.success(),
        "detach failed: {}",
        String::from_utf8_lossy(&detach.stderr)
    );

    let output = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(stderr.contains("HEAD is detached"));
    assert!(stderr.contains("checkout a branch first"));
}

/// Scenario: `branch --set-upstream-to <remote>/<branch>` must reject a
/// remote name that has no configured `remote.<name>.url`. Previously this
/// silently wrote `branch.main.remote=origin`, leaving JSON consumers with a
/// successful set-upstream output that could not be used by later push/pull
/// flows.
#[test]
fn test_branch_set_upstream_rejects_unknown_remote() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("the requested upstream branch 'origin/main' does not exist"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_branch_unset_upstream_clears_current_branch_tracking() {
    let repo = create_committed_repo_via_cli();
    let remote_add = run_libra_command(
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        repo.path(),
    );
    assert_cli_success(&remote_add, "remote add origin");
    let set = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    assert_cli_success(&set, "branch --set-upstream-to origin/main");

    let unset = run_libra_command(&["branch", "--unset-upstream"], repo.path());
    assert_cli_success(&unset, "branch --unset-upstream");

    let remote = run_libra_command(&["config", "get", "branch.main.remote"], repo.path());
    assert!(
        !remote.status.success(),
        "branch.main.remote should be unset: {}",
        String::from_utf8_lossy(&remote.stdout)
    );
    let merge = run_libra_command(&["config", "get", "branch.main.merge"], repo.path());
    assert!(
        !merge.status.success(),
        "branch.main.merge should be unset: {}",
        String::from_utf8_lossy(&merge.stdout)
    );
}

#[test]
fn test_branch_points_at_filters_exact_tip() {
    let repo = create_committed_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();
    let create = run_libra_command(&["branch", "feature"], repo.path());
    assert_cli_success(&create, "branch feature");

    let output = run_libra_command(&["branch", "--points-at", &head_oid], repo.path());
    assert_cli_success(&output, "branch --points-at HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("main"), "expected main in output: {stdout}");
    assert!(
        stdout.contains("feature"),
        "expected feature in output: {stdout}"
    );
}

#[test]
fn test_branch_ignore_case_sorts_case_insensitively() {
    let repo = create_committed_repo_via_cli();
    let alpha = run_libra_command(&["branch", "alpha"], repo.path());
    assert_cli_success(&alpha, "branch alpha");
    let beta = run_libra_command(&["branch", "Beta"], repo.path());
    assert_cli_success(&beta, "branch Beta");

    let output = run_libra_command(&["branch", "--ignore-case"], repo.path());
    assert_cli_success(&output, "branch --ignore-case");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let alpha_pos = stdout.find("alpha").expect("alpha should be listed");
    let beta_pos = stdout.find("Beta").expect("Beta should be listed");
    assert!(
        alpha_pos < beta_pos,
        "ignore-case sorting should place alpha before Beta: {stdout}"
    );
}

/// Scenario (Unix only): if SQLite write permission is revoked
/// (`chmod 0o444`), the v2 operation boundary must fail closed before
/// attempting the branch config write. The original permission mode is
/// restored before assertions to avoid TempDir teardown failures. Skipped
/// under root because the chmod injection has no effect.
#[cfg(unix)]
#[test]
fn test_branch_set_upstream_surfaces_config_write_failure() {
    if skip_permission_denied_test_if_root("test_branch_set_upstream_surfaces_config_write_failure")
    {
        return;
    }

    let repo = create_committed_repo_via_cli();
    let remote_add = run_libra_command(
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        repo.path(),
    );
    assert_cli_success(&remote_add, "remote add origin");
    let db_path = repo_storage_db_path(&repo.path().join(".libra"));
    let original_mode = fs::metadata(&db_path).unwrap().permissions().mode();

    fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let output = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    fs::set_permissions(&db_path, std::fs::Permissions::from_mode(original_mode)).unwrap();

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        stderr.contains("operation storage failed"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario (Unix only): if the upstream is already configured, a
/// repeat `--set-upstream-to` call must NOT touch the config file. This
/// is verified by making the SQLite file read-only between invocations
/// and confirming the second call still succeeds. Pins the "no redundant
/// write" optimisation. Skipped under root.
#[cfg(unix)]
#[test]
fn test_branch_set_upstream_idempotent_path_skips_redundant_write() {
    if skip_permission_denied_test_if_root(
        "test_branch_set_upstream_idempotent_path_skips_redundant_write",
    ) {
        return;
    }

    let repo = create_committed_repo_via_cli();
    let remote_add = run_libra_command(
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/repo.git",
        ],
        repo.path(),
    );
    assert_cli_success(&remote_add, "remote add origin");

    let first = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    assert_cli_success(&first, "initial set-upstream");

    let db_path = repo_storage_db_path(&repo.path().join(".libra"));
    let original_mode = fs::metadata(&db_path).unwrap().permissions().mode();

    fs::set_permissions(&db_path, std::fs::Permissions::from_mode(0o444)).unwrap();
    let second = run_libra_command(&["branch", "--set-upstream-to", "origin/main"], repo.path());
    fs::set_permissions(&db_path, std::fs::Permissions::from_mode(original_mode)).unwrap();

    assert_cli_success(&second, "idempotent set-upstream");
}

/// Scenario: `branch -D <name>` must print "Deleted branch <name> (was
/// <hash>)" on stdout. Pins the force-delete confirmation message.
#[test]
fn test_branch_force_delete_outputs_confirmation() {
    let repo = create_committed_repo_via_cli();

    let create = run_libra_command(&["branch", "topic"], repo.path());
    assert_cli_success(&create, "branch topic");

    let output = run_libra_command(&["branch", "-D", "topic"], repo.path());
    assert_cli_success(&output, "branch -D topic");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Deleted branch topic (was "),
        "unexpected stdout: {stdout}"
    );
}

/// Scenario: `libra branch --help` must render the `--set-upstream-to` doc
/// in a readable form. Previously the doc comment carried garbled
/// backtick/angle-bracket escaping (`\`branchname\`>\`'s tracking …`)
/// which leaked verbatim into the help text. This guard pins the cleaned
/// wording and prevents the bad pattern from re-appearing.
#[test]
fn test_branch_set_upstream_help_is_readable() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["branch", "--help"], repo.path());
    assert_cli_success(&output, "branch --help");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("`>`'s"),
        "branch --help still contains garbled doc fragment `>`'s — see \
         src/command/branch.rs::set_upstream_to docstring. Got:\n{stdout}"
    );
    assert!(
        stdout.contains("tracking information"),
        "branch --help missing readable --set-upstream-to description. Got:\n{stdout}"
    );
}

/// Scenario: in-process happy path for branch creation:
/// 1. Two empty commits on `main` produce two distinct commit hashes.
/// 2. Creating `first_branch` at the older hash must record that hash.
/// 3. Creating `second_branch` without an explicit start point must
///    inherit the current HEAD hash.
/// Also exercises `--show-current` (output not asserted, just non-panic).
#[tokio::test]
#[serial(cwd)]
async fn test_branch() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    let commit_args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(commit_args).await;
    let first_commit_id = Branch::find_branch_result("main", None)
        .await
        .expect("failed to query main branch")
        .expect("main branch should exist")
        .commit;

    let commit_args = CommitArgs {
        message: Some("second".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(commit_args).await;
    let second_commit_id = Branch::find_branch_result("main", None)
        .await
        .expect("failed to query main branch")
        .expect("main branch should exist")
        .commit;

    {
        // create branch with first commit
        let first_branch_name = "first_branch".to_string();
        let args = BranchArgs {
            subcommand: None,
            format: None,
            no_column: false,
            new_branch: Some(first_branch_name.clone()),
            commit_hash: Some(first_commit_id.to_string()),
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
        };
        execute(args).await;

        // check branch exist
        match Head::current().await {
            Head::Branch(current_branch) => {
                assert_ne!(current_branch, first_branch_name)
            }
            _ => panic!("should be branch"),
        };

        let first_branch = Branch::find_branch_result(&first_branch_name, None)
            .await
            .expect("failed to query first branch")
            .expect("first_branch should exist");
        assert_eq!(first_branch.commit, first_commit_id);
        assert_eq!(first_branch.name, first_branch_name);
    }

    {
        // create second branch with current branch
        let second_branch_name = "second_branch".to_string();
        let args = BranchArgs {
            subcommand: None,
            format: None,
            no_column: false,
            new_branch: Some(second_branch_name.clone()),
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
        };
        execute(args).await;
        let second_branch = Branch::find_branch_result(&second_branch_name, None)
            .await
            .expect("failed to query second branch")
            .expect("second_branch should exist");
        assert_eq!(second_branch.commit, second_commit_id);
        assert_eq!(second_branch.name, second_branch_name);
    }

    // show current branch
    println!("show current branch");
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: None,
        set_upstream_to: None,
        track: None,
        no_track: false,
        unset_upstream: None,
        edit_description: None,
        show_current: true,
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
    };
    execute(args).await;

    // list branches
    println!("list branches");
    // execute(BranchArgs::parse_from([""])).await; // default list
}

/// Scenario: a local branch can be created from `origin/main` (a
/// remote-tracking ref). Verifies the resulting branch points to the
/// same hash that the remote ref recorded.
#[tokio::test]
#[serial(cwd)]
async fn test_create_branch_from_remote() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    let args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;
    let hash = Head::current_commit().await.unwrap();
    Branch::update_branch("main", &hash.to_string(), Some("origin"))
        .await
        .unwrap(); // create remote branch
    assert!(get_target_commit("origin/main").await.is_ok());

    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("test_new".to_string()),
        commit_hash: Some("origin/main".into()),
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
    };
    execute(args).await;

    let branch = Branch::find_branch_result("test_new", None)
        .await
        .expect("failed to query test_new branch")
        .expect("branch create failed found");
    assert_eq!(branch.commit, hash);
}

/// Scenario: branch creation accepts the fully-qualified
/// `refs/remotes/origin/main` form (in addition to the short `origin/main`
/// form covered by the previous test). Confirms ref resolution accepts
/// both spellings.
#[tokio::test]
#[serial(cwd)]
async fn test_create_branch_from_remote_tracking_ref() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    commit::execute(CommitArgs {
        message: Some("first".to_string()),
        allow_empty: true,
        disable_pre: true,
        no_verify: false,
        ..Default::default()
    })
    .await;

    let hash = Head::current_commit().await.unwrap();
    Branch::update_branch(
        "refs/remotes/origin/main",
        &hash.to_string(),
        Some("origin"),
    )
    .await
    .unwrap();

    assert!(get_target_commit("origin/main").await.is_ok());

    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("tracking-copy".to_string()),
        commit_hash: Some("origin/main".into()),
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

    let branch = Branch::find_branch_result("tracking-copy", None)
        .await
        .expect("failed to query tracking-copy branch")
        .expect("branch create from tracking ref failed");
    assert_eq!(branch.commit, hash);
}

/// Scenario: corrupt HEAD storage (the `main` ref points at a
/// non-existent hash) must surface as `LBR-REPO-002` (exit 128) when
/// trying to create a branch off HEAD, with messages "failed to resolve
/// HEAD commit" and "stored branch reference 'main' is corrupt". The
/// inner block uses a guard so the corruption is applied with the test
/// CWD set to the repo before reverting.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_create_without_base_surfaces_corrupt_head_storage() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        Branch::update_branch("main", "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["branch", "feature"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to resolve HEAD commit"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("stored branch reference 'main' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario: same corruption pattern as above, but exercised through
/// `branch -d`. The safe-delete path must also surface `LBR-REPO-002`
/// with the corrupt-HEAD message rather than crash or report a misleading
/// "branch not merged" error.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_delete_safe_surfaces_corrupt_head_storage() {
    let repo = create_committed_repo_via_cli();
    let create = run_libra_command(&["branch", "topic"], repo.path());
    assert_cli_success(&create, "branch topic");

    {
        let _guard = ChangeDirGuard::new(repo.path());
        Branch::update_branch("main", "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["branch", "-d", "topic"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to resolve HEAD commit"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("stored branch reference 'main' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario: same corruption pattern, exercised through
/// `branch --show-current`. The display-only path must NOT silently
/// succeed when HEAD storage is broken; it must surface `LBR-REPO-002`.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_show_current_surfaces_corrupt_head_storage() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        Branch::update_branch("main", "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["branch", "--show-current"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to resolve HEAD commit"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("stored branch reference 'main' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario: a stray branch with an invalid commit hash
/// (`broken-topic`) must trip the listing path with `LBR-REPO-002` and a
/// "stored branch reference 'broken-topic' is corrupt" message. Confirms
/// listing validates every branch row, not only HEAD.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_list_surfaces_corrupt_reference_name() {
    let repo = create_committed_repo_via_cli();
    {
        let _guard = ChangeDirGuard::new(repo.path());
        Branch::update_branch("broken-topic", "not-a-valid-hash", None)
            .await
            .unwrap();
    }

    let output = run_libra_command(&["branch"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("stored branch reference 'broken-topic' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

/// Scenario: branch names rejected by `is_valid_git_branch_name`
/// (e.g. `@{mega}`) must not be created. Asserts both the validator's
/// return value and the post-condition that the branch does not exist.
#[tokio::test]
#[serial(cwd)]
async fn test_invalid_branch_name() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    let args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;

    // Check validation logic directly
    assert!(!libra::command::branch::is_valid_git_branch_name("@{mega}"));

    // Ensure no branch was created
    let branch = Branch::find_branch_result("@{mega}", None)
        .await
        .expect("failed to query @{mega} branch");
    assert!(branch.is_none(), "invalid branch should not be created");
}

/// Scenario: `branch -m old new` renames a non-current branch. Verifies
/// the old name no longer resolves and the new name carries the same
/// commit hash.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_rename() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    // Create initial commit
    let args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;
    let commit_id_1 = Head::current_commit().await.unwrap();

    // Create a test branch
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("old_name".to_string()),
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
    };
    execute(args).await;

    // Verify old branch exists
    let old_branch = Branch::find_branch_result("old_name", None)
        .await
        .expect("failed to query old_name branch");
    assert!(old_branch.is_some(), "old branch should exist");
    assert_eq!(old_branch.unwrap().commit, commit_id_1);

    // Rename branch from old_name to new_name
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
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
        rename: vec!["old_name".to_string(), "new_name".to_string()],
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
    };
    execute(args).await;

    // Verify old branch no longer exists
    let old_branch = Branch::find_branch_result("old_name", None)
        .await
        .expect("failed to query old_name branch");
    assert!(
        old_branch.is_none(),
        "old branch should not exist after rename"
    );

    // Verify new branch exists with same commit
    let new_branch = Branch::find_branch_result("new_name", None)
        .await
        .expect("failed to query new_name branch");
    assert!(new_branch.is_some(), "new branch should exist");
    assert_eq!(new_branch.unwrap().commit, commit_id_1);
}

/// Scenario: renaming the currently checked-out branch must update HEAD
/// to the new name. Uses the single-argument `rename: vec![new]` form
/// which renames *the current* branch. Pins the HEAD-follows-rename
/// invariant.
#[tokio::test]
#[serial(cwd)]
async fn test_rename_current_branch() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    // Create initial commit
    let args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;
    let commit_id = Head::current_commit().await.unwrap();

    // Verify we're on main branch
    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "main"),
        _ => panic!("should be on a branch"),
    }

    // Create and switch to a feature branch
    let feature_branch = "feature".to_string();
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: None,
        create: Some(feature_branch.clone()),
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

    // Verify we're on feature branch
    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, "feature"),
        _ => panic!("should be on feature branch"),
    }

    // Rename current branch (feature) to feature_new using single argument
    let feature_new = "feature_new".to_string();
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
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
        rename: vec![feature_new.clone()],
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
    };
    execute(args).await;

    // Verify HEAD is now on 'feature_new'
    match Head::current().await {
        Head::Branch(name) => assert_eq!(name, feature_new),
        _ => panic!("should be on a branch"),
    }

    // Verify old branch no longer exists
    let old_branch = Branch::find_branch_result(&feature_branch, None)
        .await
        .expect("failed to query feature branch");
    assert!(
        old_branch.is_none(),
        "feature branch should not exist after rename"
    );

    // Verify new branch exists with same commit
    let new_branch = Branch::find_branch_result(&feature_new, None)
        .await
        .expect("failed to query feature_new branch");
    assert!(new_branch.is_some(), "feature_new branch should exist");
    assert_eq!(new_branch.unwrap().commit, commit_id);
}

/// Scenario: renaming `branch1` to `branch2` while `branch2` already
/// exists must fail and leave both branches intact. Pins the
/// "no overwrite without -M" guard.
#[tokio::test]
#[serial(cwd)]
async fn test_rename_to_existing_branch() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    // Create initial commit
    let args = CommitArgs {
        message: Some("first".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;

    // Create two branches
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("branch1".to_string()),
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
    };
    execute(args).await;

    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("branch2".to_string()),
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
    };
    execute(args).await;

    // Try to rename branch1 to branch2 (should fail)
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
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
        rename: vec!["branch1".to_string(), "branch2".to_string()],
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
    };
    execute(args).await;

    // Verify both branches still exist
    assert!(
        Branch::find_branch_result("branch1", None)
            .await
            .expect("failed to query branch1")
            .is_some()
    );
    assert!(
        Branch::find_branch_result("branch2", None)
            .await
            .expect("failed to query branch2")
            .is_some()
    );
}

/// Scenario: `branch -a` must list both local and remote branches
/// without crashing. The output is not directly captured (it just goes
/// to stdout); the assertion is that both local (`feature_branch`) and
/// remote (`origin/remote_branch`) refs resolve through `Branch::find_branch`.
#[tokio::test]
#[serial(cwd)]
async fn test_list_all_branches() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    // Create initial commit
    let args = CommitArgs {
        message: Some("initial commit".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(args).await;

    // Create local branch
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("feature_branch".to_string()),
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
    };
    execute(args).await;

    ConfigKv::set("remote.origin.url", "https://example.com/repo.git", false)
        .await
        .unwrap();

    // Create remote branch
    let hash = Head::current_commit().await.unwrap();
    Branch::update_branch("remote_branch", &hash.to_string(), Some("origin"))
        .await
        .unwrap();

    // Test -a parameter - just call execute, don't try to capture output
    let args = BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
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
        all: true,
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
    };
    execute(args).await; // This will print to stdout, which is fine for tests

    // Verify branches exist
    assert!(
        Branch::find_branch_result("main", None)
            .await
            .expect("failed to query main branch")
            .is_some()
    );
    assert!(
        Branch::find_branch_result("feature_branch", None)
            .await
            .expect("failed to query feature_branch")
            .is_some()
    );
    assert!(
        Branch::find_branch_result("remote_branch", Some("origin"))
            .await
            .expect("failed to query remote_branch")
            .is_some()
    );
}

/// Scenario: `branch -d <name>` must refuse to delete an unmerged branch
/// and succeed once the branch has been merged into the current head.
/// Uses a fast-forward "merge" by directly updating `main` to the
/// feature branch's commit. Pins the safe-delete merge gate.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_delete_safe() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Create first commit on master
    let commit_args = CommitArgs {
        message: Some("initial commit".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(commit_args).await;

    // Create a feature branch
    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("feature".to_string()),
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

    // Switch to feature branch and make a commit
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

    let commit_args = CommitArgs {
        message: Some("feature work".to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };
    commit::execute(commit_args).await;

    // Switch back to master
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

    // Try to delete feature branch with -d (should fail - not merged)
    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: Some("feature".to_string()),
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

    // Feature branch should still exist
    assert!(
        Branch::find_branch_result("feature", None)
            .await
            .expect("failed to query feature branch")
            .is_some()
    );

    // Now merge feature into master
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

    // Fast-forward merge (just update master to feature's commit)
    let feature_commit = Branch::find_branch_result("feature", None)
        .await
        .expect("failed to query feature branch")
        .expect("feature branch should exist")
        .commit;
    Branch::update_branch("main", &feature_commit.to_string(), None)
        .await
        .unwrap();

    // Now try -d again (should succeed - fully merged)
    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: None,
        commit_hash: None,
        list: false,
        delete: None,
        delete_safe: Some("feature".to_string()),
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

    // Feature branch should be deleted
    assert!(
        Branch::find_branch_result("feature", None)
            .await
            .expect("failed to query feature branch")
            .is_none()
    );
}

/// Scenario: comprehensive coverage of `--contains` and `--no-contains`
/// filter semantics over a divergent branch topology:
///
/// ```text
///   master:  base ← m1 ← m2
///             ↖
///   dev:        d1 ← d2
/// ```
///
/// Where:
/// - `base`: common ancestor, reachable from both branches
/// - `m1`, `m2`: commits unique to master
/// - `d1`, `d2`: commits unique to dev (d1 branches from base, d2 extends d1)
///
/// Tests cover:
/// 1. Single filters (`--contains` or `--no-contains` alone)
/// 2. Combined filters (`--contains` AND `--no-contains`)
/// 3. Multiple values (OR semantics for `--contains`, AND for `--no-contains`)
/// 4. Chain dependency edge cases (e.g. `--contains d1 --no-contains d2`
///    is empty because d2 contains d1).
///
/// The `libra/intent` agent branch is filtered out before assertions to
/// keep the expected sets clean.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_contains_commit_filter() {
    let temp_path = tempdir().unwrap();
    test::setup_with_new_libra_in(temp_path.path()).await;
    let _guard = ChangeDirGuard::new(temp_path.path());
    test::init_debug_logger();

    let main_branch = match Head::current().await {
        Head::Branch(name) => name,
        _ => panic!("expected to start on a branch"),
    };

    let make_commit = |msg: &str| CommitArgs {
        message: Some(msg.to_string()),
        file: None,
        allow_empty: true,
        conventional: false,
        amend: false,
        no_edit: false,
        signoff: false,
        disable_pre: true,
        all: false,
        no_verify: false,
        author: None,
        ..Default::default()
    };

    // ================================================================
    //  Build commit graph: divergent branches with shared ancestor
    // ================================================================

    // Common ancestor
    commit::execute(make_commit("base")).await;
    let base = Head::current_commit().await.unwrap().to_string();

    // Create dev branch and add two commits
    execute(BranchArgs {
        subcommand: None,
        format: None,
        no_column: false,
        new_branch: Some("dev".to_string()),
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

    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some("dev".to_string()),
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

    commit::execute(make_commit("d1")).await;
    let d1 = Head::current_commit().await.unwrap().to_string();

    commit::execute(make_commit("d2")).await;
    let d2 = Head::current_commit().await.unwrap().to_string();

    // Return to main branch and add two commits
    switch::execute(SwitchArgs {
        no_progress: false,
        branch: Some(main_branch.clone()),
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

    commit::execute(make_commit("m1")).await;
    let m1 = Head::current_commit().await.unwrap().to_string();

    commit::execute(make_commit("m2")).await;
    let m2 = Head::current_commit().await.unwrap().to_string();

    // -- Helper: resolve commits from `&[String]` to `HashSet<ObjectHash>`
    let resolve_commits = async |commits: &[String]| {
        let mut set = HashSet::new();
        for commit in commits {
            let target_commit = match get_target_commit(commit).await {
                Ok(commit) => commit,
                Err(e) => panic!("fatal: {e}"),
            };
            set.insert(target_commit);
        }
        set
    };

    // -- Helper: filter and return sorted branch names --
    let run_filter = |contains: &[&str], no_contains: &[&str]| {
        let contains: Vec<String> = contains.iter().map(|s| s.to_string()).collect();
        let no_contains: Vec<String> = no_contains.iter().map(|s| s.to_string()).collect();
        async move {
            let mut branches = Branch::list_branches_result(None)
                .await
                .expect("failed to list branches");
            branches.retain(|b| b.name != "libra/intent");
            filter_branches(
                &mut branches,
                &resolve_commits(&contains).await,
                &resolve_commits(&no_contains).await,
            )
            .unwrap();
            let mut names: Vec<String> = branches.into_iter().map(|b| b.name).collect();
            names.sort();
            names
        }
    };

    let sorted = |names: &[&str]| -> Vec<String> {
        let mut v: Vec<String> = names.iter().map(|s| s.to_string()).collect();
        v.sort();
        v
    };

    // ================================================================
    //  Test single `--contains` filter
    // ================================================================

    // Common ancestor is in both branches
    assert_eq!(
        run_filter(&[&base], &[]).await,
        sorted(&[&main_branch, "dev"]),
        "`--contains base` should match both branches"
    );

    // Branch-specific commits
    assert_eq!(
        run_filter(&[&d1], &[]).await,
        sorted(&["dev"]),
        "`--contains d1` should match only dev"
    );

    assert_eq!(
        run_filter(&[&d2], &[]).await,
        sorted(&["dev"]),
        "`--contains d2` (tip of dev) should match only dev"
    );

    assert_eq!(
        run_filter(&[&m1], &[]).await,
        sorted(&[&main_branch]),
        "`--contains m1` should match only master"
    );

    assert_eq!(
        run_filter(&[&m2], &[]).await,
        sorted(&[&main_branch]),
        "`--contains m2` (tip of master) should match only master"
    );

    // ================================================================
    //  Test single `--no-contains` filter
    // ================================================================

    // Excluding common ancestor filters out everything
    assert_eq!(
        run_filter(&[], &[&base]).await,
        sorted(&[]),
        "`--no-contains base` should match nothing"
    );

    // Excluding branch-specific commits
    assert_eq!(
        run_filter(&[], &[&d1]).await,
        sorted(&[&main_branch]),
        "`--no-contains d1` should match only master"
    );

    assert_eq!(
        run_filter(&[], &[&m1]).await,
        sorted(&["dev"]),
        "`--no-contains m1` should match only dev"
    );

    // ================================================================
    //  Test multiple `--contains` (OR semantics)
    // ================================================================

    // Any branch containing d1 OR m1
    assert_eq!(
        run_filter(&[&d1, &m1], &[]).await,
        sorted(&[&main_branch, "dev"]),
        "`--contains d1 --contains m1` should match both (OR)"
    );

    // Any branch containing d2 OR m2 (both tips)
    assert_eq!(
        run_filter(&[&d2, &m2], &[]).await,
        sorted(&[&main_branch, "dev"]),
        "`--contains d2 --contains m2` should match both (OR)"
    );

    // ================================================================
    //  Test multiple `--no-contains` (AND semantics)
    // ================================================================

    // Branches excluding both d1 AND m1 → none (each branch has one)
    assert_eq!(
        run_filter(&[], &[&d1, &m1]).await,
        sorted(&[]),
        "`--no-contains d1 --no-contains m1` should match nothing (each branch has one)"
    );

    // ================================================================
    //  Test combined `--contains` and `--no-contains`
    // ================================================================

    // Branches with base but not m1 → dev
    assert_eq!(
        run_filter(&[&base], &[&m1]).await,
        sorted(&["dev"]),
        "`--contains base --no-contains m1` should match dev"
    );

    // Branches with base but not d1 → master
    assert_eq!(
        run_filter(&[&base], &[&d1]).await,
        sorted(&[&main_branch]),
        "`--contains base --no-contains d1` should match master"
    );

    // Branches with base but not m2 → dev
    assert_eq!(
        run_filter(&[&base], &[&m2]).await,
        sorted(&["dev"]),
        "`--contains base --no-contains m2` should match dev"
    );

    // Branches with d1 OR m1, but not d2 → only master (dev is excluded by d2)
    assert_eq!(
        run_filter(&[&d1, &m1], &[&d2]).await,
        sorted(&[&main_branch]),
        "`--contains d1 --contains m1 --no-contains d2` should match master"
    );

    // Branches with d1 OR m1, but not m2 → only dev (master is excluded by m2)
    assert_eq!(
        run_filter(&[&d1, &m1], &[&m2]).await,
        sorted(&["dev"]),
        "`--contains d1 --contains m1 --no-contains m2` should match dev"
    );

    // ================================================================
    //  Test edge cases
    // ================================================================

    // Chain dependency: d2 contains d1, so `--contains d1 --no-contains d2` → empty
    assert_eq!(
        run_filter(&[&d1], &[&d2]).await,
        sorted(&[]),
        "`--contains d1 --no-contains d2` should match nothing (d2 contains d1)"
    );

    // Similarly for master chain
    assert_eq!(
        run_filter(&[&m1], &[&m2]).await,
        sorted(&[]),
        "`--contains m1 --no-contains m2` should match nothing (m2 contains m1)"
    );

    // Branches with base but excluding both tips → none
    assert_eq!(
        run_filter(&[&base], &[&d2, &m2]).await,
        sorted(&[]),
        "`--contains base --no-contains d2 --no-contains m2` should match nothing"
    );
}

/// Scenario: `filter_branches` must propagate (not swallow) errors when
/// a branch row points at a non-existent commit hash. The BFS inside
/// `commit_contains` should fail to load the bogus commit, and the
/// outer call must surface that error with a "failed to load commit"
/// message. Regression guard for silent-skip bugs.
#[test]
#[serial(cwd)]
fn test_filter_branches_propagates_error_for_corrupt_commit() {
    use std::str::FromStr;

    use git_internal::hash::ObjectHash;
    use libra::internal::branch::Branch;

    let temp_path = tempdir().unwrap();
    init_repo_via_cli(temp_path.path());
    let _guard = ChangeDirGuard::new(temp_path.path());

    // Fabricate a branch whose commit hash does not exist in any storage.
    let bogus_hash =
        ObjectHash::from_str("0000000000000000000000000000000000000000000000000000000000000000")
            .expect("valid hex");
    let corrupt_branch = Branch {
        name: "corrupt".into(),
        commit: bogus_hash,
        remote: None,
    };

    // `contains_set` with a real-looking hash forces BFS traversal.
    let mut branches = vec![corrupt_branch];
    let mut contains = HashSet::new();
    contains.insert(
        ObjectHash::from_str("1111111111111111111111111111111111111111111111111111111111111111")
            .expect("valid hex"),
    );
    let no_contains = HashSet::new();

    let result = filter_branches(&mut branches, &contains, &no_contains);
    assert!(
        result.is_err(),
        "filter_branches should propagate error for corrupt commit, got Ok"
    );
    let err = result.unwrap_err();
    assert!(
        err.message().contains("failed to load commit"),
        "error should mention failed commit load, got: {}",
        err.message()
    );
}

#[test]
fn branch_merged_and_no_merged_filters() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `old` stays at the base commit; once `main` advances, `old` is merged into it.
    assert_cli_success(&run_libra_command(&["branch", "old"], p), "branch old");
    std::fs::write(p.join("m.txt"), "m\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "m.txt"], p), "add m");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2 on main",
    );

    // `side` diverges with its own commit, so it is NOT merged into main.
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    std::fs::write(p.join("s.txt"), "s\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "s.txt"], p), "add s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], p),
        "commit c3 on side",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");

    // --merged main: main + old (reachable from main), NOT side.
    let merged = run_libra_command(&["branch", "--merged", "main"], p);
    assert_cli_success(&merged, "branch --merged main");
    let m = String::from_utf8_lossy(&merged.stdout).into_owned();
    assert!(
        m.contains("old") && m.contains("main"),
        "merged has old+main: {m:?}"
    );
    assert!(
        !m.contains("side"),
        "side must not be merged into main: {m:?}"
    );

    // --no-merged main: side, NOT old/main.
    let no_merged = run_libra_command(&["branch", "--no-merged", "main"], p);
    assert_cli_success(&no_merged, "branch --no-merged main");
    let n = String::from_utf8_lossy(&no_merged.stdout).into_owned();
    assert!(n.contains("side"), "side is not merged into main: {n:?}");
    assert!(!n.contains("old"), "old IS merged into main: {n:?}");
}

#[test]
fn branch_sort_orders_list_by_key() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for b in ["zeta", "alpha", "v1.9", "v1.10"] {
        assert_cli_success(&run_libra_command(&["branch", b], p), b);
    }
    let names = |out: &std::process::Output| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim_start_matches("* ").trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    };

    // refname: lexicographic ascending.
    let asc = run_libra_command(&["branch", "--sort", "refname"], p);
    assert_cli_success(&asc, "branch --sort refname");
    let a = names(&asc);
    let mut sorted_a = a.clone();
    sorted_a.sort();
    assert_eq!(a, sorted_a, "ascending refname order: {a:?}");

    // -refname reverses.
    let desc = run_libra_command(&["branch", "--sort=-refname"], p);
    assert_cli_success(&desc, "branch --sort=-refname");
    let d = names(&desc);
    let mut rd = d.clone();
    rd.sort();
    rd.reverse();
    assert_eq!(d, rd, "descending refname order: {d:?}");

    // version:refname is numeric-aware: v1.9 sorts before v1.10.
    let ver = run_libra_command(&["branch", "--sort", "version:refname"], p);
    assert_cli_success(&ver, "branch --sort version:refname");
    let v = names(&ver);
    let p9 = v.iter().position(|x| x == "v1.9");
    let p10 = v.iter().position(|x| x == "v1.10");
    assert!(
        p9 < p10,
        "v1.9 must sort before v1.10 (numeric-aware): {v:?}"
    );

    // Unknown key is a usage error.
    assert!(
        !run_libra_command(&["branch", "--sort", "bogus"], p)
            .status
            .success(),
        "unknown sort key must be rejected"
    );
}

#[test]
fn branch_copy_duplicates_branch_with_config() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "feat"], p), "branch feat");
    // Give `feat` an upstream config so the copy can carry it over.
    assert_cli_success(
        &run_libra_command(&["config", "branch.feat.remote", "origin"], p),
        "config remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.feat.merge", "refs/heads/main"], p),
        "config merge",
    );

    // -c copies feat -> feat2, keeping feat.
    assert_cli_success(
        &run_libra_command(&["branch", "-c", "feat", "feat2"], p),
        "branch -c",
    );
    let list = run_libra_command(&["branch"], p);
    let names = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(names.contains("feat2"), "copy must exist: {names:?}");
    assert!(names.contains("feat"), "source must remain: {names:?}");

    // The upstream config is copied to feat2.
    let cfg = run_libra_command(&["config", "get", "branch.feat2.remote"], p);
    assert_cli_success(&cfg, "config get feat2.remote");
    assert!(
        String::from_utf8_lossy(&cfg.stdout).contains("origin"),
        "copied branch must inherit the upstream config"
    );

    // Copying onto an existing branch without -C is an error.
    let dup = run_libra_command(&["branch", "-c", "feat", "feat2"], p);
    assert!(
        !dup.status.success(),
        "-c onto an existing branch must fail"
    );

    // -C overwrites the existing destination.
    assert_cli_success(
        &run_libra_command(&["branch", "-C", "main", "feat2"], p),
        "branch -C overwrites",
    );

    // Even -C refuses to overwrite the checked-out branch (HEAD is on main).
    let onto_current = run_libra_command(&["branch", "-C", "feat", "main"], p);
    assert!(
        !onto_current.status.success(),
        "-C onto the current branch must be rejected"
    );
}

#[test]
fn branch_column_lays_out_in_columns() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for b in ["aa", "bb", "cc", "dd", "ee"] {
        assert_cli_success(&run_libra_command(&["branch", b], p), "branch");
    }

    // --column packs multiple branches per line; the plain listing is one per line.
    let col = run_libra_command(&["branch", "--column"], p);
    assert_cli_success(&col, "branch --column");
    let col_out = String::from_utf8_lossy(&col.stdout);
    let col_lines = col_out.lines().filter(|l| !l.trim().is_empty()).count();

    let plain = run_libra_command(&["branch"], p);
    assert_cli_success(&plain, "branch");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    let plain_lines = plain_out.lines().filter(|l| !l.trim().is_empty()).count();

    assert!(
        plain_lines >= 6,
        "plain list is one branch per line: {plain_out:?}"
    );
    assert!(
        col_lines < plain_lines,
        "columns are more compact ({col_lines} < {plain_lines}): {col_out:?}"
    );
    // All branches are still present in the columnar output.
    for b in ["main", "aa", "bb", "cc", "dd", "ee"] {
        assert!(
            col_out.contains(b),
            "column output contains {b}: {col_out:?}"
        );
    }
}

#[test]
fn branch_verbose_shows_sha_and_subject() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature branch",
    );

    // Plain listing is name-only.
    let plain = run_libra_command(&["branch"], p);
    assert_cli_success(&plain, "branch");
    let plain_out = String::from_utf8_lossy(&plain.stdout);

    // `-v` appends the short sha and the commit subject to each branch line.
    let verbose = run_libra_command(&["branch", "-v"], p);
    assert_cli_success(&verbose, "branch -v");
    let v_out = String::from_utf8_lossy(&verbose.stdout);

    // The current-branch line under -v carries more than just the name.
    let plain_main = plain_out
        .lines()
        .find(|l| l.contains("* "))
        .expect("current branch line");
    let v_main = v_out
        .lines()
        .find(|l| l.contains("* "))
        .expect("current branch line (-v)");
    assert!(
        v_main.len() > plain_main.len(),
        "-v line is longer than the plain line: plain={plain_main:?} verbose={v_main:?}"
    );
    // Every branch line under -v has at least 3 whitespace-separated fields
    // (marker+name, sha, subject...).
    for line in v_out.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            line.split_whitespace().count() >= 3,
            "verbose line has sha + subject: {line:?}"
        );
    }
}

#[test]
fn branch_vv_shows_upstream_segment() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "create feature",
    );

    // Configure an upstream for `feature`.
    assert_cli_success(
        &run_libra_command(&["config", "branch.feature.remote", "origin"], p),
        "set remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.feature.merge", "refs/heads/feature"], p),
        "set merge",
    );

    // `-vv` shows the upstream tracking segment for `feature`; the remote-tracking
    // ref is not fetched, so the ahead/behind counts are omitted.
    let vv = run_libra_command(&["branch", "-vv"], p);
    assert_cli_success(&vv, "branch -vv");
    let vv_out = String::from_utf8_lossy(&vv.stdout);
    let feature_line = vv_out
        .lines()
        .find(|l| l.contains("feature"))
        .expect("feature line");
    assert!(
        feature_line.contains("[origin/feature]"),
        "-vv shows the upstream segment: {feature_line:?}"
    );

    // `-v` does NOT show the upstream segment (only the sha + subject).
    let v = run_libra_command(&["branch", "-v"], p);
    assert_cli_success(&v, "branch -v");
    assert!(
        !String::from_utf8_lossy(&v.stdout).contains("[origin/feature]"),
        "-v omits the upstream segment"
    );
}

#[test]
fn branch_no_column_countermands_column() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    run_libra_command(&["branch", "aaaaa"], p);
    run_libra_command(&["branch", "bbbbb"], p);

    // `--no-column` alone lists one branch per line (the default).
    let plain = run_libra_command(&["branch", "--no-column"], p);
    assert!(
        plain.status.success(),
        "branch --no-column: {}",
        String::from_utf8_lossy(&plain.stderr)
    );

    // `--column=always --no-column` (last wins) countermands `--column`, so the
    // listing is one-per-line, NOT columnar (no two names share a line).
    let out = run_libra_command(&["branch", "--column=always", "--no-column"], p);
    assert!(out.status.success(), "branch --column=always --no-column");
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        !listed
            .lines()
            .any(|l| l.contains("aaaaa") && l.contains("bbbbb")),
        "--no-column countermands --column (one per line): {listed}"
    );
}

/// End-to-end `branch --edit-description`: an explicitly configured (scripted)
/// editor sets `branch.<name>.description`, and a comment-only buffer unsets it.
/// Uses GIT_EDITOR so no TTY is needed (the editor runs regardless of TTY when
/// explicitly configured).
#[cfg(unix)]
#[test]
fn branch_edit_description_sets_then_unsets_via_editor() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Resolve the current branch name to query its description config key.
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&cur, "branch --show-current");
    let branch = String::from_utf8_lossy(&cur.stdout).trim().to_string();
    assert!(!branch.is_empty(), "expected a current branch name");
    let key = format!("branch.{branch}.description");

    let write_editor = |name: &str, body: &str| -> String {
        let path = p.join(name);
        fs::write(&path, format!("#!/bin/sh\nprintf '%s' '{body}' > \"$1\"\n")).unwrap();
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    };

    // 1) A scripted editor writes a description, which is stored under the key.
    let set_editor = write_editor("set_editor.sh", "a tidy summary\n# stripped comment\n");
    let out = run_libra_command_with_stdin_and_env(
        &["branch", "--edit-description"],
        p,
        "",
        &[("GIT_EDITOR", set_editor.as_str())],
    );
    assert_cli_success(&out, "branch --edit-description (set)");

    let got = run_libra_command(&["config", "get", &key], p);
    assert_cli_success(&got, "config get description after set");
    assert!(
        String::from_utf8_lossy(&got.stdout).contains("a tidy summary"),
        "description should be stored: {}",
        String::from_utf8_lossy(&got.stdout)
    );

    // 2) A comment-only buffer cleans to empty, which unsets the key.
    let clear_editor = write_editor("clear_editor.sh", "# only a comment line\n");
    let out = run_libra_command_with_stdin_and_env(
        &["branch", "--edit-description"],
        p,
        "",
        &[("GIT_EDITOR", clear_editor.as_str())],
    );
    assert_cli_success(&out, "branch --edit-description (unset)");

    // The previous value must be gone (whether `config get` now fails or prints
    // nothing, the old description must not survive).
    let got = run_libra_command(&["config", "get", &key], p);
    assert!(
        !String::from_utf8_lossy(&got.stdout).contains("a tidy summary"),
        "description should be unset: {}",
        String::from_utf8_lossy(&got.stdout)
    );
}

#[test]
fn test_branch_sort_by_committer_date() {
    // `--sort=committerdate` orders branches by their tip commit's committer date
    // (oldest first), distinct from `--sort=refname`. The branch names are chosen
    // so the date order is the OPPOSITE of the alphabetical order, proving the date
    // key (not the name) drives the sort. A short sleep gives the two commits
    // distinct one-second-granularity timestamps.
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // First (older) commit -> branch "zzz" (alphabetically last).
    std::fs::write(p.join("f.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add 1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit 1",
    );
    assert_cli_success(&run_libra_command(&["branch", "zzz"], p), "branch zzz");

    std::thread::sleep(std::time::Duration::from_millis(1200));

    // Second (newer) commit -> branch "aaa" (alphabetically first). A long
    // message makes this commit object materially larger than zzz's, so the
    // `objectsize` assertions below are driven by size, not the refname
    // tie-break.
    std::fs::write(p.join("f.txt"), "1\n2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add 2");
    let long_msg = format!("c2 {}", "x".repeat(400));
    assert_cli_success(
        &run_libra_command(&["commit", "-m", &long_msg, "--no-verify"], p),
        "commit 2",
    );
    assert_cli_success(&run_libra_command(&["branch", "aaa"], p), "branch aaa");

    let order = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "branch sort");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim_start_matches(['*', ' ']).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    };

    // `expect` both names so a missing branch fails loudly instead of a `None`
    // position satisfying a relative-order comparison.
    let pos = |list: &[String], name: &str| -> usize {
        list.iter()
            .position(|n| n == name)
            .unwrap_or_else(|| panic!("branch '{name}' missing from {list:?}"))
    };

    // committerdate ascending: zzz (older) before aaa (newer).
    let by_date = order(&["branch", "--sort=committerdate"]);
    assert!(
        pos(&by_date, "zzz") < pos(&by_date, "aaa"),
        "committerdate: older zzz must precede newer aaa: {by_date:?}"
    );
    // refname ascending: aaa before zzz (the OPPOSITE order — proves date != name).
    let by_name = order(&["branch", "--sort=refname"]);
    assert!(
        pos(&by_name, "aaa") < pos(&by_name, "zzz"),
        "refname: aaa must precede zzz: {by_name:?}"
    );
    // -committerdate reverses: newer aaa before older zzz.
    let by_date_rev = order(&["branch", "--sort=-committerdate"]);
    assert!(
        pos(&by_date_rev, "aaa") < pos(&by_date_rev, "zzz"),
        "-committerdate: newer aaa must precede older zzz: {by_date_rev:?}"
    );

    // creatordate uses the same committer-date basis for branches: same ordering.
    let by_creator = order(&["branch", "--sort=creatordate"]);
    assert!(
        pos(&by_creator, "zzz") < pos(&by_creator, "aaa"),
        "creatordate: older zzz must precede newer aaa: {by_creator:?}"
    );
    let by_creator_rev = order(&["branch", "--sort=-creatordate"]);
    assert!(
        pos(&by_creator_rev, "aaa") < pos(&by_creator_rev, "zzz"),
        "-creatordate: newer aaa must precede older zzz: {by_creator_rev:?}"
    );

    // authordate sorts by the tip commit's author date (oldest first), like
    // committerdate here: zzz (older) before aaa (newer), reversible.
    let by_author = order(&["branch", "--sort=authordate"]);
    assert!(
        pos(&by_author, "zzz") < pos(&by_author, "aaa"),
        "authordate: older zzz must precede newer aaa: {by_author:?}"
    );
    let by_author_rev = order(&["branch", "--sort=-authordate"]);
    assert!(
        pos(&by_author_rev, "aaa") < pos(&by_author_rev, "zzz"),
        "-authordate: newer aaa must precede older zzz: {by_author_rev:?}"
    );

    // objectsize sorts by the tip object's byte size: aaa's tip carries the long
    // message and is therefore larger than zzz's, so ascending object size puts
    // the smaller zzz before aaa; reversible.
    let by_size = order(&["branch", "--sort=objectsize"]);
    assert!(
        pos(&by_size, "zzz") < pos(&by_size, "aaa"),
        "objectsize: smaller root-commit zzz must precede larger aaa: {by_size:?}"
    );
    let by_size_rev = order(&["branch", "--sort=-objectsize"]);
    assert!(
        pos(&by_size_rev, "aaa") < pos(&by_size_rev, "zzz"),
        "-objectsize: larger aaa must precede smaller zzz: {by_size_rev:?}"
    );

    // objectname sorts by the tip commit's object id (lexicographic on the hex
    // hash, matching Git's binary-oid order), with the refname tie-break for
    // branches sharing a tip. Read the hash alongside each name and assert the
    // listing matches a hash-sorted expectation derived from the same data, so
    // the check is deterministic regardless of which hashes are produced.
    let with_hash = |args: &[&str]| -> Vec<(String, String)> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "branch sort objectname");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| {
                let l = l.trim_start_matches(['*', ' ']).trim();
                let (h, n) = l.split_once(' ')?;
                Some((h.to_string(), n.to_string()))
            })
            .collect()
    };
    let asc = with_hash(&[
        "branch",
        "--sort=objectname",
        "--format=%(objectname) %(refname:short)",
    ]);
    let mut expect = asc.clone();
    expect.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    assert_eq!(
        asc, expect,
        "objectname: branches ordered by ascending tip hash"
    );
    let desc = with_hash(&[
        "branch",
        "--sort=-objectname",
        "--format=%(objectname) %(refname:short)",
    ]);
    let mut expect_rev = desc.clone();
    // `-` reverses the primary (hash) key but the refname tie-break stays ascending.
    expect_rev.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    assert_eq!(
        desc, expect_rev,
        "-objectname: branches ordered by descending tip hash"
    );

    // An unknown sort key is a usage error (exit 129).
    let bad = run_libra_command(&["branch", "--sort=bogus"], p);
    assert_eq!(bad.status.code(), Some(129), "unknown sort key exits 129");
}

/// `--sort=authordate` orders by the tip commit's AUTHOR date (not committer
/// date), and a reversed sort keeps the refname tie-break ascending. Uses two
/// crafted commits whose author/committer dates are swapped so `authordate` and
/// `committerdate` produce OPPOSITE orders — proving the author timestamp drives
/// `authordate`.
#[test]
fn test_branch_sort_authordate_uses_author_date_and_keeps_tiebreak() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let tree = {
        let cat = run_libra_command(&["cat-file", "-p", "HEAD"], p);
        String::from_utf8_lossy(&cat.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("tree ").map(str::to_string))
            .expect("HEAD has a tree")
    };
    // Craft a commit with explicit (author_ts, committer_ts) and return its oid.
    let craft = |name: &str, author_ts: u64, committer_ts: u64| -> String {
        let body = format!(
            "tree {tree}\nauthor a <a@b> {author_ts} +0000\ncommitter a <a@b> {committer_ts} +0000\n\nmsg {name}\n"
        );
        let file = p.join(format!("{name}.commit"));
        std::fs::write(&file, body).unwrap();
        let out = run_libra_command(
            &[
                "hash-object",
                "-t",
                "commit",
                "--literally",
                "-w",
                file.to_str().unwrap(),
            ],
            p,
        );
        assert_cli_success(&out, "hash-object crafted commit");
        let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        assert_cli_success(
            &run_libra_command(&["branch", name, &oid], p),
            "branch -> crafted",
        );
        oid
    };
    // ax: author OLD (100), committer NEW (900). ay: the reverse.
    craft("ax", 100, 900);
    craft("ay", 900, 100);
    // tie_a / tie_z share ax's dates (author 100) to exercise the tie-break.
    craft("tie_a", 100, 900);
    craft("tie_z", 100, 900);

    let order = |args: &[&str]| -> Vec<String> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, "branch sort");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| l.trim_start_matches(['*', ' ']).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect()
    };
    let pos = |list: &[String], name: &str| -> usize {
        list.iter()
            .position(|n| n == name)
            .unwrap_or_else(|| panic!("branch '{name}' missing from {list:?}"))
    };

    // authordate: ax (author 100) before ay (author 900).
    let by_author = order(&["branch", "--sort=authordate"]);
    assert!(
        pos(&by_author, "ax") < pos(&by_author, "ay"),
        "authordate: ax (older author date) before ay: {by_author:?}"
    );
    // committerdate: OPPOSITE — ay (committer 100) before ax (committer 900).
    let by_committer = order(&["branch", "--sort=committerdate"]);
    assert!(
        pos(&by_committer, "ay") < pos(&by_committer, "ax"),
        "committerdate must use committer date (opposite of authordate): {by_committer:?}"
    );

    // Reversed sort keeps the refname tie-break ASCENDING: among the equal-author
    // (100) branches, tie_a must still precede tie_z under -authordate.
    let by_author_rev = order(&["branch", "--sort=-authordate"]);
    assert!(
        pos(&by_author_rev, "tie_a") < pos(&by_author_rev, "tie_z"),
        "-authordate keeps the refname tie-break ascending: {by_author_rev:?}"
    );
}

/// `branch --format` renders each branch via the for-each-ref atom engine,
/// replacing the default `* name` listing. `%(refname:short)`, `%(objectname)`,
/// `%(HEAD)`, and `%(if)` blocks all resolve.
#[test]
fn branch_format_renders_for_each_ref_atoms() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "feature"], p),
        "branch feature",
    );

    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let full_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

    // %(refname) is the full ref; %(objectname) the full hash.
    let out = run_libra_command(&["branch", "--format=%(refname) %(objectname)"], p);
    assert_cli_success(&out, "branch --format");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(&format!("refs/heads/feature {full_oid}")),
        "expected full refname + objectname line: {text}"
    );
    assert!(
        text.lines().all(|l| l.starts_with("refs/heads/")),
        "every line is a formatted ref, no `* ` marker: {text}"
    );

    // %(HEAD) marks the current branch; %(if)/%(then)/%(end) works.
    let marked = run_libra_command(
        &[
            "branch",
            "--format=%(refname:short)%(if)%(HEAD)%(then) <-%(end)",
        ],
        p,
    );
    assert_cli_success(&marked, "branch --format HEAD marker");
    let marked_text = String::from_utf8_lossy(&marked.stdout);
    let current =
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], p).stdout)
            .trim()
            .to_string();
    assert!(
        marked_text.lines().any(|l| l == format!("{current} <-")),
        "current branch should carry the HEAD marker: {marked_text}"
    );
    assert!(
        marked_text.lines().any(|l| l == "feature"),
        "non-current branch should have no marker: {marked_text}"
    );
}

#[tokio::test]
#[serial_test::serial(cwd)]
/// M-RENDER `branch -vv` column (#486): equal, ahead, behind and diverged.
async fn branch_vv_counts_upstream_shapes() {
    use super::status_test::{
        commit_named_file, rev_parse, upstream_tracking_repo, write_upstream_ref,
    };

    let repo = upstream_tracking_repo(5);
    let p = repo.path();
    let _cwd = libra::utils::test::ChangeDirGuard::new(p);
    let main_line = |p: &std::path::Path| -> String {
        let output = run_libra_command(&["branch", "-vv"], p);
        assert_cli_success(&output, "branch -vv");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find(|line| line.starts_with("* main"))
            .expect("current branch line")
            .to_string()
    };

    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    let line = main_line(p);
    assert!(
        line.contains("[origin/main]") && !line.contains("ahead") && !line.contains("behind"),
        "{line}"
    );

    write_upstream_ref(&rev_parse(p, "HEAD~1")).await;
    let line = main_line(p);
    assert!(line.contains("[origin/main: ahead 1]"), "{line}");

    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~2"], p),
        "reset --hard HEAD~2",
    );
    let line = main_line(p);
    assert!(line.contains("[origin/main: behind 2]"), "{line}");

    commit_named_file(p, "l1");
    let line = main_line(p);
    assert!(line.contains("[origin/main: ahead 1, behind 2]"), "{line}");
}

fn config_get(repo: &std::path::Path, key: &str) -> Option<String> {
    let output = run_libra_command(&["config", "--get", key], repo);
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

fn branch_config_snapshot(repo: &std::path::Path) -> String {
    let output = run_libra_command(&["config", "--get-regexp", r"^branch\."], repo);
    let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(ToString::to_string)
        .collect();
    lines.sort();
    lines.join("\n")
}

fn refs_snapshot(repo: &std::path::Path) -> String {
    let output = run_libra_command(&["show-ref"], repo);
    let mut lines: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(ToString::to_string)
        .collect();
    lines.sort();
    lines.join("\n")
}

/// M-UPSTREAM P1–P7 (#477 HF-07).
#[tokio::test]
#[serial(cwd)]
async fn test_branch_set_upstream_to_with_branch_arg_and_local_upstream_matrix() {
    use super::status_test::{rev_parse, write_upstream_ref};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);

    assert_cli_success(&run_libra_command(&["branch", "alpha"], p), "create alpha");
    assert_cli_success(&run_libra_command(&["branch", "zeta"], p), "create zeta");
    assert_cli_success(&run_libra_command(&["branch", "feat"], p), "create feat");

    let e1 = run_libra_command(&["branch", "-u", "main", "alpha"], p);
    assert_cli_success(&e1, "P1 -u main alpha");
    assert!(
        String::from_utf8_lossy(&e1.stdout).contains("branch 'alpha' set up to track 'main'."),
        "P1 stdout: {}",
        String::from_utf8_lossy(&e1.stdout)
    );
    assert_eq!(config_get(p, "branch.alpha.remote").as_deref(), Some("."));
    assert_eq!(
        config_get(p, "branch.alpha.merge").as_deref(),
        Some("refs/heads/main")
    );

    let e2 = run_libra_command(&["branch", "--set-upstream-to", "main", "zeta"], p);
    assert_cli_success(&e2, "P2 --set-upstream-to main zeta");
    assert_eq!(config_get(p, "branch.zeta.remote").as_deref(), Some("."));
    assert_eq!(
        config_get(p, "branch.zeta.merge").as_deref(),
        Some("refs/heads/main")
    );

    assert_cli_success(&run_libra_command(&["switch", "alpha"], p), "switch alpha");
    let e3 = run_libra_command(&["branch", "--set-upstream-to=main"], p);
    assert_cli_success(&e3, "P3 --set-upstream-to=main on alpha");
    assert_eq!(config_get(p, "branch.alpha.remote").as_deref(), Some("."));

    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
            p,
        ),
        "remote add origin",
    );
    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    let e4 = run_libra_command(&["branch", "-u", "origin/main", "feat"], p);
    assert_cli_success(&e4, "P4 -u origin/main feat");
    assert_eq!(
        config_get(p, "branch.feat.remote").as_deref(),
        Some("origin")
    );
    assert_eq!(
        config_get(p, "branch.feat.merge").as_deref(),
        Some("refs/heads/main")
    );

    let before_p5 = branch_config_snapshot(p);
    let refs_p5 = refs_snapshot(p);
    let e5 = run_libra_command(&["branch", "-u", "main", "main"], p);
    assert_eq!(e5.status.code(), Some(0), "P5 is a warning, not a failure");
    assert!(
        String::from_utf8_lossy(&e5.stderr)
            .contains("not setting branch 'main' as its own upstream"),
        "P5: {}",
        String::from_utf8_lossy(&e5.stderr)
    );
    assert_eq!(
        branch_config_snapshot(p),
        before_p5,
        "P5 must not write branch.*"
    );
    assert_eq!(refs_snapshot(p), refs_p5, "P5 must not move refs");

    let before_p6 = branch_config_snapshot(p);
    let refs_p6 = refs_snapshot(p);

    let missing_up = run_libra_command(&["branch", "-u", "nosuch", "feat"], p);
    let (stderr, report) = parse_cli_error_stderr(&missing_up.stderr);
    assert_eq!(missing_up.status.code(), Some(129), "P6 nosuch");
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("the requested upstream branch 'nosuch' does not exist"),
        "P6 nosuch: {stderr}"
    );

    let missing_br = run_libra_command(&["branch", "-u", "main", "nosuchbranch"], p);
    let (stderr, report) = parse_cli_error_stderr(&missing_br.stderr);
    assert_eq!(missing_br.status.code(), Some(129), "P6 missing branch");
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("branch 'nosuchbranch' does not exist"),
        "P6 missing branch: {stderr}"
    );

    let too_many = run_libra_command(&["branch", "-u", "main", "a", "b"], p);
    let (stderr, report) = parse_cli_error_stderr(&too_many.stderr);
    assert_eq!(too_many.status.code(), Some(129), "P6 too many");
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        stderr.contains("too many arguments to set new upstream"),
        "P6 too many: {stderr}"
    );

    assert_eq!(
        branch_config_snapshot(p),
        before_p6,
        "P6 must not write branch.*"
    );
    assert_eq!(refs_snapshot(p), refs_p6, "P6 must not move refs");

    let vv = run_libra_command(&["branch", "-vv"], p);
    assert_cli_success(&vv, "P7 branch -vv");
    let alpha_line = String::from_utf8_lossy(&vv.stdout)
        .lines()
        .find(|line| line.contains("alpha"))
        .expect("alpha line")
        .to_string();
    assert!(
        alpha_line.contains("[main]") && !alpha_line.contains("[./main]"),
        "P7 -vv local upstream: {alpha_line}"
    );
}

/// M-TRACK T1–T6b (#477 HF-08).
#[tokio::test]
#[serial(cwd)]
async fn test_branch_create_track_modes_matrix() {
    use super::status_test::{rev_parse, write_upstream_ref};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _cwd = ChangeDirGuard::new(p);

    let current = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&current, "show current");
    let base = String::from_utf8_lossy(&current.stdout).trim().to_string();

    let t1 = run_libra_command(&["branch", "--track", "t1", &base], p);
    assert_cli_success(&t1, "T1 --track");
    let t1_out = String::from_utf8_lossy(&t1.stdout);
    assert!(
        t1_out.contains("branch 't1' set up to track") && t1_out.contains(&format!("'{base}'")),
        "T1 confirmation: {t1_out}"
    );
    assert_eq!(config_get(p, "branch.t1.remote").as_deref(), Some("."));
    assert_eq!(
        config_get(p, "branch.t1.merge").as_deref(),
        Some(format!("refs/heads/{base}").as_str())
    );

    let t2 = run_libra_command(&["branch", "-t", "t2", &base], p);
    assert_cli_success(&t2, "T2 -t");
    assert_eq!(config_get(p, "branch.t2.remote").as_deref(), Some("."));
    assert_eq!(
        config_get(p, "branch.t2.merge").as_deref(),
        Some(format!("refs/heads/{base}").as_str())
    );

    let t3 = run_libra_command(&["branch", "--track=inherit", "t3", "t1"], p);
    assert_cli_success(&t3, "T3 inherit");
    assert_eq!(config_get(p, "branch.t3.remote").as_deref(), Some("."));
    assert_eq!(
        config_get(p, "branch.t3.merge").as_deref(),
        Some(format!("refs/heads/{base}").as_str())
    );

    let before_t4 = branch_config_snapshot(p);
    let t4 = run_libra_command(&["branch", "--no-track", "t4", &base], p);
    assert_cli_success(&t4, "T4 --no-track");
    assert_eq!(config_get(p, "branch.t4.remote"), None);
    assert_eq!(config_get(p, "branch.t4.merge"), None);
    let after_t4 = branch_config_snapshot(p);
    assert!(
        after_t4 == before_t4 || !after_t4.contains("branch.t4."),
        "T4 must not write tracking for t4:\n{after_t4}"
    );

    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "https://example.com/repo.git"],
            p,
        ),
        "remote add origin",
    );
    write_upstream_ref(&rev_parse(p, "HEAD")).await;
    let t5 = run_libra_command(&["branch", "--track", "t5", "origin/main"], p);
    assert_cli_success(&t5, "T5 remote start");
    assert_eq!(config_get(p, "branch.t5.remote").as_deref(), Some("origin"));
    assert_eq!(
        config_get(p, "branch.t5.merge").as_deref(),
        Some("refs/heads/main")
    );

    let hash = rev_parse(p, "HEAD");
    let refs_t6 = refs_snapshot(p);
    let cfg_t6 = branch_config_snapshot(p);
    let t6 = run_libra_command(&["branch", "--track", "t6", &hash], p);
    let (stderr, report) = parse_cli_error_stderr(&t6.stderr);
    assert_eq!(t6.status.code(), Some(129), "T6a: {stderr}");
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("cannot set up tracking information") && stderr.contains("is not a branch"),
        "T6a wording: {stderr}"
    );
    assert_eq!(config_get(p, "branch.t6.remote"), None);
    assert_eq!(refs_snapshot(p), refs_t6, "T6a must not create t6");
    assert_eq!(
        branch_config_snapshot(p),
        cfg_t6,
        "T6a must not write config"
    );

    let list_only = run_libra_command(&["branch", "--track"], p);
    assert_cli_success(&list_only, "T6b --track alone lists");
    assert!(
        config_get(p, "branch.track.remote").is_none(),
        "T6b alone must not create a branch named track"
    );

    let listed = run_libra_command(&["branch", "--track", "--list"], p);
    assert_cli_success(&listed, "T6b --track --list");

    assert_cli_success(
        &run_libra_command(&["branch", "doomed"], p),
        "create doomed for T6b -d",
    );
    let deleted = run_libra_command(&["branch", "--track", "-d", "doomed"], p);
    assert_cli_success(&deleted, "T6b --track -d");
    assert_eq!(config_get(p, "branch.doomed.remote"), None);

    assert_cli_success(
        &run_libra_command(&["branch", "ren-src"], p),
        "create ren-src",
    );
    let renamed = run_libra_command(&["branch", "--track", "-m", "ren-src", "ren-dst"], p);
    assert_cli_success(&renamed, "T6b --track -m");
    assert_eq!(config_get(p, "branch.ren-dst.remote"), None);
}

/// M-LIST V1–V9: default refname order, `-v` name padding, remotes prefix,
/// detached first line, JSON order, and the existing-flag regression set.
#[tokio::test]
#[serial(cwd)]
async fn test_branch_list_refname_order_and_verbose_alignment_matrix() {
    use super::status_test::{rev_parse, write_upstream_ref};

    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _guard = ChangeDirGuard::new(p);

    let current = {
        let out = run_libra_command(&["branch", "--show-current"], p);
        assert_cli_success(&out, "show-current");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    for name in ["a", "b-2", "longname-branch"] {
        assert_cli_success(&run_libra_command(&["branch", name], p), name);
    }
    let expected = ["a", "b-2", "longname-branch", current.as_str()];

    let list_plain_names = |stdout: &str| -> Vec<String> {
        stdout
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let rest = line
                    .strip_prefix("* ")
                    .or_else(|| line.strip_prefix("  "))
                    .unwrap_or(line);
                rest.trim().to_string()
            })
            .collect()
    };
    let starred = |stdout: &str| -> String {
        stdout
            .lines()
            .find(|line| line.starts_with("* "))
            .map(|line| {
                line.trim_start_matches("* ")
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .unwrap_or_default()
    };

    let listed = run_libra_command(&["branch"], p);
    assert_cli_success(&listed, "V1 branch");
    let listed_out = String::from_utf8_lossy(&listed.stdout);
    assert_eq!(
        list_plain_names(&listed_out),
        expected,
        "V1 refname order: {listed_out}"
    );
    assert_eq!(starred(&listed_out), current, "V1 current stays put");

    let head = rev_parse(p, "HEAD");
    let short = &head[..7];
    let verbose = run_libra_command(&["branch", "-v"], p);
    assert_cli_success(&verbose, "V2 -v");
    let v_out = String::from_utf8_lossy(&verbose.stdout);
    let sha_cols: Vec<usize> = v_out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.rfind(short)
                .unwrap_or_else(|| panic!("V2 missing {short} in {line:?}"))
        })
        .collect();
    assert!(
        sha_cols.windows(2).all(|window| window[0] == window[1]),
        "V2 name column alignment: {v_out}"
    );
    assert_eq!(starred(&v_out), current, "V2 star stays on {current}");

    assert_cli_success(
        &run_libra_command(&["switch", "longname-branch"], p),
        "V3 switch",
    );
    let after_switch = run_libra_command(&["branch", "-v"], p);
    assert_cli_success(&after_switch, "V3 -v after switch");
    let switched = String::from_utf8_lossy(&after_switch.stdout);
    let switched_names: Vec<String> = switched
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let rest = line
                .strip_prefix("* ")
                .or_else(|| line.strip_prefix("  "))
                .unwrap_or(line);
            rest[..rest.find(short).expect(rest)].trim().to_string()
        })
        .collect();
    assert_eq!(switched_names, expected, "V3 order unchanged: {switched}");
    assert_eq!(starred(&switched), "longname-branch", "V3 star moves");

    let formatted = run_libra_command(&["branch", "--format=%(refname:short)"], p);
    assert_cli_success(&formatted, "V4 --format");
    let format_names: Vec<String> = String::from_utf8_lossy(&formatted.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    assert_eq!(format_names, expected, "V4 format order");

    let desc = run_libra_command(&["branch", "--sort=-refname"], p);
    assert_cli_success(&desc, "V5 --sort=-refname");
    let mut reversed = expected.to_vec();
    reversed.reverse();
    assert_eq!(
        list_plain_names(&String::from_utf8_lossy(&desc.stdout)),
        reversed
    );
    let ignore = run_libra_command(&["branch", "--ignore-case"], p);
    assert_cli_success(&ignore, "V5 --ignore-case");
    assert_eq!(
        list_plain_names(&String::from_utf8_lossy(&ignore.stdout)),
        expected
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "remote",
                "add",
                "origin",
                "https://example.invalid/repo.git",
            ],
            p,
        ),
        "remote add",
    );
    write_upstream_ref(&head).await;

    let all = run_libra_command(&["branch", "-a"], p);
    assert_cli_success(&all, "V6 -a");
    let all_out = String::from_utf8_lossy(&all.stdout);
    let all_names = list_plain_names(&all_out);
    assert_eq!(
        &all_names[..expected.len()],
        expected,
        "V6 locals first: {all_out}"
    );
    assert!(
        all_names.iter().any(|name| name == "remotes/origin/main"),
        "V6 -a remotes/ prefix: {all_out}"
    );
    let remotes = run_libra_command(&["branch", "-r"], p);
    assert_cli_success(&remotes, "V6 -r");
    let remotes_out = String::from_utf8_lossy(&remotes.stdout);
    assert!(
        list_plain_names(&remotes_out)
            .iter()
            .any(|candidate| candidate.as_str() == "origin/main"),
        "V6 -r omits remotes/: {remotes_out}"
    );
    assert!(
        !remotes_out.contains("remotes/origin/"),
        "V6 -r has no remotes/ prefix: {remotes_out}"
    );
    let all_v = run_libra_command(&["branch", "-a", "-v"], p);
    assert_cli_success(&all_v, "V6 -a -v");
    let all_v_out = String::from_utf8_lossy(&all_v.stdout);
    let all_v_cols: Vec<usize> = all_v_out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.rfind(short)
                .unwrap_or_else(|| panic!("V6 -a -v missing {short} in {line:?}"))
        })
        .collect();
    assert!(
        all_v_cols.windows(2).all(|window| window[0] == window[1]),
        "V6 -a -v alignment: {all_v_out}"
    );

    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], p),
        "V7 detach",
    );
    let detached = run_libra_command(&["branch"], p);
    assert_cli_success(&detached, "V7 list");
    let detached_out = String::from_utf8_lossy(&detached.stdout);
    let first = detached_out
        .lines()
        .find(|line| !line.trim().is_empty())
        .expect("V7 first line");
    assert_eq!(
        first,
        format!("* (HEAD detached at {short})"),
        "V7 detached banner: {detached_out}"
    );
    let detached_v = run_libra_command(&["branch", "-v"], p);
    assert_cli_success(&detached_v, "V7 -v");
    let detached_v_out = String::from_utf8_lossy(&detached_v.stdout);
    let detached_cols: Vec<usize> = detached_v_out
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            line.rfind(short)
                .unwrap_or_else(|| panic!("V7 missing {short} in {line:?}"))
        })
        .collect();
    assert!(
        detached_cols
            .windows(2)
            .all(|window| window[0] == window[1]),
        "V7 -v alignment: {detached_v_out}"
    );

    assert_cli_success(
        &run_libra_command(&["switch", "longname-branch"], p),
        "reattach for JSON",
    );
    let json = run_libra_command(&["--json", "branch"], p);
    assert_cli_success(&json, "V8 --json");
    let parsed = parse_json_stdout(&json);
    assert_eq!(parsed["data"]["action"], "list");
    let json_names: Vec<String> = parsed["data"]["branches"]
        .as_array()
        .expect("branches")
        .iter()
        .map(|row| row["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(json_names, expected, "V8 JSON order");
    assert!(
        parsed["data"]["branches"][0].get("display_name").is_none(),
        "V8 fields unchanged"
    );

    for (label, args) in [
        (
            "V9 --format",
            ["branch", "--format=%(refname:short)"].as_slice(),
        ),
        ("V9 --sort", ["branch", "--sort=refname"].as_slice()),
        (
            "V9 --points-at",
            ["branch", "--points-at", "HEAD"].as_slice(),
        ),
        ("V9 --no-merged", ["branch", "--no-merged"].as_slice()),
        ("V9 --no-contains", ["branch", "--no-contains"].as_slice()),
    ] {
        assert_cli_success(&run_libra_command(args, p), label);
    }
    let quiet = run_libra_command(&["--quiet", "branch"], p);
    assert_cli_success(&quiet, "V9 --quiet");
    assert!(
        String::from_utf8_lossy(&quiet.stdout).trim().is_empty(),
        "V9 quiet listing is empty"
    );
    let help = run_libra_command(&["branch", "--help"], p);
    assert_cli_success(&help, "V9 --help");
    let help_out = format!(
        "{}{}",
        String::from_utf8_lossy(&help.stdout),
        String::from_utf8_lossy(&help.stderr)
    );
    assert!(
        help_out.contains("--edit-description"),
        "V9 --edit-description remains on the surface"
    );
}

/// M-BRDEL B1–B5: `branch -d` refusals exit 1 with Git wording; `-D` /
/// merged `-d` stay successful; `LIBRA_FINE_EXIT_CODES=1` does not win.
#[test]
fn test_branch_delete_refusal_exit_codes_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let current = {
        let out = run_libra_command(&["branch", "--show-current"], p);
        assert_cli_success(&out, "show-current");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    assert_cli_success(&run_libra_command(&["branch", "feat"], p), "create feat");
    assert_cli_success(&run_libra_command(&["switch", "feat"], p), "switch feat");
    std::fs::write(p.join("feat.txt"), "unmerged\n").expect("feat.txt");
    assert_cli_success(&run_libra_command(&["add", "feat.txt"], p), "add feat.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feat work", "--no-verify"], p),
        "commit feat",
    );
    assert_cli_success(&run_libra_command(&["switch", &current], p), "switch back");

    let b1 = run_libra_command(&["branch", "-d", "feat"], p);
    let (stderr, report) = parse_cli_error_stderr(&b1.stderr);
    assert_eq!(b1.status.code(), Some(1), "B1: {stderr}");
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert_eq!(report.exit_code, 1);
    assert!(
        stderr.contains("the branch 'feat' is not fully merged"),
        "B1 wording: {stderr}"
    );
    assert!(stderr.contains("libra branch -D feat"), "B1 hint: {stderr}");

    let b1_json = run_libra_command(&["--json", "branch", "-d", "feat"], p);
    let (_, json_report) = parse_cli_error_stderr(&b1_json.stderr);
    assert_eq!(b1_json.status.code(), Some(1));
    assert_eq!(json_report.error_code, "LBR-REPO-003");
    assert_eq!(json_report.exit_code, 1);

    let b2 = run_libra_command(&["branch", "-d", "nonexistent"], p);
    let (stderr, report) = parse_cli_error_stderr(&b2.stderr);
    assert_eq!(b2.status.code(), Some(1), "B2: {stderr}");
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 1);
    assert!(
        stderr.contains("branch 'nonexistent' not found"),
        "B2 wording: {stderr}"
    );

    assert_cli_success(&run_libra_command(&["branch", "topic"], p), "create topic");
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
    let b3 = run_libra_command(&["branch", "-d", "topic"], p);
    let (stderr, report) = parse_cli_error_stderr(&b3.stderr);
    assert_eq!(b3.status.code(), Some(1), "B3: {stderr}");
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert_eq!(report.exit_code, 1);
    assert!(
        stderr.contains("Cannot delete the branch") && stderr.contains("topic"),
        "B3 wording: {stderr}"
    );

    for (label, args) in [
        ("B5 not merged", ["branch", "-d", "feat"].as_slice()),
        ("B5 missing", ["branch", "-d", "nonexistent"].as_slice()),
        ("B5 current", ["branch", "-d", "topic"].as_slice()),
    ] {
        let out =
            run_libra_command_with_stdin_and_env(args, p, "", &[("LIBRA_FINE_EXIT_CODES", "1")]);
        assert_eq!(out.status.code(), Some(1), "{label}");
    }

    assert_cli_success(
        &run_libra_command(&["branch", "merged"], p),
        "create merged",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-d", "merged"], p),
        "B4 -d merged",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "feat"], p),
        "B4 -D feat",
    );
}

/// M-BRA D1–D4 (issues/474 CL-15): after a full clone, `branch -a` / `-r`
/// show the remote HEAD symlink line and keep HF-09 sorting/alignment.
#[test]
fn test_branch_all_and_remote_listing_format() {
    use super::{assert_cli_success, create_gdeep_git_repo, run_libra_command};

    let gdeep = create_gdeep_git_repo();
    // Drop the notes/mr namespaces so the listing matches a simple two-branch
    // clone (main + dev) with origin/HEAD -> origin/main.
    super::git_success(gdeep.dir.path(), &["update-ref", "-d", "refs/mr/1"]);
    let dest_root = tempdir().expect("m-bra dest");
    let dest = dest_root.path().join("repo");
    let out = run_libra_command(
        &[
            "clone",
            &format!("file://{}", gdeep.dir.path().display()),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "clone for M-BRA");

    let all = run_libra_command(&["branch", "-a"], &dest);
    assert_cli_success(&all, "branch -a");
    let all_out = String::from_utf8_lossy(&all.stdout);
    let all_lines: Vec<&str> = all_out
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.is_empty())
        .collect();
    assert!(
        all_lines
            .iter()
            .any(|l| *l == "* main" || l.ends_with(" main") && l.starts_with('*')),
        "D1 current main: {all_out}"
    );
    assert!(
        all_lines
            .iter()
            .any(|l| l.trim_start() == "remotes/origin/HEAD -> origin/main"),
        "D1 HEAD line: {all_out}"
    );
    assert!(
        all_lines
            .iter()
            .any(|l| l.trim_start() == "remotes/origin/dev"),
        "D1 remotes/origin/dev: {all_out}"
    );
    assert!(
        all_lines
            .iter()
            .any(|l| l.trim_start() == "remotes/origin/main"),
        "D1 remotes/origin/main: {all_out}"
    );
    let head_idx = all_lines
        .iter()
        .position(|l| l.contains("HEAD ->"))
        .expect("HEAD line");
    let dev_idx = all_lines
        .iter()
        .position(|l| l.trim_start() == "remotes/origin/dev")
        .expect("dev");
    let main_idx = all_lines
        .iter()
        .position(|l| l.trim_start() == "remotes/origin/main")
        .expect("main remote");
    assert!(
        head_idx < dev_idx && dev_idx < main_idx,
        "D4 order: {all_out}"
    );

    let remotes = run_libra_command(&["branch", "-r"], &dest);
    assert_cli_success(&remotes, "branch -r");
    let remotes_out = String::from_utf8_lossy(&remotes.stdout);
    let remotes_lines: Vec<&str> = remotes_out
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        remotes_lines,
        ["origin/HEAD -> origin/main", "origin/dev", "origin/main"],
        "D2 -r: {remotes_out}"
    );
    assert!(
        !remotes_out.contains("remotes/origin/"),
        "D2 omits remotes/ prefix: {remotes_out}"
    );

    let json = run_libra_command(&["--json", "branch", "-a"], &dest);
    assert_cli_success(&json, "branch -a --json");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json.stdout).expect("parse branch json");
    assert_eq!(parsed["data"]["action"], "list");
    let names: Vec<&str> = parsed["data"]["branches"]
        .as_array()
        .expect("branches array")
        .iter()
        .map(|b| b["name"].as_str().expect("name"))
        .collect();
    assert!(
        names.contains(&"refs/remotes/origin/HEAD"),
        "D3 full HEAD ref: {names:?}"
    );
    assert!(
        names.contains(&"refs/remotes/origin/main"),
        "D3 full remote ref: {names:?}"
    );
    for branch in parsed["data"]["branches"].as_array().unwrap() {
        assert!(branch.get("commit").is_some());
        assert!(branch.get("current").is_some());
        assert!(branch.get("name").is_some());
        assert!(
            branch.get("display_name").is_none() && branch.get("plain_name").is_none(),
            "D3 fields unchanged: {branch}"
        );
    }
}

// ---------------------------------------------------------------------------
// issue #526: `-f`/`--force`, `--create-reflog`, `--no-sort`.
// ---------------------------------------------------------------------------

fn branch_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    super::init_repo_via_cli(root);
    super::configure_identity_via_cli(root);
    fs::write(root.join("a.txt"), "a\n").expect("write a");
    super::assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "stage a");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    fs::write(root.join("b.txt"), "b\n").expect("write b");
    super::assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "stage b");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    repo
}

fn branch_tip(root: &std::path::Path, name: &str) -> String {
    let output = run_libra_command(&["rev-parse", name], root);
    super::assert_cli_success(&output, "resolve branch tip");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// `-f`/`--force` creates a branch or RESETS an existing one to the start
/// point (Git's `git branch -f <name> <start>`).
#[test]
fn branch_force_creates_and_resets() {
    let repo = branch_fixture();
    let root = repo.path();
    let first = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], root).stdout)
        .trim()
        .to_string();
    let second = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    // Create with -f.
    let created = run_libra_command(&["branch", "-f", "side", "HEAD"], root);
    super::assert_cli_success(&created, "branch -f side HEAD");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], root).stdout).trim(),
        second
    );

    // Reset an existing branch with -f.
    let reset = run_libra_command(&["branch", "-f", "side", "HEAD~1"], root);
    super::assert_cli_success(&reset, "branch -f side HEAD~1");
    assert!(
        String::from_utf8_lossy(&reset.stdout).contains("Reset branch 'side'"),
        "a forced update of an existing branch must report a reset: {}",
        String::from_utf8_lossy(&reset.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], root).stdout).trim(),
        first,
        "-f must re-point the existing branch"
    );
    let reset_json = run_libra_command(&["--json", "branch", "-f", "side", "HEAD"], root);
    super::assert_cli_success(&reset_json, "json branch -f side HEAD");
    let json = parse_json_stdout(&reset_json);
    assert_eq!(json["data"]["action"], "reset");
    assert_eq!(json["data"]["old_commit"], first);
    assert_eq!(json["data"]["new_commit"], second);
    let reflog = run_libra_command(&["--json", "reflog", "show", "side"], root);
    super::assert_cli_success(&reflog, "reflog show side after two resets");
    let reflog_json = parse_json_stdout(&reflog);
    assert_eq!(reflog_json["data"]["count"], 3);
    assert_eq!(reflog_json["data"]["entries"][0]["old_oid"], first);
    assert_eq!(reflog_json["data"]["entries"][0]["new_oid"], second);
    assert_eq!(reflog_json["data"]["entries"][0]["action"], "branch");
    assert_eq!(
        reflog_json["data"]["entries"][0]["message"],
        "Reset to HEAD"
    );

    // Without -f an existing name is still refused with Git's wording.
    let refused = run_libra_command(&["branch", "side", "HEAD"], root);
    assert!(!refused.status.success(), "no -f must refuse");
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("a branch named 'side' already exists"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("Error-Code: LBR-CONFLICT-002"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[test]
fn branch_force_refuses_current_branch_without_moving_head() {
    let repo = branch_fixture();
    let root = repo.path();
    super::assert_cli_success(&run_libra_command(&["branch", "side"], root), "branch side");
    super::assert_cli_success(&run_libra_command(&["switch", "side"], root), "switch side");
    let before = branch_tip(root, "side");

    let output = run_libra_command(&["branch", "-f", "side", "HEAD~1"], root);
    assert!(!output.status.success(), "checked-out branch must not move");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("currently checked out"), "{stderr}");
    assert!(stderr.contains("Error-Code: LBR-REPO-003"), "{stderr}");
    assert_eq!(branch_tip(root, "side"), before);
}

#[test]
fn branch_force_refuses_branch_checked_out_in_another_worktree() {
    let repo = branch_fixture();
    let root = repo.path();
    super::assert_cli_success(&run_libra_command(&["branch", "side"], root), "branch side");
    super::assert_cli_success(
        &run_libra_command(&["worktree", "add", "linked", "side"], root),
        "worktree add linked side",
    );
    let before = branch_tip(root, "side");

    let output = run_libra_command(&["branch", "-f", "side", "HEAD~1"], root);
    assert!(
        !output.status.success(),
        "linked worktree branch must not move"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("checked out at worktree"), "{stderr}");
    assert!(stderr.contains("Error-Code: LBR-CONFLICT-002"), "{stderr}");
    assert_eq!(branch_tip(root, "side"), before);

    // The same guard must hold when the writer itself runs inside a linked
    // worktree and the branch is checked out in the main worktree.
    let linked = root.join(".libra/worktree/linked/linked");
    super::assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], &linked),
        "detach linked worktree",
    );
    super::assert_cli_success(
        &run_libra_command(&["switch", "side"], root),
        "switch side in main worktree",
    );
    let reverse = run_libra_command(&["branch", "-f", "side", "HEAD~1"], &linked);
    assert!(
        !reverse.status.success(),
        "main worktree branch must not move"
    );
    let reverse_stderr = String::from_utf8_lossy(&reverse.stderr);
    assert!(
        reverse_stderr.contains("checked out at worktree"),
        "{reverse_stderr}"
    );
    assert!(
        reverse_stderr.contains("Error-Code: LBR-CONFLICT-002"),
        "{reverse_stderr}"
    );
    assert_eq!(branch_tip(root, "side"), before);
}

#[test]
fn branch_force_respects_protect_and_archive_policy() {
    let repo = branch_fixture();
    let root = repo.path();
    super::assert_cli_success(&run_libra_command(&["branch", "side"], root), "branch side");
    let before = branch_tip(root, "side");

    for policy in ["protect", "archive"] {
        super::assert_cli_success(
            &run_libra_command(
                &["metadata", "set", "--branch", "side", policy, "true"],
                root,
            ),
            "set branch policy",
        );
        let output = run_libra_command(&["branch", "-f", "side", "HEAD~1"], root);
        assert!(!output.status.success(), "{policy} must block branch -f");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(policy), "{policy}: {stderr}");
        assert!(
            stderr.contains("Error-Code: LBR-POLICY-001"),
            "{policy}: {stderr}"
        );
        assert_eq!(branch_tip(root, "side"), before);
        super::assert_cli_success(
            &run_libra_command(&["metadata", "unset", "--branch", "side", policy], root),
            "unset branch policy",
        );
    }
}

/// `--create-reflog` is accepted (CLI branch creation writes a reflog).
#[test]
fn branch_create_reflog_is_accepted() {
    let repo = branch_fixture();
    let root = repo.path();
    let out = run_libra_command(&["branch", "--create-reflog", "with-reflog", "HEAD"], root);
    super::assert_cli_success(&out, "branch --create-reflog");
    let log = run_libra_command(&["--json", "reflog", "show", "with-reflog"], root);
    super::assert_cli_success(&log, "reflog show with-reflog");
    let json = parse_json_stdout(&log);
    assert_eq!(json["data"]["count"], 1, "branch reflog must not be empty");
    assert_eq!(
        json["data"]["entries"][0]["ref_name"],
        "refs/heads/with-reflog"
    );
    assert_eq!(
        json["data"]["entries"][0]["new_oid"],
        branch_tip(root, "with-reflog")
    );
    assert_eq!(json["data"]["entries"][0]["action"], "branch");
    assert_eq!(json["data"]["entries"][0]["message"], "Created from HEAD");
}

/// `--no-sort` clears the sort keys AND the configured `branch.sort`; a later
/// `--sort` wins again.
#[test]
fn branch_no_sort_cancels_sort_keys() {
    let repo = branch_fixture();
    let root = repo.path();
    for name in ["zeta", "alpha", "mid"] {
        super::assert_cli_success(
            &run_libra_command(&["branch", name, "HEAD"], root),
            "create branch",
        );
    }
    super::assert_cli_success(
        &run_libra_command(
            &["config", "--local", "branch.sort", "--", "-refname"],
            root,
        ),
        "configure branch.sort",
    );
    let configured = run_libra_command(&["branch", "--list"], root);
    super::assert_cli_success(&configured, "list with configured branch.sort");
    let configured_text = String::from_utf8_lossy(&configured.stdout);
    let configured_override = run_libra_command(&["branch", "--no-sort", "--list"], root);
    super::assert_cli_success(&configured_override, "--no-sort overrides config");
    let explicit_refname = run_libra_command(&["branch", "--sort=refname", "--list"], root);
    super::assert_cli_success(&explicit_refname, "explicit refname sort");
    assert_eq!(
        String::from_utf8_lossy(&configured_override.stdout),
        String::from_utf8_lossy(&explicit_refname.stdout),
        "--no-sort must fall back to refname order"
    );
    assert_ne!(
        String::from_utf8_lossy(&configured_override.stdout),
        configured_text,
        "--no-sort must ignore configured branch.sort"
    );
    // `--sort=-refname` lists newest name first; `--no-sort` falls back to
    // refname order.
    let reverse = run_libra_command(&["branch", "--sort=-refname", "--list"], root);
    super::assert_cli_success(&reverse, "sorted list");
    let reverse_text = String::from_utf8_lossy(&reverse.stdout);
    let plain = run_libra_command(&["branch", "--sort=-refname", "--no-sort", "--list"], root);
    super::assert_cli_success(&plain, "--no-sort list");
    let plain_text = String::from_utf8_lossy(&plain.stdout);
    assert_ne!(
        reverse_text, plain_text,
        "--no-sort must change the listing order"
    );
    let lines: Vec<&str> = plain_text
        .lines()
        .map(|line| line.trim_start_matches("* ").trim())
        .filter(|line| !line.is_empty())
        .collect();
    let mut sorted = lines.clone();
    sorted.sort();
    assert_eq!(
        lines, sorted,
        "--no-sort falls back to refname order: {lines:?}"
    );

    // A later --sort re-enables sorting (last one wins).
    let resorted = run_libra_command(&["branch", "--no-sort", "--sort=-refname", "--list"], root);
    super::assert_cli_success(&resorted, "--no-sort then --sort");
    assert_eq!(
        String::from_utf8_lossy(&resorted.stdout),
        reverse_text,
        "the trailing --sort must win"
    );
}

fn column_branch_repo(names: &[&str]) -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    for name in names {
        assert_cli_success(
            &run_libra_command(&["branch", name], repo.path()),
            "create branch",
        );
    }
    repo
}

fn column_stdout(repo: &std::path::Path, args: &[&str], columns: &str) -> String {
    let out = run_libra_command_with_env(args, repo, &[("COLUMNS", columns)]);
    assert_cli_success(&out, "branch column run");
    String::from_utf8_lossy(&out.stdout).to_string()
}

/// I698-01 AC1: `COLUMNS=81` with 16 branches is byte-identical to Git.
#[test]
fn column_git_parity_16_branches_columns_81() {
    use std::process::Command;

    let names: Vec<String> = (1..=15).map(|i| format!("b{i:02}")).collect();
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    let repo = column_branch_repo(&refs);
    let libra_out = column_stdout(repo.path(), &["branch", "--column=column"], "81");

    let git_dir = tempdir().expect("git repo");
    let g = git_dir.path();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(g)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("HOME", g)
            .env("COLUMNS", "81")
            .output()
            .expect("git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        out
    };
    run(&["init", "-q", "-b", "main", "."]);
    run(&["commit", "-q", "--allow-empty", "-m", "base"]);
    for name in &names {
        run(&["branch", name]);
    }
    let git_out = String::from_utf8_lossy(&run(&["branch", "--column=column"]).stdout).to_string();
    assert_eq!(libra_out, git_out, "AC1 Git parity");
    assert_eq!(libra_out.lines().count(), 2, "AC1 two rows");
}

/// I698-01 AC2/AC3: the slot is `max rendered + 1` and rows stay within COLUMNS.
#[test]
fn column_slot_width_is_max_render_plus_one() {
    use unicode_width::UnicodeWidthStr;

    let repo = column_branch_repo(&["averylongname", "short"]);
    let out = column_stdout(repo.path(), &["branch", "--column=column"], "200");
    let line = out.lines().next().expect("one row");
    // The widest entry (including its two-space marker) is followed by exactly
    // one padding space before the next slot.
    let max_name_start = line.find("averylongname").expect("long branch");
    let next_start = line.find("* main").expect("current branch");
    assert_eq!(
        next_start - (max_name_start - 2),
        UnicodeWidthStr::width("  averylongname") + 1,
        "AC2 slot width = max + 1"
    );
    for row in out.lines() {
        assert!(
            UnicodeWidthStr::width(row) <= 200,
            "AC3 row within COLUMNS: {row:?}"
        );
    }
}

/// I698-01 AC4: an entry wider than COLUMNS degrades to one full name per line.
#[test]
fn column_overflow_degrades_to_single_full_column() {
    let repo = column_branch_repo(&["a-very-long-branch-name"]);
    let out = column_stdout(repo.path(), &["branch", "--column=column"], "10");
    let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(!lines.is_empty(), "AC4 output");
    assert!(
        lines.iter().any(|l| l.contains("a-very-long-branch-name")),
        "AC4 full name not truncated: {out:?}"
    );
}

/// I698-01 AC8: CJK/combining names align by terminal display width.
#[test]
fn column_cjk_display_width_alignment() {
    use unicode_width::UnicodeWidthStr;

    let repo = column_branch_repo(&["中文字", "abc"]);
    let out = column_stdout(repo.path(), &["branch", "--column=column"], "200");
    let line = out.lines().next().expect("row");
    // `* main` is padded to the display width of the widest CJK slot + 1; the
    // CJK entry itself starts with its two-space marker.
    let main_start = line.find("* main").expect("main");
    let cjk_start = line.find("中文字").expect("CJK");
    assert_eq!(
        (cjk_start - 2) - main_start,
        UnicodeWidthStr::width("  中文字") + 1,
        "AC8 CJK slot width"
    );
}

/// I698-01 AC5–AC7: `--no-column`, `--column=never` and default stay single-column.
#[test]
fn column_disabled_modes_keep_single_column() {
    let repo = column_branch_repo(&["aa", "bb", "cc"]);
    for args in [
        vec!["branch", "--no-column"],
        vec!["branch", "--column=never"],
        vec!["branch"],
    ] {
        let out = column_stdout(repo.path(), &args, "200");
        let lines: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
        assert_eq!(lines.len(), 4, "{args:?} one branch per line: {out:?}");
        for line in lines {
            assert!(
                !line.trim_end().contains("  b")
                    || line.trim_end().ends_with("bb")
                    || line.trim_end().ends_with("cc")
                    || line.trim_end().contains("aa"),
                "{args:?} single column: {line:?}"
            );
        }
    }
}

/// I698-01 AC1: the exact t3200 `git branch --column` golden at `COLUMNS=81`.
#[test]
fn column_golden_16_branch_columns_81() {
    let repo = create_committed_repo_via_cli();
    for name in [
        "a/b/c", "abc", "bam", "bar", "foo", "j/k", "l", "m/m", "mb", "n", "o/o", "o/p", "q", "r",
        "topic",
    ] {
        assert_cli_success(
            &run_libra_command(&["branch", name], repo.path()),
            "create golden branch",
        );
    }
    let out = column_stdout(repo.path(), &["branch", "--column=column"], "81");
    assert_eq!(
        out,
        "  a/b/c   bam     foo     l     * main    n       o/p     r\n  abc     bar     j/k     m/m     mb      o/o     q       topic\n",
        "AC1 t3200#52 golden"
    );
}

// issues/541 URM-08: branch inherit/startpoint DB errors fail closed.
#[cfg(feature = "storage-sqlite")]
#[test]
fn urm08_branch_startpoint_resolution_error_is_fail_closed() {
    use std::fs;

    use sea_orm::{ConnectionTrait, Database, Statement};

    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], p, &env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &env),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "a@b.c"], p, &env),
        "email",
    );
    fs::write(p.join("a.txt"), "a\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c"], p, &env),
        "commit",
    );
    let oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(
            &["remote", "add", "origin", "https://example.com/r.git"],
            p,
            &env,
        ),
        "remote add",
    );
    let sql = |query: &str| {
        let url = format!(
            "sqlite://{}?mode=rw",
            p.join(".libra").join("libra.db").display()
        );
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                query.to_string(),
            ))
            .await
            .expect("sql");
            db.close().await.ok();
        });
    };
    sql(
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('refs/remotes/origin/main', 'Branch', 'bad-oid', 'origin')",
    );

    let out = run_libra_command_with_env(
        &[
            "branch",
            "--track=inherit",
            "new",
            "refs/remotes/origin/main",
        ],
        p,
        &env,
    );
    assert!(!out.status.success(), "corrupt tracking row must fail");
    let verify = run_libra_command_with_env(&["rev-parse", "--verify", "refs/heads/new"], p, &env);
    assert!(!verify.status.success(), "no branch created");
    let db = fs::read(p.join(".libra").join("libra.db")).unwrap();
    assert!(
        !db.windows(b"refs/heads/new".len())
            .any(|window| window == b"refs/heads/new"),
        "no reflog/branch residue"
    );

    // Reuse the valid oid by replacing the corrupt row.
    sql(&format!(
        "UPDATE reference SET `commit` = '{oid}' WHERE `name` = 'refs/remotes/origin/main' AND `kind` = 'Branch'"
    ));
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "branch",
                "--track=inherit",
                "new",
                "refs/remotes/origin/main",
            ],
            p,
            &env,
        ),
        "valid inherit tracking succeeds",
    );
    let upstream = run_libra_command_with_env(&["config", "branch.new.remote"], p, &env);
    assert_cli_success(&upstream, "read upstream");
    assert_eq!(String::from_utf8_lossy(&upstream.stdout).trim(), "origin");
}

#[test]
fn list_pattern() {
    fn parse_branch_names(stdout: &[u8]) -> HashSet<String> {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.strip_prefix("* ")
                    .or_else(|| line.strip_prefix("  "))
                    .unwrap_or(line)
                    .to_string()
            })
            .collect()
    }

    let repo = tempdir().expect("temp repo");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init repo");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tester"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], p),
        "config user.email",
    );

    fs::write(p.join("f.txt"), "c1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c1");
    assert_cli_success(&run_libra_command(&["commit", "-m", "c1"], p), "commit c1");
    let c1_out = run_libra_command(&["rev-parse", "HEAD"], p);
    assert_cli_success(&c1_out, "rev-parse c1");
    let c1 = String::from_utf8_lossy(&c1_out.stdout).trim().to_string();

    fs::write(p.join("f.txt"), "c2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], p), "add c2");
    assert_cli_success(&run_libra_command(&["commit", "-m", "c2"], p), "commit c2");

    for name in ["feat/a", "feat/b", "fix/c"] {
        assert_cli_success(
            &run_libra_command(&["branch", name], p),
            &format!("create {name}"),
        );
    }
    assert_cli_success(
        &run_libra_command(&["branch", "other", &c1], p),
        "create other at c1",
    );

    // FR fixture: separate local remote repository fetched as origin.
    let remote_repo = tempdir().expect("remote repo");
    let rp = remote_repo.path();
    assert_cli_success(&run_libra_command(&["init"], rp), "init remote");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tester"], rp),
        "remote user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], rp),
        "remote user.email",
    );
    fs::write(rp.join("r.txt"), "remote\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "r.txt"], rp), "remote add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "remote commit"], rp),
        "remote commit",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &rp.to_string_lossy()], p),
        "remote add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");
    // Drop the auto-populated remote HEAD symref so `branch -r` has only `{origin/main}`
    // matching the BR-02 FR fixture precondition.
    assert_cli_success(
        &run_libra_command(&["remote", "set-head", "origin", "-d"], p),
        "remote set-head origin -d",
    );
    let remotes_pre = run_libra_command(&["branch", "-r"], p);
    assert_cli_success(&remotes_pre, "precondition branch -r");
    assert_eq!(
        parse_branch_names(&remotes_pre.stdout),
        HashSet::from(["origin/main".to_string()])
    );

    // AC1: single wildcard pattern with --list.
    let ac1 = run_libra_command(&["branch", "--list", "feat/*"], p);
    assert_cli_success(&ac1, "AC1 branch --list feat/*");
    assert_eq!(
        parse_branch_names(&ac1.stdout),
        HashSet::from(["feat/a".to_string(), "feat/b".to_string()])
    );

    // AC2: multiple wildcard patterns (union).
    let ac2 = run_libra_command(&["branch", "--list", "feat/*", "fix/*"], p);
    assert_cli_success(&ac2, "AC2 branch --list feat/* fix/*");
    assert_eq!(
        parse_branch_names(&ac2.stdout),
        HashSet::from([
            "feat/a".to_string(),
            "feat/b".to_string(),
            "fix/c".to_string()
        ])
    );

    // AC3: -l alias matches --list byte-for-byte.
    let ac3 = run_libra_command(&["branch", "-l", "feat/*"], p);
    assert_cli_success(&ac3, "AC3 branch -l feat/*");
    assert_eq!(ac3.stdout, ac1.stdout);

    // AC4: --list -r matches remote-tracking branches.
    let ac4 = run_libra_command(&["branch", "--list", "-r", "origin/*"], p);
    assert_cli_success(&ac4, "AC4 branch --list -r origin/*");
    assert_eq!(
        parse_branch_names(&ac4.stdout),
        HashSet::from(["origin/main".to_string()])
    );

    // AC5: --list -a matches both local and remote-tracking branches.
    let ac5 = run_libra_command(&["branch", "--list", "-a", "*main"], p);
    assert_cli_success(&ac5, "AC5 branch --list -a *main");
    assert_eq!(
        parse_branch_names(&ac5.stdout),
        HashSet::from(["main".to_string(), "remotes/origin/main".to_string()])
    );

    // AC6: non-matching pattern produces empty stdout and exits 0.
    let ac6 = run_libra_command(&["branch", "--list", "nomatch*"], p);
    assert_cli_success(&ac6, "AC6 branch --list nomatch*");
    assert!(
        ac6.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&ac6.stdout)
    );

    // AC7: without --list, positional arguments still create a branch at start-point.
    assert_cli_success(
        &run_libra_command(&["branch", "newb", "other"], p),
        "AC7 branch newb other",
    );
    let rev_newb = run_libra_command(&["rev-parse", "newb"], p);
    assert_cli_success(&rev_newb, "rev-parse newb");
    let rev_other = run_libra_command(&["rev-parse", "other"], p);
    assert_cli_success(&rev_other, "rev-parse other");
    let newb_oid = String::from_utf8_lossy(&rev_newb.stdout).trim().to_string();
    let other_oid = String::from_utf8_lossy(&rev_other.stdout)
        .trim()
        .to_string();
    assert_eq!(newb_oid.len(), 40);
    assert!(newb_oid.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(newb_oid, other_oid);
    assert_eq!(newb_oid, c1);

    // AC8: repo T (t3203 shape) with --list -v 'branch*'.
    let repo_t = tempdir().expect("repo T");
    let pt = repo_t.path();
    assert_cli_success(&run_libra_command(&["init"], pt), "init repo T");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tester"], pt),
        "repo T user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], pt),
        "repo T user.email",
    );
    fs::write(pt.join("a.txt"), "one\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], pt), "repo T add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one"], pt),
        "repo T commit one",
    );
    let one_out = run_libra_command(&["rev-parse", "HEAD"], pt);
    assert_cli_success(&one_out, "repo T rev-parse one");
    let one_oid = String::from_utf8_lossy(&one_out.stdout).trim().to_string();

    fs::write(pt.join("a.txt"), "two\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], pt), "repo T add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two"], pt),
        "repo T commit two",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-one"], pt),
        "create branch-one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-two", &one_oid], pt),
        "create branch-two",
    );

    let ac8 = run_libra_command(&["branch", "--list", "-v", "branch*"], pt);
    assert_cli_success(&ac8, "AC8 branch --list -v branch*");
    let subjects: Vec<String> = String::from_utf8_lossy(&ac8.stdout)
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| line.split_whitespace().last().unwrap_or("").to_string())
        .collect();
    assert_eq!(subjects, vec!["two".to_string(), "one".to_string()]);
}

// ===========================================================================
// BR-03 (#680): color.branch.{current,local,remote} slot coloring
// ===========================================================================

fn setup_br03_color_fixture() -> (tempfile::TempDir, tempfile::TempDir) {
    let repo = tempdir().expect("br03 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("a.txt"), "one\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );

    let remote_parent = tempdir().expect("br03 remote parent");
    let remote_path = remote_parent.path().join("origin");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &root.to_string_lossy(),
                &remote_path.to_string_lossy(),
            ],
            remote_parent.path(),
        ),
        "clone origin",
    );

    assert_cli_success(&run_libra_command(&["branch", "x"], root), "branch x");
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", &remote_path.to_string_lossy()],
            root,
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], root),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "set-head", "origin", "-d"], root),
        "remote set-head origin -d",
    );

    let remotes_pre = run_libra_command(&["branch", "-r"], root);
    assert_cli_success(&remotes_pre, "precondition branch -r");
    let remote_names: std::collections::HashSet<String> =
        String::from_utf8_lossy(&remotes_pre.stdout)
            .lines()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect();
    assert_eq!(
        remote_names,
        std::collections::HashSet::from(["origin/main".to_string()])
    );
    let rev_remote = libra_stdout(&["rev-parse", "origin/main"], root);
    let rev_main = libra_stdout(&["rev-parse", "main"], root);
    assert_eq!(rev_remote.trim(), rev_main.trim());

    (repo, remote_parent)
}

#[test]
fn color_branch_default_slots_match_git() {
    let (repo, _remote) = setup_br03_color_fixture();
    let out = run_libra_command(&["branch", "--color=always", "-a"], repo.path());
    assert_cli_success(&out, "branch --color=always -a");
    assert_eq!(
        out.stdout,
        b"* \x1b[32mmain\x1b[m\n  x\x1b[m\n  \x1b[31mremotes/origin/main\x1b[m\n",
        "actual stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn color_branch_custom_slots() {
    // AC2: color.branch.current=cyan
    {
        let (repo, _remote) = setup_br03_color_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "color.branch.current", "cyan"], root),
            "set color.branch.current",
        );
        let out = run_libra_command(&["branch", "--color=always"], root);
        assert_cli_success(&out, "branch --color=always (current=cyan)");
        let matches = out
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| *line == b"* \x1b[36mmain\x1b[m")
            .count();
        assert_eq!(
            matches,
            1,
            "AC2 stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // AC3: color.branch.local=blue
    {
        let (repo, _remote) = setup_br03_color_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "color.branch.local", "blue"], root),
            "set color.branch.local",
        );
        let out = run_libra_command(&["branch", "--color=always"], root);
        assert_cli_success(&out, "branch --color=always (local=blue)");
        let matches = out
            .stdout
            .split(|b| *b == b'\n')
            .filter(|line| *line == b"  \x1b[34mx\x1b[m")
            .count();
        assert_eq!(
            matches,
            1,
            "AC3 stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    // AC4: color.branch.remote=yellow
    {
        let (repo, _remote) = setup_br03_color_fixture();
        let root = repo.path();
        assert_cli_success(
            &run_libra_command(&["config", "color.branch.remote", "yellow"], root),
            "set color.branch.remote",
        );
        let out = run_libra_command(&["branch", "--color=always", "-r"], root);
        assert_cli_success(&out, "branch --color=always -r (remote=yellow)");
        assert_eq!(
            out.stdout,
            b"  \x1b[33morigin/main\x1b[m\n",
            "AC4 stdout: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
    }
}

#[test]
fn color_branch_verbose_all_layout() {
    let (repo, _remote) = setup_br03_color_fixture();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.current", "cyan"], root),
        "set color.branch.current",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.local", "blue"], root),
        "set color.branch.local",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.remote", "yellow"], root),
        "set color.branch.remote",
    );

    let short = libra_stdout(&["rev-parse", "--short", "HEAD"], root)
        .trim()
        .to_string();
    let out = run_libra_command(&["branch", "--color=always", "-v", "-a"], root);
    assert_cli_success(&out, "branch --color=always -v -a");
    let expected = format!(
        "* \x1b[36mmain               \x1b[m {short} one\n  \x1b[34mx                  \x1b[m {short} one\n  \x1b[33mremotes/origin/main\x1b[m {short} one\n"
    );
    assert_eq!(
        out.stdout,
        expected.as_bytes(),
        "AC5 stdout: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn color_branch_never_and_pipe_no_ansi() {
    let (repo, _remote) = setup_br03_color_fixture();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.current", "cyan"], root),
        "set color.branch.current",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.local", "blue"], root),
        "set color.branch.local",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.remote", "yellow"], root),
        "set color.branch.remote",
    );

    // AC6: --color=never produces no ANSI escapes.
    let never = run_libra_command(&["branch", "--color=never", "-v", "-a"], root);
    assert_cli_success(&never, "branch --color=never -v -a");
    assert!(
        !never.stdout.contains(&0x1b),
        "AC6 expected NOESC, got: {:?}",
        String::from_utf8_lossy(&never.stdout)
    );

    // AC7: piped stdout without --color produces no ANSI escapes.
    let piped = run_libra_command(&["branch", "-v", "-a"], root);
    assert_cli_success(&piped, "branch -v -a (piped)");
    assert!(
        !piped.stdout.contains(&0x1b),
        "AC7 expected NOESC, got: {:?}",
        String::from_utf8_lossy(&piped.stdout)
    );
}

// ===========================================================================
// BR-04 (#681): `--set-upstream-to=refs/heads/<branch>` & self-tracking warning
// ===========================================================================

fn br04_repo_snap(
    repo_root: &std::path::Path,
) -> (Vec<String>, Vec<String>, Vec<String>, Vec<String>) {
    let storage_dir = repo_root.join(".libra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime for br04 snap");
    runtime.block_on(async {
        let git_store = libra::storage::runtime::open_git_store_read_only(&storage_dir)
            .await
            .expect("open git store read-only");
        let mut refs: Vec<String> = git_store
            .list_refs(None)
            .await
            .expect("list refs")
            .into_iter()
            .map(|r| format!("{r:?}"))
            .collect();
        refs.sort();

        let mut reflogs: Vec<String> = git_store
            .list_all_reflogs()
            .await
            .expect("list reflogs")
            .into_iter()
            .map(|r| format!("{r:?}"))
            .collect();
        reflogs.sort();

        let config_store = libra::storage::runtime::open_repo_config_store_read_only(&storage_dir)
            .await
            .expect("open config store read-only");
        let mut configs: Vec<String> = config_store
            .list_all()
            .await
            .expect("list config entries")
            .into_iter()
            .map(|c| format!("{c:?}"))
            .collect();
        configs.sort();

        let meta_store = libra::storage::runtime::open_repo_metadata_store_read_only(&storage_dir)
            .await
            .expect("open metadata store read-only");
        let mut metadata: Vec<String> = meta_store
            .list_metadata_scope("branch")
            .await
            .expect("list branch metadata")
            .into_iter()
            .map(|m| format!("{m:?}"))
            .collect();
        metadata.sort();

        (refs, reflogs, configs, metadata)
    })
}

#[test]
fn set_upstream_refs_heads() {
    // AC1 & AC2: `libra branch --set-upstream-to=refs/heads/other` writes
    // `branch.main.remote=.` and `branch.main.merge=refs/heads/other`.
    let repo_pos = create_committed_repo_via_cli();
    let p_pos = repo_pos.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], p_pos),
        "branch other",
    );
    let set_out = run_libra_command(&["branch", "--set-upstream-to=refs/heads/other"], p_pos);
    assert_eq!(
        set_out.status.code(),
        Some(0),
        "AC1/AC2 command failed: {}",
        String::from_utf8_lossy(&set_out.stderr)
    );
    let remote_val = run_libra_command(&["config", "get", "branch.main.remote"], p_pos);
    assert_cli_success(&remote_val, "config get branch.main.remote");
    assert_eq!(
        String::from_utf8_lossy(&remote_val.stdout).trim(),
        ".",
        "AC1: branch.main.remote must be '.'"
    );
    let merge_val = run_libra_command(&["config", "get", "branch.main.merge"], p_pos);
    assert_cli_success(&merge_val, "config get branch.main.merge");
    assert_eq!(
        String::from_utf8_lossy(&merge_val.stdout).trim(),
        "refs/heads/other",
        "AC2: branch.main.merge must be 'refs/heads/other'"
    );

    // AC3–AC6: self-tracking via `refs/heads/main` and short `main` both emit
    // `warning: not setting branch 'main' as its own upstream`, exit 0, and
    // leave SNAP (including pre-configured upstream values) unchanged.
    let repo_self = create_committed_repo_via_cli();
    let p_self = repo_self.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], p_self),
        "branch other",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], p_self),
        "preset branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/keep"], p_self),
        "preset branch.main.merge",
    );

    // AC3 & AC5: qualified `refs/heads/main`
    let before_ac3 = br04_repo_snap(p_self);
    let self_qualified =
        run_libra_command(&["branch", "--set-upstream-to=refs/heads/main"], p_self);
    assert_eq!(
        self_qualified.status.code(),
        Some(0),
        "AC3 exit code must be 0, stderr={}",
        String::from_utf8_lossy(&self_qualified.stderr)
    );
    let stderr_ac3 = String::from_utf8_lossy(&self_qualified.stderr);
    assert!(
        stderr_ac3.contains("warning: not setting branch 'main' as its own upstream"),
        "AC3 expected self-tracking warning, got: {stderr_ac3}"
    );
    let after_ac3 = br04_repo_snap(p_self);
    assert_eq!(before_ac3, after_ac3, "AC5: SNAP must stay unchanged");

    // AC4 & AC6: short name `main`
    let before_ac4 = br04_repo_snap(p_self);
    let self_short = run_libra_command(&["branch", "--set-upstream-to=main"], p_self);
    assert_eq!(
        self_short.status.code(),
        Some(0),
        "AC4 exit code must be 0, stderr={}",
        String::from_utf8_lossy(&self_short.stderr)
    );
    let stderr_ac4 = String::from_utf8_lossy(&self_short.stderr);
    assert!(
        stderr_ac4.contains("warning: not setting branch 'main' as its own upstream"),
        "AC4 expected self-tracking warning, got: {stderr_ac4}"
    );
    let after_ac4 = br04_repo_snap(p_self);
    assert_eq!(before_ac4, after_ac4, "AC6: SNAP must stay unchanged");
}

// ===========================================================================
// BR-05 (#682): `--unset-upstream` error when branch has no upstream config
// ===========================================================================

fn br05_config_entries(repo_root: &std::path::Path) -> Vec<(String, String)> {
    let storage_dir = repo_root.join(".libra");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build runtime for br05 config entries");
    runtime.block_on(async {
        let config_store = libra::storage::runtime::open_repo_config_store_read_only(&storage_dir)
            .await
            .expect("open config store read-only");
        let mut entries: Vec<(String, String)> = config_store
            .list_all()
            .await
            .expect("list config entries")
            .into_iter()
            .map(|c| (c.key, c.value))
            .collect();
        entries.sort();
        entries
    })
}

#[test]
fn unset_upstream_without_config() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "branch other",
    );

    // AC1, AC2, AC4: current branch `main` with no upstream config exits 128,
    // emits `branch 'main' has no upstream information`, and leaves SNAP unchanged.
    let before_main = br04_repo_snap(root);
    let out_main = run_libra_command(&["branch", "--unset-upstream"], root);
    assert_eq!(
        out_main.status.code(),
        Some(128),
        "AC1: expected exit 128, stderr={}",
        String::from_utf8_lossy(&out_main.stderr)
    );
    let stderr_main = String::from_utf8_lossy(&out_main.stderr);
    assert!(
        stderr_main.contains("branch 'main' has no upstream information"),
        "AC2: unexpected stderr: {stderr_main}"
    );
    let after_main = br04_repo_snap(root);
    assert_eq!(before_main, after_main, "AC4: SNAP must stay unchanged");

    // AC3, AC5: named branch `other` with no upstream config fails with
    // `branch 'other' has no upstream information` and leaves SNAP unchanged.
    let before_other = br04_repo_snap(root);
    let out_other = run_libra_command(&["branch", "--unset-upstream", "other"], root);
    assert_eq!(
        out_other.status.code(),
        Some(128),
        "AC3: expected exit 128, stderr={}",
        String::from_utf8_lossy(&out_other.stderr)
    );
    let stderr_other = String::from_utf8_lossy(&out_other.stderr);
    assert!(
        stderr_other.contains("branch 'other' has no upstream information"),
        "AC3: unexpected stderr: {stderr_other}"
    );
    let after_other = br04_repo_snap(root);
    assert_eq!(before_other, after_other, "AC5: SNAP must stay unchanged");
}

#[test]
fn unset_upstream_with_config_succeeds() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], root),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/main"], root),
        "set branch.main.merge",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.description", "keep"], root),
        "set branch.main.description",
    );

    let (before_refs, before_reflogs, _, before_meta) = br04_repo_snap(root);
    let before_cfg = br05_config_entries(root);

    let out = run_libra_command(&["branch", "--unset-upstream"], root);
    assert_eq!(
        out.status.code(),
        Some(0),
        "AC6: expected exit 0, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let (after_refs, after_reflogs, _, after_meta) = br04_repo_snap(root);
    let after_cfg = br05_config_entries(root);

    // AC6: zero rows for `branch.main.remote` and `branch.main.merge`.
    let remaining_upstream = after_cfg
        .iter()
        .filter(|(k, _)| k == "branch.main.remote" || k == "branch.main.merge")
        .count();
    assert_eq!(
        remaining_upstream, 0,
        "AC6: upstream keys must be removed, got: {after_cfg:?}"
    );

    // AC7: SNAP differs ONLY by those two config rows (`branch.main.description` preserved).
    let expected_cfg: Vec<(String, String)> = before_cfg
        .into_iter()
        .filter(|(k, _)| k != "branch.main.remote" && k != "branch.main.merge")
        .collect();
    assert_eq!(
        after_cfg, expected_cfg,
        "AC7: only branch.main.remote and branch.main.merge should change"
    );
    assert!(
        after_cfg
            .iter()
            .any(|(k, v)| k == "branch.main.description" && v == "keep"),
        "AC7: branch.main.description must be preserved"
    );
    assert_eq!(before_refs, after_refs, "AC7: refs unchanged");
    assert_eq!(before_reflogs, after_reflogs, "AC7: reflogs unchanged");
    assert_eq!(before_meta, after_meta, "AC7: metadata unchanged");
}

// ---------------------------------------------------------------------------
// BR-06 (plan-20261117-branch.md / #684): branch -f @{upstream} interpretation
// ---------------------------------------------------------------------------

#[test]
fn branch_upstream_name_interpretation() {
    let repo = tempdir().expect("create FU repo");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "up"], root), "create up");

    fs::write(root.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "two"], root), "create two");

    // Local upstream: main -> up.
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "."], root),
        "set local remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/up"], root),
        "set local merge",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c1,
        "precondition: up starts at c1"
    );

    // AC3: `branch -f @{upstream} two` moves local upstream branch `up` to `two`.
    let ac3 = run_libra_command(&["branch", "-f", "@{upstream}", "two"], root);
    assert_cli_success(&ac3, "AC3 branch -f @{upstream} two");
    let up_after = run_libra_command(&["rev-parse", "up"], root);
    assert_cli_success(&up_after, "rev-parse up after AC3");
    assert_eq!(String::from_utf8_lossy(&up_after.stdout).trim(), c2);

    // AC4: remote-tracking upstream (`origin/x` via FR remote fetch) must fail
    // non-zero and leave SNAP unchanged.
    let remote_repo = tempdir().expect("create FR remote repo");
    let rp = remote_repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "x"], rp),
        "init remote repo on branch x",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], rp),
        "remote user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], rp),
        "remote user.email",
    );
    fs::write(rp.join("r.txt"), "remote\n").expect("write remote file");
    assert_cli_success(&run_libra_command(&["add", "r.txt"], rp), "remote add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "remote commit", "--no-verify"], rp),
        "remote commit",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &rp.to_string_lossy()], root),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], root),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], root),
        "set remote origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/x"], root),
        "set remote merge x",
    );
    let snap_before = br04_repo_snap(root);
    let ac4 = run_libra_command(&["branch", "-f", "@{upstream}", "two"], root);
    assert!(
        !ac4.status.success(),
        "AC4: branch -f @{{upstream}} must fail when upstream is a remote-tracking branch"
    );
    let snap_after = br04_repo_snap(root);
    assert_eq!(
        snap_before, snap_after,
        "AC4: repository snapshot must be unchanged after refusal"
    );
}

// ---------------------------------------------------------------------------
// I675-01 (issues/675.md): force rename (`branch -M` and `branch -m -f`)
// ---------------------------------------------------------------------------

fn i675_committed_repo(initial_branch: &str) -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("create I675 repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", initial_branch], root),
        "init repo",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );
    fs::write(root.join("f.txt"), "one\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "src"], root),
        "create src",
    );
    fs::write(root.join("f.txt"), "two\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], root),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "dst", &c1], root),
        "create dst",
    );
    (repo, c1, c2)
}

#[test]
fn branch_uppercase_move_renames_current_675() {
    let (repo, _, c2) = i675_committed_repo("main");
    let root = repo.path();
    let out = run_libra_command(&["branch", "-M", "renamed"], root);
    assert_cli_success(&out, "branch -M renamed");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "renamed"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "renamed"], root).stdout).trim(),
        c2
    );
}

#[test]
fn branch_uppercase_move_renames_named_675() {
    let (repo, _, c2) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let out = run_libra_command(&["branch", "-M", "src", "dst"], root);
    assert_cli_success(&out, "branch -M src dst");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "dst"], root).stdout).trim(),
        c2
    );
}

#[test]
fn branch_move_force_renames_named_675() {
    let (repo, _, c2) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let out = run_libra_command(&["branch", "-m", "-f", "src", "dst"], root);
    assert_cli_success(&out, "branch -m -f src dst");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "dst"], root).stdout).trim(),
        c2
    );
}

#[test]
fn branch_force_rename_moves_source_tip_675() {
    let (repo, c1, c2) = i675_committed_repo("main");
    let root = repo.path();
    assert_ne!(c1, c2);
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let out = run_libra_command(&["branch", "-M", "src", "dst"], root);
    assert_cli_success(&out, "branch -M src dst");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "dst"], root).stdout).trim(),
        c2
    );
}

#[test]
fn branch_force_rename_removes_source_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["branch", "-M", "src", "dst"], root),
        "branch -M src dst",
    );
    let check = run_libra_command(&["rev-parse", "--verify", "refs/heads/src"], root);
    assert!(!check.status.success(), "source branch must be deleted");
}

#[test]
fn branch_force_rename_moves_current_head_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    // Currently on `src`; force-renaming onto existing `dst` moves HEAD to `dst`.
    assert_cli_success(
        &run_libra_command(&["branch", "-M", "dst"], root),
        "branch -M dst while on src",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "dst"
    );
}

#[test]
fn branch_force_rename_creates_missing_main_675() {
    let (repo, c1, _) = i675_committed_repo("master");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "master"], root),
        "switch master",
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/main"], root)
            .status
            .success(),
        "precondition: main does not exist"
    );
    let out = run_libra_command(&["branch", "-M", "main"], root);
    assert_cli_success(&out, "branch -M main from master");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        c1
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "main"
    );
}

#[test]
fn branch_rename_existing_main_requires_force_1257() {
    let (repo, c1, c2) = i675_committed_repo("main");
    let root = repo.path();
    let out = run_libra_command(&["branch", "-m", "src", "main"], root);
    assert!(
        !out.status.success(),
        "plain -m must refuse an existing main"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "stderr={stderr}");
    assert!(
        !stderr.contains("the 'main' branch is locked"),
        "stderr={stderr}"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        c1
    );

    assert_cli_success(
        &run_libra_command(&["branch", "-M", "src", "main"], root),
        "branch -M src main",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "main"], root).stdout).trim(),
        c2
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/src"], root)
            .status
            .success()
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "main"
    );
}

#[cfg(debug_assertions)]
fn competing_creator_tip(
    root: &std::path::Path,
    backend: &str,
    preexisting_target: bool,
    name: &str,
) -> String {
    let output = run_libra_command_with_env(
        &["rev-parse", name],
        root,
        &[("LIBRA_STORAGE_BACKEND", backend)],
    );
    assert_cli_success(
        &output,
        &format!("resolve {name} tip: backend={backend} preexisting_target={preexisting_target}"),
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

#[cfg(debug_assertions)]
fn setup_competing_creator(
    root: &std::path::Path,
    backend: &str,
    preexisting_target: bool,
) -> (String, String) {
    let case = format!("backend={backend} preexisting_target={preexisting_target}");
    let backend_env = [("LIBRA_STORAGE_BACKEND", backend)];
    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &backend_env),
        &format!("init competing-creator repo: {case}"),
    );
    for (key, value) in [
        ("user.name", "Test User"),
        ("user.email", "test@example.com"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", key, value], root, &backend_env),
            &format!("configure {key}: {case}"),
        );
    }
    fs::write(root.join("tracked.txt"), "base\n")
        .unwrap_or_else(|error| panic!("write base: {case}: {error}"));
    assert_cli_success(
        &run_libra_command_with_env(&["add", "tracked.txt"], root, &backend_env),
        &format!("add base: {case}"),
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "base", "--no-verify"], root, &backend_env),
        &format!("commit base: {case}"),
    );
    let main_before = competing_creator_tip(root, backend, preexisting_target, "main");
    if preexisting_target {
        assert_cli_success(
            &run_libra_command_with_env(
                &["branch", "--create-reflog", "raced", "main"],
                root,
                &backend_env,
            ),
            &format!("create preexisting race target: {case}"),
        );
    }

    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "competitor"], root, &backend_env),
        &format!("create competitor: {case}"),
    );
    fs::write(root.join("tracked.txt"), "competitor\n")
        .unwrap_or_else(|error| panic!("write competitor: {case}: {error}"));
    assert_cli_success(
        &run_libra_command_with_env(&["add", "tracked.txt"], root, &backend_env),
        &format!("add competitor: {case}"),
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "competitor", "--no-verify"],
            root,
            &backend_env,
        ),
        &format!("commit competitor: {case}"),
    );
    let competing_oid = competing_creator_tip(root, backend, preexisting_target, "competitor");
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], root, &backend_env),
        &format!("return to main: {case}"),
    );
    (main_before, competing_oid)
}

#[cfg(debug_assertions)]
fn assert_force_create_competing_creator_race(
    backend: &str,
    preexisting_target: bool,
    operation: &str,
    args: &[&str],
) {
    let case = format!("backend={backend} preexisting_target={preexisting_target}");
    let repo = tempdir().unwrap_or_else(|error| {
        panic!("create {operation} competing-creator repo: {case}: {error}")
    });
    let root = repo.path();
    let (main_before, competing_oid) = setup_competing_creator(root, backend, preexisting_target);
    let backend_env = [("LIBRA_STORAGE_BACKEND", backend)];

    for (key, value) in [
        ("branch.raced.remote", "upstream"),
        ("branch.raced.keep", "dst-only"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", key, value], root, &backend_env),
            &format!("configure {key} before {operation}: {case}"),
        );
    }
    if preexisting_target {
        for (key, value) in [("owner", "bob"), ("tier", "prod")] {
            assert_cli_success(
                &run_libra_command_with_env(
                    &["metadata", "set", "--branch", "raced", key, value],
                    root,
                    &backend_env,
                ),
                &format!("set raced metadata {key} before {operation}: {case}"),
            );
        }
    }

    let read_config = |key: &str| -> String {
        let output = run_libra_command_with_env(&["config", "get", key], root, &backend_env);
        assert_cli_success(
            &output,
            &format!("config get {key} for {operation}: {case}"),
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let read_reflog = || -> Vec<serde_json::Value> {
        let output = run_libra_command_with_env(
            &["--json", "reflog", "show", "refs/heads/raced"],
            root,
            &backend_env,
        );
        assert_cli_success(
            &output,
            &format!("reflog show raced for {operation}: {case}"),
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("parse raced reflog json: {case}: {error}"));
        parsed["data"]["entries"]
            .as_array()
            .unwrap_or_else(|| panic!("raced reflog entries must be an array: {case}"))
            .clone()
    };
    let read_metadata = || -> serde_json::Value {
        let output = run_libra_command_with_env(
            &["--json", "metadata", "list", "--branch", "raced"],
            root,
            &backend_env,
        );
        assert_cli_success(
            &output,
            &format!("metadata list raced for {operation}: {case}"),
        );
        let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("parse raced metadata json: {case}: {error}"));
        parsed["data"].clone()
    };

    let remote_before = read_config("branch.raced.remote");
    let keep_before = read_config("branch.raced.keep");
    let reflog_before = preexisting_target.then(&read_reflog);
    let metadata_before = preexisting_target.then(&read_metadata);

    let output = run_libra_command_with_env(
        args,
        root,
        &[
            ("LIBRA_STORAGE_BACKEND", backend),
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_CREATE_RACE_OID", competing_oid.as_str()),
        ],
    );
    assert!(
        !output.status.success(),
        "{operation} must lose the race: {case}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("concurrent modification"),
        "{operation}: {case} stderr={stderr}"
    );
    assert!(
        stderr.contains("LBR-IO-002"),
        "{operation}: {case} stderr={stderr}"
    );
    assert!(
        !stderr.contains("already exists"),
        "{operation}: {case} stderr={stderr}"
    );

    assert_eq!(
        competing_creator_tip(root, backend, preexisting_target, "raced"),
        competing_oid,
        "{operation} must preserve the competing tip: {case}"
    );
    assert_eq!(
        competing_creator_tip(root, backend, preexisting_target, "main"),
        main_before,
        "{operation} must preserve the main tip: {case}"
    );
    let current = run_libra_command_with_env(&["branch", "--show-current"], root, &backend_env);
    assert_cli_success(
        &current,
        &format!("show current HEAD after {operation}: {case}"),
    );
    assert_eq!(
        String::from_utf8_lossy(&current.stdout).trim(),
        "main",
        "{operation} must preserve HEAD: {case}"
    );

    assert_eq!(
        read_config("branch.raced.remote"),
        remote_before,
        "{operation} must preserve branch.raced.remote: {case}"
    );
    assert_eq!(
        read_config("branch.raced.keep"),
        keep_before,
        "{operation} must preserve branch.raced.keep: {case}"
    );
    if let Some(before) = reflog_before {
        assert_eq!(
            read_reflog(),
            before,
            "{operation} must preserve the raced reflog: {case}"
        );
    } else {
        assert!(
            read_reflog().is_empty(),
            "{operation} must not commit a reflog for a missing raced target: {case}"
        );
    }
    if let Some(before) = metadata_before {
        assert_eq!(
            read_metadata(),
            before,
            "{operation} must preserve raced metadata: {case}"
        );
    } else {
        assert_eq!(
            read_metadata()["entries"].as_array().map(Vec::len),
            Some(0),
            "{operation} must not commit metadata for a missing raced target: {case}"
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn branch_create_preserves_competing_creator_tip_1257() {
    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    let backends = ["sqlite", "redb"];
    #[cfg(all(not(feature = "storage-sqlite"), feature = "storage-redb"))]
    let backends = ["redb"];
    #[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
    let backends = ["sqlite"];

    for backend in backends {
        let preexisting_target = false;
        let case = format!("backend={backend} preexisting_target={preexisting_target}");
        let repo = tempdir()
            .unwrap_or_else(|error| panic!("create competing-creator repo: {case}: {error}"));
        let root = repo.path();
        let (main_before, competing_oid) =
            setup_competing_creator(root, backend, preexisting_target);

        let output = run_libra_command_with_env(
            &["branch", "raced", "main"],
            root,
            &[
                ("LIBRA_STORAGE_BACKEND", backend),
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_BRANCH_CREATE_RACE_OID", competing_oid.as_str()),
            ],
        );
        assert!(!output.status.success(), "second creator must lose: {case}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("already exists"), "{case} stderr={stderr}");
        assert!(
            stderr.contains("LBR-CONFLICT-002"),
            "{case} stderr={stderr}"
        );
        assert!(!stderr.contains("LBR-IO-002"), "{case} stderr={stderr}");
        assert_eq!(
            competing_creator_tip(root, backend, preexisting_target, "raced"),
            competing_oid,
            "competing tip must be preserved: {case}"
        );
        assert_eq!(
            competing_creator_tip(root, backend, preexisting_target, "main"),
            main_before,
            "main tip must be preserved: {case}"
        );
        let current = run_libra_command_with_env(
            &["branch", "--show-current"],
            root,
            &[("LIBRA_STORAGE_BACKEND", backend)],
        );
        assert_cli_success(&current, &format!("show current HEAD: {case}"));
        assert_eq!(
            String::from_utf8_lossy(&current.stdout).trim(),
            "main",
            "HEAD must remain main: {case}"
        );
    }
}

#[cfg(debug_assertions)]
#[test]
fn branch_force_create_preserves_competing_creator_tip_1257() {
    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    let backends = ["sqlite", "redb"];
    #[cfg(all(not(feature = "storage-sqlite"), feature = "storage-redb"))]
    let backends = ["redb"];
    #[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
    let backends = ["sqlite"];

    for backend in backends {
        for preexisting_target in [false, true] {
            assert_force_create_competing_creator_race(
                backend,
                preexisting_target,
                "branch -f",
                &["branch", "-f", "raced", "main"],
            );
        }
    }
}

#[cfg(debug_assertions)]
#[test]
fn switch_force_create_preserves_competing_creator_tip_1257() {
    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    let backends = ["sqlite", "redb"];
    #[cfg(all(not(feature = "storage-sqlite"), feature = "storage-redb"))]
    let backends = ["redb"];
    #[cfg(all(feature = "storage-sqlite", not(feature = "storage-redb")))]
    let backends = ["sqlite"];

    for backend in backends {
        for preexisting_target in [false, true] {
            assert_force_create_competing_creator_race(
                backend,
                preexisting_target,
                "switch -C",
                &["switch", "-C", "raced", "main"],
            );
        }
    }
}

#[test]
fn branch_create_and_copy_main_like_an_ordinary_branch_1257() {
    let (repo, c1, c2) = i675_committed_repo("master");
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "main", &c1], root),
        "create missing main",
    );
    let duplicate = run_libra_command(&["branch", "main", &c2], root);
    assert!(
        !duplicate.status.success(),
        "existing main must require force"
    );
    assert!(
        !String::from_utf8_lossy(&duplicate.stderr).contains("the 'main' branch is locked"),
        "stderr={}",
        String::from_utf8_lossy(&duplicate.stderr)
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "main", &c2], root),
        "force reset non-current main",
    );
    assert_eq!(branch_tip(root, "main"), c2);
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "main", &c1], root),
        "restore main to a distinct copy destination",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "-c", "main", "copied-main"], root),
        "copy from main",
    );
    assert_eq!(branch_tip(root, "copied-main"), c1);
    assert!(
        !run_libra_command(&["branch", "-c", "src", "main"], root)
            .status
            .success()
    );
    assert_eq!(branch_tip(root, "main"), c1);
    assert_cli_success(
        &run_libra_command(&["branch", "-C", "src", "main"], root),
        "force copy onto non-current main",
    );
    assert_eq!(branch_tip(root, "main"), c2);
    assert_eq!(branch_tip(root, "src"), c2);
    assert_cli_success(
        &run_libra_command(&["branch", "-c", "main", "copied-again"], root),
        "copy overwritten main",
    );
    assert_eq!(branch_tip(root, "copied-again"), c2);
}

#[test]
fn branch_force_update_refuses_main_in_other_worktree_1257() {
    let (repo, c1, c2) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-main", "main"], root),
        "attach main in a linked worktree",
    );

    for args in [
        vec!["branch", "-f", "main", &c2],
        vec!["branch", "-C", "src", "main"],
    ] {
        let output = run_libra_command(&args, root);
        assert!(!output.status.success(), "{} must fail", args.join(" "));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("checked out at worktree"), "{stderr}");
        assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");
        assert_eq!(branch_tip(root, "main"), c1);
        assert_eq!(branch_tip(root, "src"), c2);
    }
}

fn assert_branch_operation_refuses_unborn_destination_in_other_worktree(
    repo: tempfile::TempDir,
    args: &[&str],
) {
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "src"], root),
        "create source branch",
    );
    let source_before = branch_tip(root, "src");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-unborn", "main"], root),
        "attach main in a linked worktree",
    );
    let linked = root.join(".libra/worktree/linked/wt-unborn");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "topic"], &linked),
        "make linked HEAD unborn on topic",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "src",
        "linked orphan setup must not move the main worktree HEAD"
    );
    let linked_head = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], &linked);
    assert_cli_success(&linked_head, "read linked unborn HEAD before operation");
    assert_eq!(
        String::from_utf8_lossy(&linked_head.stdout).trim(),
        "refs/heads/topic"
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root)
            .status
            .success(),
        "precondition: destination ref is absent"
    );

    let output = run_libra_command(args, root);
    assert!(
        !output.status.success(),
        "{} must refuse occupied unborn topic",
        args.join(" ")
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("checked out at worktree"), "{stderr}");
    assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");
    assert_eq!(branch_tip(root, "src"), source_before);
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root)
            .status
            .success(),
        "refusal must not materialize the unborn destination"
    );
    let linked_head = run_libra_command(&["rev-parse", "--symbolic-full-name", "HEAD"], &linked);
    assert_cli_success(&linked_head, "read linked unborn HEAD");
    assert_eq!(
        String::from_utf8_lossy(&linked_head.stdout).trim(),
        "refs/heads/topic"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["branch", "--show-current"], root).stdout)
            .trim(),
        "src"
    );
}

#[test]
fn branch_rename_refuses_unborn_destination_in_other_worktree_1257() {
    assert_branch_operation_refuses_unborn_destination_in_other_worktree(
        create_committed_repo_via_cli(),
        &["branch", "-m", "src", "topic"],
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn branch_rename_refuses_unborn_destination_in_other_worktree_sqlite_1257() {
    assert_branch_operation_refuses_unborn_destination_in_other_worktree(
        create_committed_sqlite_repo_via_cli(),
        &["branch", "-m", "src", "topic"],
    );
}

#[test]
fn branch_copy_refuses_unborn_destination_in_other_worktree_1257() {
    assert_branch_operation_refuses_unborn_destination_in_other_worktree(
        create_committed_repo_via_cli(),
        &["branch", "-c", "src", "topic"],
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn branch_copy_refuses_unborn_destination_in_other_worktree_sqlite_1257() {
    assert_branch_operation_refuses_unborn_destination_in_other_worktree(
        create_committed_sqlite_repo_via_cli(),
        &["branch", "-c", "src", "topic"],
    );
}

#[test]
fn branch_force_rename_refuses_ai_source_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    let out = run_libra_command(&["branch", "-M", "intent", "renamed"], root);
    assert!(
        !out.status.success(),
        "must refuse renaming AI branch source"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "stderr={stderr}");
}

#[test]
fn branch_force_rename_refuses_ai_destination_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    let out = run_libra_command(&["branch", "-M", "src", "intent"], root);
    assert!(!out.status.success(), "must refuse AI branch destination");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "stderr={stderr}");
    assert!(
        run_libra_command(&["rev-parse", "--verify", "refs/heads/src"], root)
            .status
            .success(),
        "src must remain intact"
    );
}

#[test]
fn branch_force_rename_refuses_other_worktree_target_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-src", "src"], root),
        "add worktree for src",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-dst", "dst"], root),
        "add worktree for dst",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "free-src", "HEAD"], root),
        "create free-src",
    );

    // Refuses when source is checked out in another worktree.
    let src_refused = run_libra_command(&["branch", "-M", "src", "unused"], root);
    assert!(
        !src_refused.status.success(),
        "must refuse source in other worktree"
    );
    assert!(
        String::from_utf8_lossy(&src_refused.stderr).contains("checked out at worktree"),
        "stderr={}",
        String::from_utf8_lossy(&src_refused.stderr)
    );

    // Refuses when overwritten destination is checked out in another worktree.
    let dst_refused = run_libra_command(&["branch", "-M", "free-src", "dst"], root);
    assert!(
        !dst_refused.status.success(),
        "must refuse destination in other worktree"
    );
    assert!(
        String::from_utf8_lossy(&dst_refused.stderr).contains("checked out at worktree"),
        "stderr={}",
        String::from_utf8_lossy(&dst_refused.stderr)
    );
}

#[test]
fn branch_force_rename_worktree_refusal_is_atomic_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-src", "src"], root),
        "add worktree for src",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "wt-dst", "dst"], root),
        "add worktree for dst",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "free-src", "HEAD"], root),
        "create free-src",
    );

    let before_src = br04_repo_snap(root);
    let r1 = run_libra_command(&["branch", "-M", "src", "unused"], root);
    assert!(!r1.status.success());
    assert_eq!(
        before_src,
        br04_repo_snap(root),
        "source refusal must be atomic"
    );

    let before_dst = br04_repo_snap(root);
    let r2 = run_libra_command(&["branch", "-M", "free-src", "dst"], root);
    assert!(!r2.status.success());
    assert_eq!(
        before_dst,
        br04_repo_snap(root),
        "destination refusal must be atomic"
    );
}

#[test]
fn branch_plain_move_still_refuses_existing_destination_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let out = run_libra_command(&["branch", "-m", "src", "dst"], root);
    assert!(
        !out.status.success(),
        "plain -m must still refuse existing dst"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CONFLICT-002"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn branch_force_rename_json_action_675() {
    let (repo, _, _) = i675_committed_repo("main");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let out = run_libra_command(&["--json", "branch", "-M", "src", "dst"], root);
    assert_cli_success(&out, "--json branch -M src dst");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["action"], "rename");
    assert_eq!(json["data"]["old_name"], "src");
    assert_eq!(json["data"]["new_name"], "dst");
}

fn i675_t3201_setup() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("create t3201 repo");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "master"], root),
        "init master",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );
    fs::write(root.join("a.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base commit", "--no-verify"], root),
        "commit base",
    );
    let base_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["branch", "-M", "main"], root),
        "branch -M main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "topic", "main"], root),
        "branch --track topic main",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "topic"], root),
        "switch topic",
    );
    fs::write(root.join("a.txt"), "topic\n").expect("write topic");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic commit", "--no-verify"], root),
        "commit topic",
    );
    let topic_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();
    (repo, base_oid, topic_oid)
}

#[test]
fn branch_force_rename_unblocks_track_675() {
    let (repo, _, _) = i675_t3201_setup();
    let root = repo.path();
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "branch.topic.remote"], root).stdout
        )
        .trim(),
        "."
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["config", "branch.topic.merge"], root).stdout)
            .trim(),
        "refs/heads/main"
    );
}

#[test]
fn branch_force_rename_unblocks_merged_listing_675() {
    let (repo, _, _) = i675_t3201_setup();
    let root = repo.path();
    let out = run_libra_command(&["branch", "--merged", "topic"], root);
    assert_cli_success(&out, "branch --merged topic");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "  main\n* topic\n");
}

#[test]
fn branch_force_rename_verbose_has_hash_675() {
    let (repo, base_oid, topic_oid) = i675_t3201_setup();
    let root = repo.path();
    let out = run_libra_command(&["branch", "-v", "--merged", "topic"], root);
    assert_cli_success(&out, "branch -v --merged topic");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&base_oid[..7]),
        "missing base hash in: {stdout}"
    );
    assert!(
        stdout.contains(&topic_oid[..7]),
        "missing topic hash in: {stdout}"
    );
}

#[test]
fn branch_force_rename_verbose_has_subject_675() {
    let (repo, _, _) = i675_t3201_setup();
    let root = repo.path();
    let out = run_libra_command(&["branch", "-v", "--merged", "topic"], root);
    assert_cli_success(&out, "branch -v --merged topic");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("base commit"),
        "missing base subject in: {stdout}"
    );
    assert!(
        stdout.contains("topic commit"),
        "missing topic subject in: {stdout}"
    );
}

#[test]
fn branch_force_rename_verbose_has_ahead_675() {
    let (repo, _, _) = i675_t3201_setup();
    let root = repo.path();
    let out = run_libra_command(&["branch", "-v", "--merged", "topic"], root);
    assert_cli_success(&out, "branch -v --merged topic");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("[ahead 1]"),
        "missing [ahead 1] in: {stdout}"
    );
}

#[test]
fn test_branch_force_rename_matrix_675() {
    // Combined matrix verification (I675-01 V2): -M, -m -f, locks, JSON.
    branch_uppercase_move_renames_current_675();
    branch_uppercase_move_renames_named_675();
    branch_move_force_renames_named_675();
    branch_force_rename_creates_missing_main_675();
    branch_rename_existing_main_requires_force_1257();
    branch_force_rename_refuses_ai_source_675();
    branch_force_rename_refuses_ai_destination_675();
    branch_plain_move_still_refuses_existing_destination_675();
    branch_force_rename_json_action_675();
}

#[test]
fn test_branch_force_rename_unblocks_t3201_24_675() {
    // Combined t3201#24 chain (I675-01 V3): -M main -> --track -> --merged -> -v.
    branch_force_rename_unblocks_track_675();
    branch_force_rename_unblocks_merged_listing_675();
    branch_force_rename_verbose_has_hash_675();
    branch_force_rename_verbose_has_subject_675();
    branch_force_rename_verbose_has_ahead_675();
}

// ---------------------------------------------------------------------------
// I677-01 (issues/677.md): `branch -v --list` exact selector & OID abbrev
// ---------------------------------------------------------------------------

fn i677_repo() -> (tempfile::TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "t"], root),
        "create branch t",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "create branch other",
    );
    let full_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "--verify", "t"], root).stdout)
            .trim()
            .to_string();
    (repo, full_oid)
}

fn i677_extract_oid_token(output: &std::process::Output) -> String {
    assert_cli_success(output, "branch -v --list t");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 branch line, got: {stdout:?}");
    let tokens: Vec<&str> = lines[0].split_whitespace().collect();
    assert!(
        tokens.len() >= 2,
        "expected branch name and OID token, got: {tokens:?}"
    );
    // Skip leading `*` if `t` were current.
    if tokens[0] == "*" {
        tokens[2].to_string()
    } else {
        tokens[1].to_string()
    }
}

#[test]
fn i677_ac01_list_exits_zero() {
    let (repo, _) = i677_repo();
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn i677_ac02_branch_set_is_exact_t() {
    let (repo, _) = i677_repo();
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    assert_cli_success(&out, "branch -v --list t");
    let names: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| {
            let trimmed = line.trim_start_matches('*').trim_start();
            trimmed.split_whitespace().next().unwrap_or("").to_string()
        })
        .collect();
    assert_eq!(names, vec!["t".to_string()]);
}

#[test]
fn i677_ac03_snapshot_digest_unchanged() {
    let (repo, _) = i677_repo();
    let before = br04_repo_snap(repo.path());
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    assert_cli_success(&out, "branch -v --list t");
    let after = br04_repo_snap(repo.path());
    assert_eq!(before, after);
}

#[test]
fn i677_ac04_bare_abbrev_matches_default() {
    let (repo, _) = i677_repo();
    let default_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "t"],
        repo.path(),
    ));
    let bare_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev", "t"],
        repo.path(),
    ));
    assert_eq!(bare_tok, default_tok);
}

#[test]
fn i677_ac05_no_abbrev_matches_full_oid() {
    let (repo, full_oid) = i677_repo();
    let tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--no-abbrev", "t"],
        repo.path(),
    ));
    assert_eq!(tok, full_oid);
}

#[test]
fn i677_ac06_abbrev_zero_matches_no_abbrev() {
    let (repo, _) = i677_repo();
    let no_abbrev_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--no-abbrev", "t"],
        repo.path(),
    ));
    let zero_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=0", "t"],
        repo.path(),
    ));
    assert_eq!(zero_tok, no_abbrev_tok);
}

#[test]
fn i677_ac07_config_no_matches_no_abbrev() {
    let (repo, _) = i677_repo();
    let no_abbrev_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--no-abbrev", "t"],
        repo.path(),
    ));
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "no"], repo.path()),
        "set core.abbrev=no",
    );
    let cfg_tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "t"],
        repo.path(),
    ));
    assert_eq!(cfg_tok, no_abbrev_tok);
}

#[test]
fn i677_ac08_abbrev_36_length() {
    let (repo, _) = i677_repo();
    let tok = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=36", "t"],
        repo.path(),
    ));
    assert_eq!(tok.len(), 36);
}

#[test]
fn i677_ac09_obj36_differs_from_default() {
    let (repo, _) = i677_repo();
    let objdefault = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "t"],
        repo.path(),
    ));
    let obj36 = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=36", "t"],
        repo.path(),
    ));
    assert_ne!(obj36, objdefault);
}

#[test]
fn i677_ac10_default_is_prefix_of_obj36() {
    let (repo, _) = i677_repo();
    let objdefault = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "t"],
        repo.path(),
    ));
    let obj36 = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=36", "t"],
        repo.path(),
    ));
    assert!(obj36.starts_with(&objdefault));
}

#[test]
fn i677_ac11_objfull_differs_from_obj36() {
    let (repo, objfull) = i677_repo();
    let obj36 = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=36", "t"],
        repo.path(),
    ));
    assert_ne!(objfull, obj36);
}

#[test]
fn i677_ac12_obj36_is_prefix_of_objfull() {
    let (repo, objfull) = i677_repo();
    let obj36 = i677_extract_oid_token(&run_libra_command(
        &["branch", "-v", "--list", "--abbrev=36", "t"],
        repo.path(),
    ));
    assert!(objfull.starts_with(&obj36));
}

#[test]
fn i677_ac13_positional_without_list_creates() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["branch", "t"], repo.path());
    assert_cli_success(&out, "branch t creates");
    assert!(
        run_libra_command(&["rev-parse", "--verify", "refs/heads/t"], repo.path())
            .status
            .success(),
        "branch t without --list must create branch t"
    );
}

#[test]
fn i677_ac14_json_commit_is_full_oid() {
    let (repo, full_oid) = i677_repo();
    let out = run_libra_command(
        &["--json", "branch", "-v", "--list", "--abbrev=12", "t"],
        repo.path(),
    );
    assert_cli_success(&out, "--json branch -v --list --abbrev=12 t");
    let json = parse_json_stdout(&out);
    assert_eq!(json["data"]["branches"][0]["commit"], full_oid);
}

#[test]
fn i677_ac15_machine_commit_is_full_oid() {
    let (repo, full_oid) = i677_repo();
    let out = run_libra_command(
        &["--machine", "branch", "-v", "--list", "--abbrev=12", "t"],
        repo.path(),
    );
    assert_cli_success(&out, "--machine branch -v --list --abbrev=12 t");
    let line = String::from_utf8_lossy(&out.stdout);
    let json: serde_json::Value =
        serde_json::from_str(line.trim()).expect("parse --machine stdout");
    assert_eq!(json["data"]["branches"][0]["commit"], full_oid);
}

#[test]
fn i677_ac16_bad_cli_abbrev_stdout_empty() {
    let (repo, _) = i677_repo();
    let out = run_libra_command(&["branch", "-v", "--list", "--abbrev=zz", "t"], repo.path());
    assert!(out.stdout.is_empty());
}

#[test]
fn i677_ac17_bad_cli_abbrev_exits_129() {
    let (repo, _) = i677_repo();
    let out = run_libra_command(&["branch", "-v", "--list", "--abbrev=zz", "t"], repo.path());
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn i677_ac18_bad_cli_abbrev_code_lbr_cli_002() {
    let (repo, _) = i677_repo();
    let out = run_libra_command(&["branch", "-v", "--list", "--abbrev=zz", "t"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "stderr={stderr}");
}

#[test]
fn i677_ac19_bad_config_abbrev_stdout_empty() {
    let (repo, _) = i677_repo();
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "not-a-width"], repo.path()),
        "set bad core.abbrev",
    );
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    assert!(out.stdout.is_empty());
}

#[test]
fn i677_ac20_bad_config_abbrev_exits_129() {
    let (repo, _) = i677_repo();
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "not-a-width"], repo.path()),
        "set bad core.abbrev",
    );
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn i677_ac21_bad_config_abbrev_code_lbr_cli_002() {
    let (repo, _) = i677_repo();
    assert_cli_success(
        &run_libra_command(&["config", "core.abbrev", "not-a-width"], repo.path()),
        "set bad core.abbrev",
    );
    let out = run_libra_command(&["branch", "-v", "--list", "t"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "stderr={stderr}");
}

fn i677_run_with_unreadable_config_scope() -> std::process::Output {
    let (repo, _) = i677_repo();
    let root = repo.path();
    // Pin branch.sort locally so the cascade failure happens directly on `core.abbrev`.
    assert_cli_success(
        &run_libra_command(&["config", "branch.sort", "refname"], root),
        "pin local branch.sort",
    );
    let bad_global_dir = tempdir().expect("create unreadable global config dir");
    let bad_global_path = bad_global_dir.path().to_string_lossy().to_string();
    run_libra_command_with_env(
        &["branch", "-v", "--list", "t"],
        root,
        &[("LIBRA_CONFIG_GLOBAL_DB", &bad_global_path)],
    )
}

#[test]
fn i677_ac22_unreadable_config_stdout_empty() {
    let out = i677_run_with_unreadable_config_scope();
    assert!(out.stdout.is_empty());
}

#[test]
fn i677_ac23_unreadable_config_exits_128() {
    let out = i677_run_with_unreadable_config_scope();
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn i677_ac24_unreadable_config_code_lbr_io_001() {
    let out = i677_run_with_unreadable_config_scope();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-IO-001"), "stderr={stderr}");
}

// ---------------------------------------------------------------------------
// BR-32 & BR-31 (plan-20261117-branch.md / #684): @{u}, @{UPSTREAM}, @{U},
// and detached HEAD explicit <branch>@{upstream} branch-name interpretation
// ---------------------------------------------------------------------------

fn br_upstream_branch_fixture_fu() -> (tempfile::TempDir, String, String) {
    let repo = tempdir().expect("create FU repo");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "up"], root), "create up");

    fs::write(root.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    let c2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["branch", "two"], root), "create two");

    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "."], root),
        "set branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/up"], root),
        "set branch.main.merge",
    );

    (repo, c1, c2)
}

#[test]
fn branch_upstream_short_and_case_name() {
    let (repo, c1, c2) = br_upstream_branch_fixture_fu();
    let root = repo.path();

    // Additional setup for AC8: `side` at c1, `two` tracks `side`, `three` at c3.
    assert_cli_success(
        &run_libra_command(&["branch", "side", &c1], root),
        "create side at c1",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.two.remote", "."], root),
        "set branch.two.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.two.merge", "refs/heads/side"], root),
        "set branch.two.merge",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "three"], root),
        "create branch three",
    );
    fs::write(root.join("f.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], root),
        "commit c3",
    );
    let c3 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");

    let reset_up = |root: &Path, c1: &str| {
        assert_cli_success(
            &run_libra_command(&["branch", "-f", "up", c1], root),
            "reset up to c1",
        );
        let cur = run_libra_command(&["rev-parse", "up"], root);
        assert_cli_success(&cur, "rev-parse up precondition");
        assert_eq!(String::from_utf8_lossy(&cur.stdout).trim(), c1);
    };

    // AC5: `branch -f @{u} two` moves `up` to `c2`.
    reset_up(root, &c1);
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "@{u}", "two"], root),
        "AC5 branch -f @{u} two",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c2
    );

    // AC6: `branch -f @{UPSTREAM} two` moves `up` to `c2`.
    reset_up(root, &c1);
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "@{UPSTREAM}", "two"], root),
        "AC6 branch -f @{UPSTREAM} two",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c2
    );

    // AC7: `branch -f @{U} two` moves `up` to `c2`.
    reset_up(root, &c1);
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "@{U}", "two"], root),
        "AC7 branch -f @{U} two",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c2
    );

    // AC8: on `two` (whose upstream is `side`), `branch -f main@{u} three` moves `up` to `c3`.
    reset_up(root, &c1);
    assert_cli_success(&run_libra_command(&["switch", "two"], root), "switch two");
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "main@{u}", "three"], root),
        "AC8 branch -f main@{u} three",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c3
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "side"], root).stdout).trim(),
        c1
    );
}

#[test]
fn branch_upstream_detached_explicit() {
    let (repo, c1, c2) = br_upstream_branch_fixture_fu();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "-f", "up", &c1], root),
        "reset up to c1",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c1
    );

    // Enter detached HEAD and check precondition.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "main"], root),
        "detach HEAD",
    );
    let abbrev = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], root);
    assert_cli_success(&abbrev, "rev-parse --abbrev-ref HEAD");
    assert_eq!(String::from_utf8_lossy(&abbrev.stdout).trim(), "HEAD");

    // AC5: explicit `main@{upstream}` works in detached HEAD.
    let ac5 = run_libra_command(&["branch", "-f", "main@{upstream}", "two"], root);
    assert_cli_success(&ac5, "AC5 branch -f main@{upstream} two");
    let up_after = run_libra_command(&["rev-parse", "up"], root);
    assert_cli_success(&up_after, "rev-parse up after AC5");
    assert_eq!(String::from_utf8_lossy(&up_after.stdout).trim(), c2);

    // Implicit `@{u}` on detached HEAD fails closed without mutating `up`.
    let implicit = run_libra_command(&["branch", "-f", "@{u}", &c1], root);
    assert!(!implicit.status.success());
    assert!(
        String::from_utf8_lossy(&implicit.stderr).contains("HEAD does not point to a branch"),
        "stderr={}",
        String::from_utf8_lossy(&implicit.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], root).stdout).trim(),
        c2
    );
}

// ---------------------------------------------------------------------------
// BR-07 (plan-20261117-branch.md / #685): @{-1} & @{-1}@{upstream} branch names
// ---------------------------------------------------------------------------

#[test]
fn branch_previous_branch_upstream() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();

    fs::write(root.join("c2.txt"), "c2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c2.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2"], root),
        "commit c2",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "base", &c1], root),
        "branch base c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--set-upstream-to", "main", "base"], root),
        "set upstream of base to main",
    );

    // Checkout history: main -> third -> other -> main.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "third", &c1], root),
        "switch -c third c1",
    );
    fs::write(root.join("t1.txt"), "t1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t1.txt"], root), "add t1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t1"], root),
        "commit t1",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other", &c1], root),
        "switch -c other c1",
    );
    fs::write(root.join("o0.txt"), "o0\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "o0.txt"], root), "add o0");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "o0"], root),
        "commit o0",
    );
    fs::write(root.join("o1.txt"), "o1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "o1.txt"], root), "add o1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "o1"], root),
        "commit o1",
    );

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");

    // AC5: `libra branch --set-upstream-to base @{-1}` sets branch.other.merge = refs/heads/base
    let ac5 = run_libra_command(&["branch", "--set-upstream-to", "base", "@{-1}"], root);
    assert_cli_success(&ac5, "AC5 branch --set-upstream-to base @{-1}");
    let merge_cfg = run_libra_command(&["config", "get", "branch.other.merge"], root);
    assert_cli_success(&merge_cfg, "config get branch.other.merge");
    assert_eq!(
        String::from_utf8_lossy(&merge_cfg.stdout).trim(),
        "refs/heads/base"
    );

    // AC6: `libra branch --unset-upstream @{-1}@{upstream}` removes branch.base.merge
    let ac6 = run_libra_command(&["branch", "--unset-upstream", "@{-1}@{upstream}"], root);
    assert_cli_success(&ac6, "AC6 branch --unset-upstream @{-1}@{upstream}");
    let base_merge = run_libra_command(&["config", "get", "branch.base.merge"], root);
    assert!(
        !base_merge.status.success(),
        "AC6 expected branch.base.merge to be absent, got stdout={}",
        String::from_utf8_lossy(&base_merge.stdout)
    );
    let list_cfg = run_libra_command(&["config", "--list"], root);
    assert_cli_success(&list_cfg, "config --list");
    assert!(
        !String::from_utf8_lossy(&list_cfg.stdout).contains("branch.base.merge="),
        "AC6 branch.base.merge still present in config --list"
    );
}

// ---------------------------------------------------------------------------
// BR-08 (plan-20261117-branch.md / #687): `branch -m` missing arg -> exit 128
// ---------------------------------------------------------------------------

#[test]
fn rename_missing_arg_exit_128() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], root),
        "switch -c topic",
    );

    let out = run_libra_command(&["branch", "-m"], root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(128), "AC1 stderr: {stderr}");
    assert!(
        stderr.contains("branch name required"),
        "AC2 stderr missing 'branch name required': {stderr}"
    );
}

#[test]
fn rename_one_and_two_arg_behaviour() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Create `topic` (current) and `other` at a different commit.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "other"], root),
        "switch -c other",
    );
    fs::write(root.join("other.txt"), "other\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "other.txt"], root), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other commit"], root),
        "commit other",
    );
    let other_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "other"], root).stdout)
            .trim()
            .to_string();

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "topic"], root),
        "switch -c topic",
    );
    fs::write(root.join("topic.txt"), "topic\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "topic.txt"], root), "add topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic commit"], root),
        "commit topic",
    );

    // AC3 & AC4: 1-arg rename of current branch `topic` -> `renamed`.
    let rename_one = run_libra_command(&["branch", "-m", "renamed"], root);
    assert_cli_success(&rename_one, "AC3 branch -m renamed");
    let show_current = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&show_current, "AC3 --show-current");
    assert_eq!(
        String::from_utf8_lossy(&show_current.stdout).trim(),
        "renamed",
        "AC3 current branch should be renamed"
    );
    let verify_old_topic = run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root);
    assert!(
        !verify_old_topic.status.success(),
        "AC4 refs/heads/topic must no longer exist"
    );

    // AC5 & AC6: 2-arg rename `other` -> `moved`.
    let rename_two = run_libra_command(&["branch", "-m", "other", "moved"], root);
    assert_cli_success(&rename_two, "AC5 branch -m other moved");
    let moved_rev = run_libra_command(&["rev-parse", "moved"], root);
    assert_cli_success(&moved_rev, "AC5 rev-parse moved");
    assert_eq!(
        String::from_utf8_lossy(&moved_rev.stdout).trim(),
        other_oid,
        "AC5 moved must point to original other commit"
    );
    let verify_old_other = run_libra_command(&["rev-parse", "--verify", "refs/heads/other"], root);
    assert!(
        !verify_old_other.status.success(),
        "AC6 refs/heads/other must no longer exist"
    );
}

// ---------------------------------------------------------------------------
// BR-09 (plan-20261117-branch.md / #688): `branch -m` migrates reflog + config
// ---------------------------------------------------------------------------

#[cfg(feature = "storage-sqlite")]
type Br09ReferenceRow = (Option<String>, String, Option<String>, Option<String>);
#[cfg(feature = "storage-sqlite")]
type Br09ReflogRow = (
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    String,
    Option<String>,
);

#[cfg(feature = "storage-sqlite")]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Br09Snap {
    reference: Vec<Br09ReferenceRow>,
    reflog: Vec<Br09ReflogRow>,
    config_kv: Vec<(String, String, i64)>,
    config: Vec<(String, Option<String>, String, String)>,
    metadata_kv: Vec<(String, String, String, String, String)>,
}

#[cfg(feature = "storage-sqlite")]
fn br09_read_snap(repo_root: &std::path::Path) -> Br09Snap {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let url = format!(
        "sqlite://{}?mode=ro",
        repo_root.join(".libra").join("libra.db").display()
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect sqlite");

        let ref_rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT `name`, `kind`, `commit`, `remote` FROM `reference` ORDER BY `id` ASC"
                    .to_string(),
            ))
            .await
            .expect("query reference");
        let reference = ref_rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<Option<String>>("", "name").unwrap(),
                    r.try_get::<String>("", "kind").unwrap(),
                    r.try_get::<Option<String>>("", "commit").unwrap(),
                    r.try_get::<Option<String>>("", "remote").unwrap(),
                )
            })
            .collect();

        let reflog_rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT ref_name, old_oid, new_oid, committer_name, committer_email, timestamp, action, message, worktree_id FROM reflog ORDER BY id ASC".to_string(),
            ))
            .await
            .expect("query reflog");
        let reflog = reflog_rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<String>("", "ref_name").unwrap(),
                    r.try_get::<String>("", "old_oid").unwrap(),
                    r.try_get::<String>("", "new_oid").unwrap(),
                    r.try_get::<String>("", "committer_name").unwrap(),
                    r.try_get::<String>("", "committer_email").unwrap(),
                    r.try_get::<i64>("", "timestamp").unwrap(),
                    r.try_get::<String>("", "action").unwrap(),
                    r.try_get::<String>("", "message").unwrap(),
                    r.try_get::<Option<String>>("", "worktree_id").unwrap(),
                )
            })
            .collect();

        let cfg_kv_rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT key, value, encrypted FROM config_kv ORDER BY id ASC".to_string(),
            ))
            .await
            .expect("query config_kv");
        let config_kv = cfg_kv_rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<String>("", "key").unwrap(),
                    r.try_get::<String>("", "value").unwrap(),
                    r.try_get::<i64>("", "encrypted").unwrap(),
                )
            })
            .collect();

        let cfg_rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT configuration, name, key, value FROM config ORDER BY id ASC".to_string(),
            ))
            .await
            .unwrap_or_default();
        let config = cfg_rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<String>("", "configuration").unwrap(),
                    r.try_get::<Option<String>>("", "name").unwrap(),
                    r.try_get::<String>("", "key").unwrap(),
                    r.try_get::<String>("", "value").unwrap(),
                )
            })
            .collect();

        let meta_rows = db
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT scope, target, key, value, value_type FROM metadata_kv ORDER BY id ASC"
                    .to_string(),
            ))
            .await
            .unwrap_or_default();
        let metadata_kv = meta_rows
            .into_iter()
            .map(|r| {
                (
                    r.try_get::<String>("", "scope").unwrap(),
                    r.try_get::<String>("", "target").unwrap(),
                    r.try_get::<String>("", "key").unwrap(),
                    r.try_get::<String>("", "value").unwrap(),
                    r.try_get::<String>("", "value_type").unwrap(),
                )
            })
            .collect();

        db.close().await.ok();
        Br09Snap {
            reference,
            reflog,
            config_kv,
            config,
            metadata_kv,
        }
    })
}

fn setup_br09_fixture(env: &[(&str, &str)]) -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], root, env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Test User"], root, env),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "test@example.com"], root, env),
        "user.email",
    );
    fs::write(root.join("base.txt"), "base\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], root, env),
        "add base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "base"], root, env),
        "commit base",
    );

    // Create `topic` via `libra branch` (records initial branch reflog) then
    // switch and make 2 commits on top of `main` (reflog >= 3 entries).
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "topic"], root, env),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "topic"], root, env),
        "switch topic",
    );
    fs::write(root.join("t1.txt"), "t1\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "t1.txt"], root, env),
        "add t1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "topic commit 1"], root, env),
        "commit t1",
    );
    fs::write(root.join("t2.txt"), "t2\n").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "t2.txt"], root, env),
        "add t2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "topic commit 2"], root, env),
        "commit t2",
    );

    // Pre-populate branch.topic.* config (standard, custom, multi-value with duplicates) + metadata.
    assert_cli_success(
        &run_libra_command_with_env(&["config", "branch.topic.remote", "origin"], root, env),
        "config remote",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.merge", "refs/heads/topic"],
            root,
            env,
        ),
        "config merge",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "branch.topic.description", "keep"], root, env),
        "config description",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "branch.topic.custom-key", "x"], root, env),
        "config custom-key",
    );
    for val in ["a", "b", "a"] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "--add", "branch.topic.multi", val], root, env),
            "config --add multi",
        );
    }
    assert_cli_success(
        &run_libra_command_with_env(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
            env,
        ),
        "metadata set",
    );

    repo
}

#[test]
fn rename_moves_reflog() {
    let env: &[(&str, &str)] = &[];
    let repo = setup_br09_fixture(env);
    let root = repo.path();

    #[cfg(not(feature = "storage-redb"))]
    let snap_before = br09_read_snap(root);

    let pre_reflog_json =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/topic"], root);
    assert_cli_success(&pre_reflog_json, "pre reflog show topic");
    let pre_json: serde_json::Value =
        serde_json::from_slice(&pre_reflog_json.stdout).expect("parse pre reflog json");
    let pre_entries = pre_json["data"]["entries"]
        .as_array()
        .expect("entries array");
    assert!(
        pre_entries.len() >= 3,
        "precondition: topic reflog must have at least 3 entries, got {}",
        pre_entries.len()
    );

    let rename_out = run_libra_command(&["branch", "-m", "topic", "renamed"], root);
    assert_cli_success(&rename_out, "branch -m topic renamed");

    // AC1: `libra reflog exists refs/heads/renamed` exits 0.
    let exists_new = run_libra_command(&["reflog", "exists", "refs/heads/renamed"], root);
    assert_cli_success(&exists_new, "AC1 reflog exists refs/heads/renamed");

    // AC4: `libra reflog exists refs/heads/topic` exits non-zero.
    let exists_old = run_libra_command(&["reflog", "exists", "refs/heads/topic"], root);
    assert!(
        !exists_old.status.success(),
        "AC4 reflog exists refs/heads/topic must fail after rename"
    );

    // AC7: `libra branch --show-current` outputs `renamed`.
    let current = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&current, "AC7 branch --show-current");
    assert_eq!(String::from_utf8_lossy(&current.stdout).trim(), "renamed");

    // Verify migrated config & reflog via CLI (works on both SQLite and Redb).
    let post_reflog_json =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/renamed"], root);
    assert_cli_success(&post_reflog_json, "post reflog show renamed");
    let post_json: serde_json::Value =
        serde_json::from_slice(&post_reflog_json.stdout).expect("parse post reflog json");
    let post_entries = post_json["data"]["entries"]
        .as_array()
        .expect("post entries array");
    assert_eq!(post_entries.len(), pre_entries.len() + 1);
    assert_eq!(
        post_entries[0]["message"].as_str(),
        Some("Branch: renamed refs/heads/topic to refs/heads/renamed"),
        "AC3 newest reflog entry message"
    );

    let multi_new = run_libra_command(&["config", "get", "--all", "branch.renamed.multi"], root);
    assert_cli_success(&multi_new, "config get --all branch.renamed.multi");
    assert_eq!(
        String::from_utf8_lossy(&multi_new.stdout),
        "a\nb\na\n",
        "AC5 multi-value order and duplicates preserved"
    );
    let custom_new = run_libra_command(&["config", "get", "branch.renamed.custom-key"], root);
    assert_cli_success(&custom_new, "config get branch.renamed.custom-key");
    assert_eq!(String::from_utf8_lossy(&custom_new.stdout).trim(), "x");
    let old_cfg = run_libra_command(&["config", "get", "branch.topic.remote"], root);
    assert!(
        !old_cfg.status.success(),
        "AC5 old branch.topic.remote must be removed"
    );

    // Full SQLite 5-table assertions for AC2, AC3, AC5, AC6.
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after = br09_read_snap(root);

        let topic_before: Vec<_> = snap_before
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/topic")
            .map(|r| (&r.1, &r.2, &r.3, &r.4, r.5, &r.6, &r.7, &r.8))
            .collect();
        let renamed_after_all: Vec<_> = snap_after
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/renamed")
            .collect();
        assert_eq!(renamed_after_all.len(), topic_before.len() + 1);

        // AC2: 8-field comparison of all migrated rows excluding the appended last row.
        let renamed_migrated: Vec<_> = renamed_after_all[..renamed_after_all.len() - 1]
            .iter()
            .map(|r| (&r.1, &r.2, &r.3, &r.4, r.5, &r.6, &r.7, &r.8))
            .collect();
        assert_eq!(
            renamed_migrated, topic_before,
            "AC2 migrated reflog entries must match pre-rename 8 fields"
        );

        // AC3: last reflog row message.
        let last_row = renamed_after_all.last().expect("last reflog row");
        assert_eq!(
            last_row.7, "Branch: renamed refs/heads/topic to refs/heads/renamed",
            "AC3 final reflog message"
        );

        // AC5: exact id-ordered non-encrypted config_kv sequence.
        let expected_cfg: Vec<(String, String, i64)> = snap_before
            .config_kv
            .iter()
            .filter(|(k, _, enc)| *enc == 0 && k.starts_with("branch.topic."))
            .map(|(k, v, enc)| {
                let suffix = k.strip_prefix("branch.topic.").unwrap();
                (format!("branch.renamed.{suffix}"), v.clone(), *enc)
            })
            .collect();
        let actual_cfg: Vec<(String, String, i64)> = snap_after
            .config_kv
            .iter()
            .filter(|(k, _, enc)| {
                *enc == 0 && (k.starts_with("branch.topic.") || k.starts_with("branch.renamed."))
            })
            .cloned()
            .collect();
        assert_eq!(
            actual_cfg, expected_cfg,
            "AC5 id-ordered non-encrypted branch config_kv migration"
        );

        // AC6: reference table kind='Branch' set equality.
        let expected_refs: HashSet<_> = snap_before
            .reference
            .iter()
            .filter(|(_, kind, _, _)| kind == "Branch")
            .map(|(name, _, commit, remote)| {
                let mapped = if name.as_deref() == Some("topic") && remote.is_none() {
                    Some("renamed".to_string())
                } else {
                    name.clone()
                };
                (mapped, remote.clone(), commit.clone())
            })
            .collect();
        let actual_refs: HashSet<_> = snap_after
            .reference
            .iter()
            .filter(|(_, kind, _, _)| kind == "Branch")
            .map(|(name, _, commit, remote)| (name.clone(), remote.clone(), commit.clone()))
            .collect();
        assert_eq!(
            actual_refs, expected_refs,
            "AC6 reference table Branch set equality"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn rename_partial_failure_rollback() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = setup_br09_fixture(&env);
    let root = repo.path();

    // Install SQLite trigger FI on `BEFORE INSERT ON reflog WHEN NEW.ref_name = 'refs/heads/renamed'`.
    let url = format!(
        "sqlite://{}?mode=rw",
        root.join(".libra").join("libra.db").display()
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect sqlite");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "CREATE TRIGGER br_fi BEFORE INSERT ON reflog WHEN NEW.ref_name = 'refs/heads/renamed' BEGIN SELECT RAISE(ABORT, 'br-fi'); END;".to_string(),
        ))
        .await
        .expect("install br_fi trigger");
        db.close().await.ok();
    });

    let snap_before = br09_read_snap(root);
    let out = run_libra_command_with_env(&["branch", "-m", "topic", "renamed"], root, &env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "AC8 rename must fail when reflog insert fails"
    );
    assert!(
        stderr.contains("br-fi"),
        "AC8 stderr must contain injected failure marker 'br-fi': {stderr}"
    );
    let snap_after = br09_read_snap(root);
    assert_eq!(
        snap_after, snap_before,
        "AC8 SNAP before and after failed rename must be identical"
    );
}

// ---------------------------------------------------------------------------
// BR-10 (plan-20261117-branch.md / #689): D/F ref conflict on branch create
// ---------------------------------------------------------------------------

#[test]
fn ref_namespace_df_conflict_create() {
    // Repo A: branch `o/p` exists -> `libra branch o` fails with exit 128 naming `'refs/heads/o/p' exists`.
    let repo_a = create_committed_repo_via_cli();
    let root_a = repo_a.path();
    assert_cli_success(
        &run_libra_command(&["branch", "o/p"], root_a),
        "create branch o/p",
    );
    let out_a = run_libra_command(&["branch", "o"], root_a);
    let stderr_a = String::from_utf8_lossy(&out_a.stderr);
    assert_eq!(out_a.status.code(), Some(128), "AC1 stderr: {stderr_a}");
    assert!(
        stderr_a.contains("'refs/heads/o/p' exists"),
        "AC2 stderr missing conflicting ref name: {stderr_a}"
    );

    // Repo B: branch `o` exists -> `libra branch o/p` fails with exit 128 naming `'refs/heads/o' exists`.
    let repo_b = create_committed_repo_via_cli();
    let root_b = repo_b.path();
    assert_cli_success(
        &run_libra_command(&["branch", "o"], root_b),
        "create branch o",
    );
    let out_b = run_libra_command(&["branch", "o/p"], root_b);
    let stderr_b = String::from_utf8_lossy(&out_b.stderr);
    assert_eq!(out_b.status.code(), Some(128), "AC3 stderr: {stderr_b}");
    assert!(
        stderr_b.contains("'refs/heads/o' exists"),
        "AC4 stderr missing conflicting ref name: {stderr_b}"
    );
}

#[test]
fn rename_df_conflict_rejected_and_source_excluded() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "topic"], root),
        "create branch topic",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "create branch other",
    );

    // Renaming `other` onto `topic/sub` must fail with D/F conflict naming `refs/heads/topic`.
    let blocked = run_libra_command(&["branch", "-m", "other", "topic/sub"], root);
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert_eq!(blocked.status.code(), Some(128), "stderr: {stderr}");
    assert!(
        stderr.contains("'refs/heads/topic' exists"),
        "expected conflicting ref name in stderr: {stderr}"
    );

    // Renaming `topic` itself onto `topic/sub` excludes source `topic` and succeeds.
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "topic", "topic/sub"], root),
        "rename topic -> topic/sub",
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], root)
            .status
            .success(),
        "old branch refs/heads/topic must be removed after rename"
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/heads/topic/sub"], root),
        "renamed branch refs/heads/topic/sub must exist",
    );
}

// ---------------------------------------------------------------------------
// BR-34 (plan-20261117-branch.md / #689): D/F ref conflict on branch rename
// ---------------------------------------------------------------------------

#[test]
fn ref_namespace_df_conflict_rename() {
    // Repo A: `o/o` and `o/p` exist -> `libra branch -m o/o o` exits 128 naming `'refs/heads/o/p' exists`.
    let repo_a = create_committed_repo_via_cli();
    let root_a = repo_a.path();
    assert_cli_success(
        &run_libra_command(&["branch", "o/o"], root_a),
        "create branch o/o",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "o/p"], root_a),
        "create branch o/p",
    );
    let out_a = run_libra_command(&["branch", "-m", "o/o", "o"], root_a);
    let stderr_a = String::from_utf8_lossy(&out_a.stderr);
    assert_eq!(out_a.status.code(), Some(128), "AC1 stderr: {stderr_a}");
    assert!(
        stderr_a.contains("'refs/heads/o/p' exists"),
        "AC2 stderr missing conflicting ref name: {stderr_a}"
    );

    // Repo B: `o` and `x` exist -> `libra branch -m x o/p` exits 128 naming `'refs/heads/o' exists`.
    let repo_b = create_committed_repo_via_cli();
    let root_b = repo_b.path();
    assert_cli_success(
        &run_libra_command(&["branch", "o"], root_b),
        "create branch o",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "x"], root_b),
        "create branch x",
    );
    let out_b = run_libra_command(&["branch", "-m", "x", "o/p"], root_b);
    let stderr_b = String::from_utf8_lossy(&out_b.stderr);
    assert_eq!(out_b.status.code(), Some(128), "AC3 stderr: {stderr_b}");
    assert!(
        stderr_b.contains("'refs/heads/o' exists"),
        "AC4 stderr missing conflicting ref name: {stderr_b}"
    );

    // Repo C: `m` exists -> `libra branch -m m m/m` excludes source `m`, succeeds (exit 0),
    // moves commit ID to `m/m`, and removes `refs/heads/m`.
    let repo_c = create_committed_repo_via_cli();
    let root_c = repo_c.path();
    assert_cli_success(
        &run_libra_command(&["branch", "m"], root_c),
        "create branch m",
    );
    let before_out = run_libra_command(&["rev-parse", "m"], root_c);
    assert_cli_success(&before_out, "rev-parse m before rename");
    let expected_oid = String::from_utf8_lossy(&before_out.stdout)
        .trim()
        .to_string();

    let rename_out = run_libra_command(&["branch", "-m", "m", "m/m"], root_c);
    assert_cli_success(&rename_out, "AC5 rename m -> m/m");
    let after_out = run_libra_command(&["rev-parse", "m/m"], root_c);
    assert_cli_success(&after_out, "rev-parse m/m after rename");
    assert_eq!(
        String::from_utf8_lossy(&after_out.stdout).trim(),
        expected_oid,
        "AC5 rev-parse m/m must equal pre-rename commit ID of m"
    );

    let old_verify = run_libra_command(&["rev-parse", "--verify", "refs/heads/m"], root_c);
    assert!(
        !old_verify.status.success(),
        "AC6 rev-parse --verify refs/heads/m must exit non-zero after rename"
    );
}

#[test]
fn ref_namespace_df_conflict_copy() {
    // Repo A: `src` and `o/p` exist -> both `-c src o` and `-C src o` exit 128 naming `'refs/heads/o/p' exists`.
    let repo_a = create_committed_repo_via_cli();
    let root_a = repo_a.path();
    assert_cli_success(
        &run_libra_command(&["branch", "src"], root_a),
        "create branch src",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "o/p"], root_a),
        "create branch o/p",
    );

    let out_a_c = run_libra_command(&["branch", "-c", "src", "o"], root_a);
    let stderr_a_c = String::from_utf8_lossy(&out_a_c.stderr);
    assert_eq!(out_a_c.status.code(), Some(128), "AC1 stderr: {stderr_a_c}");
    assert!(
        stderr_a_c.contains("'refs/heads/o/p' exists"),
        "AC2 stderr missing conflicting ref name: {stderr_a_c}"
    );

    let out_a_cf = run_libra_command(&["branch", "-C", "src", "o"], root_a);
    let stderr_a_cf = String::from_utf8_lossy(&out_a_cf.stderr);
    assert_eq!(
        out_a_cf.status.code(),
        Some(128),
        "AC5 stderr: {stderr_a_cf}"
    );
    assert!(
        stderr_a_cf.contains("'refs/heads/o/p' exists"),
        "AC6 stderr missing conflicting ref name: {stderr_a_cf}"
    );

    // Repo B: `src` and `o` exist -> both `-c src o/p` and `-C src o/p` exit 128 naming `'refs/heads/o' exists`.
    let repo_b = create_committed_repo_via_cli();
    let root_b = repo_b.path();
    assert_cli_success(
        &run_libra_command(&["branch", "src"], root_b),
        "create branch src",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "o"], root_b),
        "create branch o",
    );

    let out_b_c = run_libra_command(&["branch", "-c", "src", "o/p"], root_b);
    let stderr_b_c = String::from_utf8_lossy(&out_b_c.stderr);
    assert_eq!(out_b_c.status.code(), Some(128), "AC3 stderr: {stderr_b_c}");
    assert!(
        stderr_b_c.contains("'refs/heads/o' exists"),
        "AC4 stderr missing conflicting ref name: {stderr_b_c}"
    );

    let out_b_cf = run_libra_command(&["branch", "-C", "src", "o/p"], root_b);
    let stderr_b_cf = String::from_utf8_lossy(&out_b_cf.stderr);
    assert_eq!(
        out_b_cf.status.code(),
        Some(128),
        "AC7 stderr: {stderr_b_cf}"
    );
    assert!(
        stderr_b_cf.contains("'refs/heads/o' exists"),
        "AC8 stderr missing conflicting ref name: {stderr_b_cf}"
    );
}

// ---------------------------------------------------------------------------
// I1040-03 (issues/1040.md): `branch --git-compat -m` explicit main rename
// ---------------------------------------------------------------------------

fn setup_issue1040_main_repo() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "second on main",
                "--no-verify",
            ],
            root,
        ),
        "second commit on main",
    );
    assert_cli_success(
        &run_libra_command(
            &["metadata", "set", "--branch", "main", "owner", "alice"],
            root,
        ),
        "metadata set owner",
    );
    assert_cli_success(
        &run_libra_command(
            &["metadata", "set", "--branch", "main", "tier", "core"],
            root,
        ),
        "metadata set tier",
    );
    repo
}

fn issue1040_canonical_snapshot_sha256(root: &Path) -> String {
    use sha2::{Digest, Sha256};

    let mut payload = Vec::new();

    // 1. HEAD (symbolic-ref + OID)
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], root);
    let oid = run_libra_command(&["rev-parse", "HEAD"], root);
    payload.extend_from_slice(b"HEAD_SYM:");
    payload.extend_from_slice(&sym.stdout);
    payload.extend_from_slice(b"\nHEAD_OID:");
    payload.extend_from_slice(&oid.stdout);

    // 2. for-each-ref sorted by refname
    let refs = run_libra_command(&["for-each-ref", "--sort=refname"], root);
    payload.extend_from_slice(b"\nREFS:\n");
    payload.extend_from_slice(&refs.stdout);

    // 3. branch metadata (sorted by key) for `main` and `A`
    payload.extend_from_slice(b"\nMETADATA:\n");
    for br in ["main", "A"] {
        let out = run_libra_command(&["--json", "metadata", "list", "--branch", br], root);
        payload.extend_from_slice(format!("branch={br} rc={:?}\n", out.status.code()).as_bytes());
        payload.extend_from_slice(&out.stdout);
    }

    // 4. reflog for HEAD, refs/heads/main, refs/heads/A
    payload.extend_from_slice(b"\nREFLOG:\n");
    for rf in ["HEAD", "refs/heads/main", "refs/heads/A"] {
        let out = run_libra_command(&["--json", "reflog", "show", rf], root);
        payload.extend_from_slice(format!("ref={rf} rc={:?}\n", out.status.code()).as_bytes());
        payload.extend_from_slice(&out.stdout);
    }

    let mut hasher = Sha256::new();
    hasher.update(&payload);
    format!("{:x}", hasher.finalize())
}

#[test]
fn branch_issue1040_main_default_exit() {
    let repo = setup_issue1040_main_repo();
    let out = run_libra_command(&["branch", "-m", "main", "A"], repo.path());
    assert_cli_success(&out, "ordinary rename from main");
}

#[test]
fn branch_issue1040_main_default_refs() {
    let repo = setup_issue1040_main_repo();
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "main", "A"], repo.path()),
        "rename main to A",
    );
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&cur, "branch --show-current after rename from main");
    assert_eq!(String::from_utf8_lossy(&cur.stdout), "A\n");
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "A", "main"], repo.path()),
        "rename A back to main",
    );
    let cur = run_libra_command(&["branch", "--show-current"], repo.path());
    assert_cli_success(&cur, "branch --show-current after rename to main");
    assert_eq!(String::from_utf8_lossy(&cur.stdout), "main\n");
}

#[test]
fn branch_issue1040_compat_oid() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    let before = run_libra_command(&["rev-parse", "main"], root);
    assert_cli_success(&before, "rev-parse main before rename");
    let before_oid = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let out = run_libra_command(&["branch", "--git-compat", "-m", "main", "feature"], root);
    assert_cli_success(&out, "branch --git-compat -m main feature");

    let after = run_libra_command(&["rev-parse", "feature"], root);
    assert_cli_success(&after, "rev-parse feature after rename");
    assert_eq!(String::from_utf8_lossy(&after.stdout).trim(), before_oid);
}

#[test]
fn branch_issue1040_compat_head() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    let out = run_libra_command(&["branch", "--git-compat", "-m", "main", "feature"], root);
    assert_cli_success(&out, "branch --git-compat -m main feature");

    let cur = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&cur, "branch --show-current after compat rename");
    assert_eq!(String::from_utf8_lossy(&cur.stdout), "feature\n");
}

#[test]
fn branch_issue1040_compat_metadata() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    let out = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], root);
    assert_cli_success(&out, "branch --git-compat -m main A");

    let meta_a = run_libra_command(&["--json", "metadata", "list", "--branch", "A"], root);
    assert_cli_success(&meta_a, "metadata list --branch A");
    let json_a: serde_json::Value =
        serde_json::from_slice(&meta_a.stdout).expect("parse metadata A json");
    let entries_a = json_a["data"]["entries"]
        .as_array()
        .expect("entries array for A");
    let map_a: std::collections::BTreeMap<String, String> = entries_a
        .iter()
        .map(|e| {
            (
                e["key"].as_str().unwrap_or("").to_string(),
                e["value"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    assert_eq!(map_a.get("owner").map(String::as_str), Some("alice"));
    assert_eq!(map_a.get("tier").map(String::as_str), Some("core"));

    // Verify `main` no longer exists and recreating a branch named `main`
    // observes zero leftover metadata rows on `main`.
    let meta_missing = run_libra_command(&["--json", "metadata", "list", "--branch", "main"], root);
    assert!(
        !meta_missing.status.success(),
        "branch 'main' must no longer exist after compat rename"
    );
    assert_cli_success(
        &run_libra_command(&["branch", "tmp-probe"], root),
        "create tmp-probe branch",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-M", "tmp-probe", "main"], root),
        "recreate missing main via -M to check leftover metadata",
    );
    let meta_main = run_libra_command(&["--json", "metadata", "list", "--branch", "main"], root);
    assert_cli_success(&meta_main, "metadata list --branch main");
    let json_main: serde_json::Value =
        serde_json::from_slice(&meta_main.stdout).expect("parse metadata main json");
    let entries_main = json_main["data"]["entries"]
        .as_array()
        .expect("entries array for main");
    assert!(
        entries_main.is_empty(),
        "main metadata must be empty after rename, got: {entries_main:?}"
    );
}

#[test]
fn branch_issue1040_compat_reflog() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();

    let pre = run_libra_command(&["--json", "reflog", "show", "refs/heads/main"], root);
    assert_cli_success(&pre, "pre reflog show refs/heads/main");
    let pre_json: serde_json::Value =
        serde_json::from_slice(&pre.stdout).expect("parse pre reflog json");
    let pre_entries = pre_json["data"]["entries"]
        .as_array()
        .expect("pre entries")
        .clone();
    assert!(
        !pre_entries.is_empty(),
        "precondition: refs/heads/main must have reflog entries"
    );

    let out = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], root);
    assert_cli_success(&out, "branch --git-compat -m main A");

    let post_a = run_libra_command(&["--json", "reflog", "show", "refs/heads/A"], root);
    assert_cli_success(&post_a, "post reflog show refs/heads/A");
    let post_json: serde_json::Value =
        serde_json::from_slice(&post_a.stdout).expect("parse post reflog json");
    let post_entries = post_json["data"]["entries"]
        .as_array()
        .expect("post entries");
    // Newest entry is the rename record; the remaining entries must preserve
    // every pre-rename entry's (old_oid, new_oid, summary) from refs/heads/main.
    let pre_tuples: Vec<(&str, &str, &str)> = pre_entries
        .iter()
        .map(|e| {
            (
                e["old_oid"].as_str().unwrap_or(""),
                e["new_oid"].as_str().unwrap_or(""),
                e["summary"].as_str().unwrap_or(""),
            )
        })
        .collect();
    let post_tuples: Vec<(&str, &str, &str)> = post_entries
        .iter()
        .map(|e| {
            (
                e["old_oid"].as_str().unwrap_or(""),
                e["new_oid"].as_str().unwrap_or(""),
                e["summary"].as_str().unwrap_or(""),
            )
        })
        .collect();
    assert!(
        post_tuples.len() >= pre_tuples.len()
            && post_tuples[post_tuples.len() - pre_tuples.len()..] == pre_tuples[..],
        "refs/heads/A reflog must retain all original refs/heads/main entries; pre={pre_tuples:?}, post={post_tuples:?}"
    );
}

#[test]
fn branch_issue1040_compat_txn_uncommitted() {
    let repo = setup_issue1040_main_repo();
    let out = run_libra_command_with_env(
        &["branch", "--git-compat", "-m", "main", "A"],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_RENAME_FAIL", "before-commit"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "injected before-commit failure must exit non-zero"
    );
    assert!(
        stderr.contains("injected branch rename failure before commit"),
        "expected injected failure message in stderr, got: {stderr}"
    );
}

#[test]
fn branch_issue1040_compat_txn_snapshot() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    let before_sha = issue1040_canonical_snapshot_sha256(root);

    let out = run_libra_command_with_env(
        &["branch", "--git-compat", "-m", "main", "A"],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_RENAME_FAIL", "before-commit"),
        ],
    );
    assert!(
        !out.status.success(),
        "injected before-commit failure must exit non-zero"
    );

    let after_sha = issue1040_canonical_snapshot_sha256(root);
    assert_eq!(
        before_sha, after_sha,
        "canonical snapshot SHA-256 must match before and after aborted rename"
    );
}

// ---------------------------------------------------------------------------
// I1040-09 (issues/1040.md): `branch --git-compat` rejection boundaries & race
// ---------------------------------------------------------------------------

#[test]
fn branch_issue1040_compat_one_arg() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    let out = run_libra_command(&["branch", "--git-compat", "-m", "A"], root);
    assert_cli_success(&out, "branch --git-compat -m A");
    let cur = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&cur, "branch --show-current after one-arg compat rename");
    assert_eq!(String::from_utf8_lossy(&cur.stdout), "A\n");
}

#[test]
fn branch_issue1040_compat_dest_exists() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "A"], root), "create A");
    let out = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], root);
    assert!(
        !out.status.success(),
        "branch --git-compat -m main A must fail when destination A exists"
    );
}

#[test]
fn branch_issue1040_compat_other_worktree() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "create other",
    );
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "linked", "other"], root),
        "add linked worktree",
    );
    let linked = root.join(".libra/worktree/linked/linked");
    assert!(
        linked.is_dir(),
        "expected linked worktree directory at {}",
        linked.display()
    );

    // Case 1: main is checked out in the main worktree while running from the linked worktree.
    let from_linked = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], &linked);
    assert!(
        !from_linked.status.success(),
        "must reject compat rename when main is checked out in another worktree, stdout={}, stderr={}",
        String::from_utf8_lossy(&from_linked.stdout),
        String::from_utf8_lossy(&from_linked.stderr)
    );

    // Case 2: move `main` to the linked worktree and switch the main worktree to `other`,
    // then attempt compat rename from the main worktree (main is checked out in `linked`).
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], &linked),
        "detach linked worktree",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "other"], root),
        "switch main worktree to other",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &linked),
        "switch linked worktree to main",
    );
    let from_main = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], root);
    assert!(
        !from_main.status.success(),
        "must reject compat rename from main worktree when main is checked out in linked worktree, stdout={}, stderr={}",
        String::from_utf8_lossy(&from_main.stdout),
        String::from_utf8_lossy(&from_main.stderr)
    );
}

#[test]
fn branch_issue1040_compat_source_not_main() {
    // Variant 1: currently on a non-main branch (`other`).
    let repo_other = setup_issue1040_main_repo();
    let root_other = repo_other.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root_other),
        "create other",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "other"], root_other),
        "switch other",
    );
    let out_other = run_libra_command(&["branch", "--git-compat", "-m", "main", "A"], root_other);
    assert!(
        !out_other.status.success(),
        "must reject compat rename when current branch is not main"
    );

    // Variant 2: detached HEAD.
    let repo_detached = setup_issue1040_main_repo();
    let root_detached = repo_detached.path();
    let head_oid = run_libra_command(&["rev-parse", "HEAD"], root_detached);
    assert_cli_success(&head_oid, "rev-parse HEAD");
    let oid = String::from_utf8_lossy(&head_oid.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &oid], root_detached),
        "detach HEAD",
    );
    let out_detached = run_libra_command(
        &["branch", "--git-compat", "-m", "main", "A"],
        root_detached,
    );
    assert!(
        !out_detached.status.success(),
        "must reject compat rename when HEAD is detached"
    );
}

#[test]
fn branch_issue1040_compat_reserved_dest() {
    let repo = setup_issue1040_main_repo();
    let out = run_libra_command(
        &["branch", "--git-compat", "-m", "main", "traces"],
        repo.path(),
    );
    assert!(
        !out.status.success(),
        "branch --git-compat -m main traces must exit non-zero"
    );
}

#[test]
fn branch_issue1040_compat_rejects_force() {
    let repo = setup_issue1040_main_repo();
    let out = run_libra_command(&["branch", "--git-compat", "-M", "main", "A"], repo.path());
    assert!(
        !out.status.success(),
        "branch --git-compat -M main A must exit non-zero"
    );
}

#[test]
fn branch_issue1040_compat_rejects_delete() {
    let repo = setup_issue1040_main_repo();
    let out = run_libra_command(&["branch", "--git-compat", "-d", "main"], repo.path());
    assert!(
        !out.status.success(),
        "branch --git-compat -d main must exit non-zero"
    );
}

#[test]
fn branch_issue1040_compat_dest_race() {
    let repo = setup_issue1040_main_repo();
    let root = repo.path();

    // Pick a distinct commit OID (`main~1`) for the concurrently injected target `A`.
    let race_oid_out = run_libra_command(&["rev-parse", "main~1"], root);
    assert_cli_success(&race_oid_out, "rev-parse main~1");
    let race_oid = String::from_utf8_lossy(&race_oid_out.stdout)
        .trim()
        .to_string();

    let pre_head_sym = run_libra_command(&["symbolic-ref", "HEAD"], root).stdout;
    let pre_head_oid = run_libra_command(&["rev-parse", "HEAD"], root).stdout;
    let pre_main_oid = run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout;
    let pre_main_meta =
        run_libra_command(&["--json", "metadata", "list", "--branch", "main"], root).stdout;
    let pre_main_reflog =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/main"], root).stdout;
    let pre_head_reflog = run_libra_command(&["--json", "reflog", "show", "HEAD"], root).stdout;

    let out = run_libra_command_with_env(
        &["branch", "--git-compat", "-m", "main", "A"],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BRANCH_RENAME_RACE", "create-dest-before-txn"),
            ("LIBRA_TEST_BRANCH_RENAME_RACE_OID", race_oid.as_str()),
        ],
    );
    assert!(
        !out.status.success(),
        "concurrent destination creation before write txn must cause rename to fail"
    );

    // Injected target `A` and its OID must remain persisted.
    let post_a = run_libra_command(&["rev-parse", "refs/heads/A"], root);
    assert_cli_success(&post_a, "injected destination A must still exist");
    assert_eq!(
        String::from_utf8_lossy(&post_a.stdout).trim(),
        race_oid,
        "injected destination A must preserve its injected OID"
    );

    // `refs/heads/main`, `HEAD`, `main`'s metadata, and `main`'s/HEAD's reflog must equal pre-injection state.
    assert_eq!(
        run_libra_command(&["symbolic-ref", "HEAD"], root).stdout,
        pre_head_sym
    );
    assert_eq!(
        run_libra_command(&["rev-parse", "HEAD"], root).stdout,
        pre_head_oid
    );
    assert_eq!(
        run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout,
        pre_main_oid
    );
    assert_eq!(
        run_libra_command(&["--json", "metadata", "list", "--branch", "main"], root).stdout,
        pre_main_meta
    );
    assert_eq!(
        run_libra_command(&["--json", "reflog", "show", "refs/heads/main"], root).stdout,
        pre_main_reflog
    );
    assert_eq!(
        run_libra_command(&["--json", "reflog", "show", "HEAD"], root).stdout,
        pre_head_reflog
    );
}

// ---------------------------------------------------------------------------
// F553-07 & F553-08 (issues/553.md): `branch --format %(contents:lines=N)`
// ---------------------------------------------------------------------------

#[test]
fn issue_553_contents_lines_shared() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "line1\nline2\nline3",
                "--no-verify",
            ],
            root,
        ),
        "commit multi-line message",
    );

    // AC1: N=1
    let out_1 = run_libra_command(&["branch", "--format=[%(contents:lines=1)]"], root);
    assert_cli_success(&out_1, "AC1 branch --format=[%(contents:lines=1)]");
    assert_eq!(
        String::from_utf8_lossy(&out_1.stdout),
        "[line1]\n",
        "AC1 N=1 output mismatch"
    );

    // AC2: N=+1
    let out_plus1 = run_libra_command(&["branch", "--format=[%(contents:lines=+1)]"], root);
    assert_cli_success(&out_plus1, "AC2 branch --format=[%(contents:lines=+1)]");
    assert_eq!(
        String::from_utf8_lossy(&out_plus1.stdout),
        "[line1]\n",
        "AC2 N=+1 output mismatch"
    );

    // AC3: N=4294967295 (u32::MAX; Git casts to int <= 0 and emits empty string)
    let out_max = run_libra_command(&["branch", "--format=[%(contents:lines=4294967295)]"], root);
    assert_cli_success(
        &out_max,
        "AC3 branch --format=[%(contents:lines=4294967295)]",
    );
    assert_eq!(
        String::from_utf8_lossy(&out_max.stdout),
        "[]\n",
        "AC3 N=4294967295 output mismatch"
    );

    // AC4-AC7: With branches, invalid N rejected before any stdout with exit 128 and Git-aligned message.
    for raw in ["", "-1", "abc", "4294967296"] {
        let fmt = format!("--format=%(refname) %(contents:lines={raw})");
        let out = run_libra_command(&["branch", &fmt], root);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(128),
            "invalid N={raw:?} must exit 128, stderr: {stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "invalid N={raw:?} must emit zero stdout, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        let expected = format!("fatal: positive value expected contents:lines={raw}");
        assert!(
            stderr.lines().next() == Some(expected.as_str()),
            "invalid N={raw:?} expected first stderr line {expected:?}, got: {stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "invalid N={raw:?} expected LBR-CLI-002, got: {stderr}"
        );
    }
}

#[test]
fn issue_553_contents_lines_empty_branch_invalid() {
    // Case A: freshly initialized repo (zero branches, unborn HEAD).
    let empty_repo = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init"], empty_repo.path()),
        "init empty repo",
    );

    // Case B: committed repo with a non-matching `--list` pattern (zero listed branches).
    let committed_repo = create_committed_repo_via_cli();

    let invalid_cases = ["", "-1", "abc", "4294967296"];
    for raw in invalid_cases {
        let fmt = format!("--format=%(refname) %(contents:lines={raw})");
        let expected = format!("fatal: positive value expected contents:lines={raw}");

        for (label, args, cwd) in [
            ("unborn", vec!["branch", fmt.as_str()], empty_repo.path()),
            (
                "empty-pattern",
                vec!["branch", "--list", "__no_such_branch__", fmt.as_str()],
                committed_repo.path(),
            ),
        ] {
            let out = run_libra_command(&args, cwd);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                out.status.code(),
                Some(128),
                "{label} invalid N={raw:?} must exit 128, stderr: {stderr}"
            );
            assert!(
                out.stdout.is_empty(),
                "{label} invalid N={raw:?} must emit zero stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
            assert!(
                stderr.lines().next() == Some(expected.as_str()),
                "{label} invalid N={raw:?} expected first stderr line {expected:?}, got: {stderr}"
            );
            assert!(
                stderr.contains("Error-Code: LBR-CLI-002"),
                "{label} invalid N={raw:?} expected LBR-CLI-002, got: {stderr}"
            );
        }
    }
}

#[test]
fn issue_553_contents_lines_whitespace_shared() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "line1\nline2\nline3",
                "--no-verify",
            ],
            root,
        ),
        "commit multi-line message",
    );

    // AC3: `branch --format` accepts leading whitespace `lines= 1` (exit 0) and matches Git.
    let out_lead = run_libra_command(&["branch", "--format=[%(contents:lines= 1)]"], root);
    assert_cli_success(&out_lead, "AC3 branch --format=[%(contents:lines= 1)]");
    assert_eq!(
        String::from_utf8_lossy(&out_lead.stdout),
        "[line1]\n",
        "AC3 leading whitespace output mismatch"
    );

    // AC4: With branches, trailing whitespace `lines=1 ` is rejected before output (exit 128).
    let out_trail = run_libra_command(
        &["branch", "--format=%(refname) %(contents:lines=1 )"],
        root,
    );
    let stderr_trail = String::from_utf8_lossy(&out_trail.stderr);
    assert_eq!(
        out_trail.status.code(),
        Some(128),
        "AC4 trailing whitespace must exit 128, stderr={stderr_trail}"
    );
    assert!(
        out_trail.stdout.is_empty(),
        "AC4 trailing whitespace must emit zero stdout, got: {:?}",
        String::from_utf8_lossy(&out_trail.stdout)
    );
    assert!(
        stderr_trail.lines().next() == Some("fatal: positive value expected contents:lines=1 "),
        "AC4 unexpected first stderr line: {stderr_trail}"
    );
    assert!(
        stderr_trail.contains("Error-Code: LBR-CLI-002"),
        "AC4 expected LBR-CLI-002: {stderr_trail}"
    );

    // AC5: With zero branches (unborn repo AND empty `--list` match), trailing whitespace `lines=1 ` is rejected before output (exit 128).
    let empty_repo = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init"], empty_repo.path()),
        "init empty repo",
    );
    for (label, args, cwd) in [
        (
            "unborn",
            vec!["branch", "--format=%(refname) %(contents:lines=1 )"],
            empty_repo.path(),
        ),
        (
            "empty-pattern",
            vec![
                "branch",
                "--list",
                "__no_such_branch__",
                "--format=%(refname) %(contents:lines=1 )",
            ],
            root,
        ),
    ] {
        let out = run_libra_command(&args, cwd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(128),
            "AC5 {label} trailing whitespace must exit 128, stderr={stderr}"
        );
        assert!(
            out.stdout.is_empty(),
            "AC5 {label} trailing whitespace must emit zero stdout, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            stderr.lines().next() == Some("fatal: positive value expected contents:lines=1 "),
            "AC5 {label} unexpected first stderr line: {stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "AC5 {label} expected LBR-CLI-002: {stderr}"
        );
    }
}

#[test]
fn issue_553_contents_edges_shared() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let tree_out = run_libra_command(&["rev-parse", "HEAD^{tree}"], root);
    assert_cli_success(&tree_out, "rev-parse HEAD^{tree}");
    let tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    // Commit with blank line on `main`
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "line1\n\nline3\n",
                "--no-verify",
            ],
            root,
        ),
        "commit on main with blank line",
    );

    // Branch `nolf` with no trailing LF
    let raw_nolf = format!(
        "tree {tree}\nauthor Test <test@example.com> 1700000000 +0000\ncommitter Test <test@example.com> 1700000000 +0000\n\nno-lf-1\nno-lf-2"
    );
    let ho = run_libra_command_with_stdin(
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        root,
        &raw_nolf,
    );
    assert_cli_success(&ho, "hash-object nolf commit");
    let nolf_oid = String::from_utf8_lossy(&ho.stdout).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["branch", "nolf", &nolf_oid], root),
        "create branch nolf",
    );

    // AC7: `branch --format` with multiple N values in the same format (and blank/no-LF edges).
    let out = run_libra_command(
        &[
            "branch",
            "--format=%(refname:short)|%(contents:lines=1)|%(contents:lines=2)|%(contents:lines=3)",
        ],
        root,
    );
    assert_cli_success(&out, "AC7 branch --format multi-N");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "main|line1|line1\n    |line1\n    \n    line3\nnolf|no-lf-1|no-lf-1\n    no-lf-2|no-lf-1\n    no-lf-2\n"
    );
}

#[test]
fn issue_553_if_validation_shared() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "branch other",
    );

    let empty_repo = tempfile::tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init"], empty_repo.path()),
        "init empty repo",
    );

    let assert_dup_then_rejected = |label: &str, args: &[&str], cwd: &Path| {
        let out = run_libra_command(args, cwd);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(129),
            "{label}: expected exit 129, stderr={stderr}"
        );
        // AC4: No partial stdout on format error.
        assert!(
            out.stdout.is_empty(),
            "{label}: expected 0-byte stdout, got: {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            stderr.contains("format: %(then) atom used more than once"),
            "{label}: expected duplicate %(then) diagnostic, stderr={stderr}"
        );
        assert!(
            stderr.contains("Error-Code: LBR-CLI-002"),
            "{label}: expected LBR-CLI-002, stderr={stderr}"
        );
    };

    // AC1: With branches, `branch --format` rejects duplicate `%(then)` before any output.
    assert_dup_then_rejected(
        "AC1 with branches (false cond)",
        &["branch", "--format=%(if) %(then) %(then) %(end)"],
        root,
    );
    assert_dup_then_rejected(
        "AC1 with branches (true cond)",
        &[
            "branch",
            "--format=%(refname) %(if)%(refname)%(then)a%(then)b%(end)",
        ],
        root,
    );

    // AC2: With zero branches (unborn repo AND empty `--list` pattern), rejects duplicate `%(then)` before any output.
    assert_dup_then_rejected(
        "AC2 zero branches (unborn)",
        &["branch", "--format=%(if) %(then) %(then) %(end)"],
        empty_repo.path(),
    );
    assert_dup_then_rejected(
        "AC2 zero branches (empty --list match)",
        &[
            "branch",
            "--list",
            "__no_such_branch__",
            "--format=%(if) %(then) %(then) %(end)",
        ],
        root,
    );

    // AC3: Unselected branch containing duplicate `%(then)` (both unselected else and unselected then) is rejected before any output.
    assert_dup_then_rejected(
        "AC3 unselected else-branch",
        &[
            "branch",
            "--format=%(refname)%(if)%(refname)%(then)ok%(else)%(if) %(then) %(then) %(end)%(end)",
        ],
        root,
    );
    assert_dup_then_rejected(
        "AC3 unselected then-branch",
        &[
            "branch",
            "--format=%(refname)%(if) %(then)%(if) %(then) %(then) %(end)%(else)ok%(end)",
        ],
        root,
    );
}

// ---------------------------------------------------------------------------
// BR-11 (plan-20261117-branch.md / #690): `branch --copy` copies reflog and
// all non-encrypted `branch.*` config atomically with rollback on failure
// ---------------------------------------------------------------------------

fn setup_br11_fixture(env: &[(&str, &str)]) -> tempfile::TempDir {
    let repo = setup_br09_fixture(env);
    let root = repo.path();
    assert_cli_success(
        &run_libra_command_with_env(&["config", "branch.topic.rebase", "true"], root, env),
        "config rebase",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.pushRemote", "upstream"],
            root,
            env,
        ),
        "config pushRemote",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "branch.topic.dummy", "Hello"], root, env),
        "config dummy",
    );
    repo
}

#[test]
fn copy_preserves_reflog_and_all_config() {
    let env: &[(&str, &str)] = &[];
    let repo = setup_br11_fixture(env);
    let root = repo.path();

    #[cfg(not(feature = "storage-redb"))]
    let snap_before = br09_read_snap(root);

    let pre_reflog_json =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/topic"], root);
    assert_cli_success(&pre_reflog_json, "pre reflog show topic");
    let pre_json: serde_json::Value =
        serde_json::from_slice(&pre_reflog_json.stdout).expect("parse pre reflog json");
    let pre_entries = pre_json["data"]["entries"]
        .as_array()
        .expect("entries array");
    assert!(
        pre_entries.len() >= 3,
        "precondition: topic reflog must have at least 3 entries, got {}",
        pre_entries.len()
    );

    let copy_out = run_libra_command(&["branch", "-c", "topic", "copy"], root);
    assert_cli_success(&copy_out, "branch -c topic copy");

    // Verify copied reflog & config via CLI (works on both SQLite and Redb).
    let copy_reflog_json =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/copy"], root);
    assert_cli_success(&copy_reflog_json, "post reflog show copy");
    let copy_json: serde_json::Value =
        serde_json::from_slice(&copy_reflog_json.stdout).expect("parse copy reflog json");
    let copy_entries = copy_json["data"]["entries"]
        .as_array()
        .expect("copy entries array");
    assert_eq!(copy_entries.len(), pre_entries.len() + 1);
    assert_eq!(
        copy_entries[0]["message"].as_str(),
        Some("Branch: copied refs/heads/topic to refs/heads/copy"),
        "AC2 newest reflog entry message"
    );

    // Source reflog remains intact.
    let topic_reflog_after =
        run_libra_command(&["--json", "reflog", "show", "refs/heads/topic"], root);
    assert_cli_success(&topic_reflog_after, "post reflog show topic");
    let topic_json_after: serde_json::Value =
        serde_json::from_slice(&topic_reflog_after.stdout).expect("parse topic after reflog json");
    assert_eq!(
        topic_json_after["data"]["entries"]
            .as_array()
            .expect("topic entries after")
            .len(),
        pre_entries.len(),
        "AC3 source topic reflog count unchanged"
    );

    // All non-encrypted branch.copy.* config keys (including dummy, custom-key, multi).
    let multi_copy = run_libra_command(&["config", "get", "--all", "branch.copy.multi"], root);
    assert_cli_success(&multi_copy, "config get --all branch.copy.multi");
    assert_eq!(
        String::from_utf8_lossy(&multi_copy.stdout),
        "a\nb\na\n",
        "AC4 multi-value order and duplicates preserved"
    );
    for (key, expected) in [
        ("branch.copy.remote", "origin"),
        ("branch.copy.merge", "refs/heads/topic"),
        ("branch.copy.description", "keep"),
        ("branch.copy.rebase", "true"),
        ("branch.copy.pushRemote", "upstream"),
        ("branch.copy.dummy", "Hello"),
        ("branch.copy.custom-key", "x"),
        ("branch.topic.dummy", "Hello"),
        ("branch.topic.custom-key", "x"),
    ] {
        let out = run_libra_command(&["config", "get", key], root);
        assert_cli_success(&out, key);
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            expected,
            "config {key}"
        );
    }

    // Current branch stays `topic`.
    let current = run_libra_command(&["branch", "--show-current"], root);
    assert_cli_success(&current, "branch --show-current");
    assert_eq!(String::from_utf8_lossy(&current.stdout).trim(), "topic");

    // Full SQLite 5-table assertions for AC1–AC6.
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after = br09_read_snap(root);

        let topic_before: Vec<_> = snap_before
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/topic")
            .map(|r| (&r.1, &r.2, &r.3, &r.4, r.5, &r.6, &r.7, &r.8))
            .collect();
        let topic_after: Vec<_> = snap_after
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/topic")
            .map(|r| (&r.1, &r.2, &r.3, &r.4, r.5, &r.6, &r.7, &r.8))
            .collect();
        let copy_after_all: Vec<_> = snap_after
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/copy")
            .collect();
        assert_eq!(copy_after_all.len(), topic_before.len() + 1);

        // AC1: 8-field comparison of all copied rows excluding the appended last row.
        let copy_prefix: Vec<_> = copy_after_all[..copy_after_all.len() - 1]
            .iter()
            .map(|r| (&r.1, &r.2, &r.3, &r.4, r.5, &r.6, &r.7, &r.8))
            .collect();
        assert_eq!(
            copy_prefix, topic_before,
            "AC1 copied reflog entries must match pre-copy 8 fields"
        );

        // AC2: last reflog row message.
        let last_row = copy_after_all.last().expect("last reflog row");
        assert_eq!(
            last_row.7, "Branch: copied refs/heads/topic to refs/heads/copy",
            "AC2 final reflog message"
        );

        // AC3: source reflog rows field-for-field unchanged.
        assert_eq!(
            topic_after, topic_before,
            "AC3 source topic reflog rows must be unchanged"
        );

        // AC4: exact id-ordered non-encrypted branch.copy.* config_kv sequence.
        let expected_copy_cfg: Vec<(String, String, i64)> = snap_before
            .config_kv
            .iter()
            .filter(|(k, _, enc)| *enc == 0 && k.starts_with("branch.topic."))
            .map(|(k, v, enc)| {
                let suffix = k.strip_prefix("branch.topic.").unwrap();
                (format!("branch.copy.{suffix}"), v.clone(), *enc)
            })
            .collect();
        let actual_copy_cfg: Vec<(String, String, i64)> = snap_after
            .config_kv
            .iter()
            .filter(|(k, _, enc)| *enc == 0 && k.starts_with("branch.copy."))
            .cloned()
            .collect();
        assert_eq!(
            actual_copy_cfg, expected_copy_cfg,
            "AC4 id-ordered non-encrypted branch.copy.* config_kv sequence"
        );

        // AC5: branch.topic.* rows field-for-field unchanged.
        let topic_cfg_before: Vec<_> = snap_before
            .config_kv
            .iter()
            .filter(|(k, _, _)| k.starts_with("branch.topic."))
            .cloned()
            .collect();
        let topic_cfg_after: Vec<_> = snap_after
            .config_kv
            .iter()
            .filter(|(k, _, _)| k.starts_with("branch.topic."))
            .cloned()
            .collect();
        assert_eq!(
            topic_cfg_after, topic_cfg_before,
            "AC5 branch.topic.* rows must be unchanged"
        );

        // AC6: reference table equality (all rows including HEAD + new `copy` branch).
        let topic_commit = snap_before
            .reference
            .iter()
            .find(|(name, kind, _, remote)| {
                name.as_deref() == Some("topic") && kind == "Branch" && remote.is_none()
            })
            .expect("topic branch row")
            .2
            .clone();
        let mut expected_refs: Vec<_> = snap_before.reference.clone();
        expected_refs.push((
            Some("copy".to_string()),
            "Branch".to_string(),
            topic_commit,
            None,
        ));
        expected_refs.sort();
        let mut actual_refs: Vec<_> = snap_after.reference.clone();
        actual_refs.sort();
        assert_eq!(
            actual_refs, expected_refs,
            "AC6 reference table must equal pre-copy rows plus copy branch"
        );
    }
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn copy_partial_failure_rollback() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let repo = setup_br11_fixture(&env);
    let root = repo.path();

    // Install SQLite trigger FI on `BEFORE INSERT ON reflog WHEN NEW.ref_name = 'refs/heads/copy'`.
    let url = format!(
        "sqlite://{}?mode=rw",
        root.join(".libra").join("libra.db").display()
    );
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect sqlite");
        db.execute_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "CREATE TRIGGER br_fi BEFORE INSERT ON reflog WHEN NEW.ref_name = 'refs/heads/copy' BEGIN SELECT RAISE(ABORT, 'br-fi'); END;".to_string(),
        ))
        .await
        .expect("install br_fi trigger");
        db.close().await.ok();
    });

    let snap_before = br09_read_snap(root);
    let out = run_libra_command_with_env(&["branch", "-c", "topic", "copy"], root, &env);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "AC7 copy must fail when reflog insert fails"
    );
    assert!(
        stderr.contains("br-fi"),
        "AC7 stderr must contain injected failure marker 'br-fi': {stderr}"
    );
    let snap_after = br09_read_snap(root);
    assert_eq!(
        snap_after, snap_before,
        "AC7 SNAP before and after failed copy must be identical"
    );
}

// ---------------------------------------------------------------------------
// BR-12 (plan-20261117-branch.md / #691): `branch -c` same-name branch copy
// ---------------------------------------------------------------------------

#[test]
fn copy_same_name_succeeds() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m2"], root),
        "branch --create-reflog m2",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.m2.dummy", "Hello"], root),
        "config branch.m2.dummy Hello",
    );

    // AC1 / AC3 / AC5: explicit `libra branch -c m2 m2` while on `main`.
    let pre1_reflog = run_libra_command(&["--json", "reflog", "show", "refs/heads/m2"], root);
    assert_cli_success(&pre1_reflog, "pre1 reflog show m2");
    let pre1_json: serde_json::Value =
        serde_json::from_slice(&pre1_reflog.stdout).expect("parse pre1 reflog json");
    let pre1_entries = pre1_json["data"]["entries"]
        .as_array()
        .expect("pre1 entries")
        .clone();

    #[cfg(not(feature = "storage-redb"))]
    let snap1_before = br09_read_snap(root);

    let out1 = run_libra_command(&["branch", "-c", "m2", "m2"], root);
    assert_eq!(
        out1.status.code(),
        Some(0),
        "AC1 `branch -c m2 m2` must exit 0, stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );

    let post1_reflog = run_libra_command(&["--json", "reflog", "show", "refs/heads/m2"], root);
    assert_cli_success(&post1_reflog, "post1 reflog show m2");
    let post1_json: serde_json::Value =
        serde_json::from_slice(&post1_reflog.stdout).expect("parse post1 reflog json");
    let post1_entries = post1_json["data"]["entries"]
        .as_array()
        .expect("post1 entries");
    assert_eq!(post1_entries.len(), pre1_entries.len() + 1);
    assert_eq!(
        post1_entries[0]["message"].as_str(),
        Some("Branch: copied refs/heads/m2 to refs/heads/m2"),
        "AC5 newest entry message"
    );
    let dummy1 = run_libra_command(&["config", "get", "branch.m2.dummy"], root);
    assert_cli_success(&dummy1, "config get branch.m2.dummy after AC1");
    assert_eq!(String::from_utf8_lossy(&dummy1.stdout).trim(), "Hello");

    #[cfg(not(feature = "storage-redb"))]
    {
        let snap1_after = br09_read_snap(root);
        assert_eq!(
            snap1_after.reference, snap1_before.reference,
            "AC3 reference"
        );
        assert_eq!(
            snap1_after.config_kv, snap1_before.config_kv,
            "AC3 config_kv"
        );
        assert_eq!(snap1_after.config, snap1_before.config, "AC3 config");
        assert_eq!(
            snap1_after.metadata_kv, snap1_before.metadata_kv,
            "AC3 metadata_kv"
        );
        let before_rows: Vec<_> = snap1_before
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/m2")
            .collect();
        let after_rows: Vec<_> = snap1_after
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/m2")
            .collect();
        assert_eq!(after_rows.len(), before_rows.len() + 1, "AC5 reflog len");
        assert_eq!(
            &after_rows[..before_rows.len()],
            before_rows.as_slice(),
            "AC5 existing reflog rows unchanged"
        );
        assert_eq!(
            after_rows.last().expect("last row").7,
            "Branch: copied refs/heads/m2 to refs/heads/m2",
            "AC5 appended reflog message"
        );
    }

    // AC2 / AC4 / AC6: implicit `libra branch -c m2` while on `m2`.
    assert_cli_success(&run_libra_command(&["switch", "m2"], root), "switch m2");

    let pre2_reflog = run_libra_command(&["--json", "reflog", "show", "refs/heads/m2"], root);
    assert_cli_success(&pre2_reflog, "pre2 reflog show m2");
    let pre2_json: serde_json::Value =
        serde_json::from_slice(&pre2_reflog.stdout).expect("parse pre2 reflog json");
    let pre2_entries = pre2_json["data"]["entries"]
        .as_array()
        .expect("pre2 entries")
        .clone();

    #[cfg(not(feature = "storage-redb"))]
    let snap2_before = br09_read_snap(root);

    let out2 = run_libra_command(&["branch", "-c", "m2"], root);
    assert_eq!(
        out2.status.code(),
        Some(0),
        "AC2 `branch -c m2` on m2 must exit 0, stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );

    let post2_reflog = run_libra_command(&["--json", "reflog", "show", "refs/heads/m2"], root);
    assert_cli_success(&post2_reflog, "post2 reflog show m2");
    let post2_json: serde_json::Value =
        serde_json::from_slice(&post2_reflog.stdout).expect("parse post2 reflog json");
    let post2_entries = post2_json["data"]["entries"]
        .as_array()
        .expect("post2 entries");
    assert_eq!(post2_entries.len(), pre2_entries.len() + 1);
    assert_eq!(
        post2_entries[0]["message"].as_str(),
        Some("Branch: copied refs/heads/m2 to refs/heads/m2"),
        "AC6 newest entry message"
    );
    let dummy2 = run_libra_command(&["config", "get", "branch.m2.dummy"], root);
    assert_cli_success(&dummy2, "config get branch.m2.dummy after AC2");
    assert_eq!(String::from_utf8_lossy(&dummy2.stdout).trim(), "Hello");

    #[cfg(not(feature = "storage-redb"))]
    {
        let snap2_after = br09_read_snap(root);
        assert_eq!(
            snap2_after.reference, snap2_before.reference,
            "AC4 reference"
        );
        assert_eq!(
            snap2_after.config_kv, snap2_before.config_kv,
            "AC4 config_kv"
        );
        assert_eq!(snap2_after.config, snap2_before.config, "AC4 config");
        assert_eq!(
            snap2_after.metadata_kv, snap2_before.metadata_kv,
            "AC4 metadata_kv"
        );
        let before_rows: Vec<_> = snap2_before
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/m2")
            .collect();
        let after_rows: Vec<_> = snap2_after
            .reflog
            .iter()
            .filter(|r| r.0 == "refs/heads/m2")
            .collect();
        assert_eq!(after_rows.len(), before_rows.len() + 1, "AC6 reflog len");
        assert_eq!(
            &after_rows[..before_rows.len()],
            before_rows.as_slice(),
            "AC6 existing reflog rows unchanged"
        );
        assert_eq!(
            after_rows.last().expect("last row").7,
            "Branch: copied refs/heads/m2 to refs/heads/m2",
            "AC6 appended reflog message"
        );
    }
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_copy_rollback_preserves_destination_reflog_config_and_metadata() {
    let repo = tempdir().expect("create redb copy rollback repo");
    let root = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Redb Tester"], root, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "redb@example.com"],
            root,
            &redb_env,
        ),
        "config user.email",
    );

    fs::write(root.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], root, &redb_env),
        "add base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], root, &redb_env),
        "commit c1",
    );
    let c1_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c1_out, "rev-parse c1");
    let c1 = String::from_utf8_lossy(&c1_out.stdout).trim().to_string();

    // Create source branch `topic` with its own commit, reflog, config, and metadata.
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "--create-reflog", "topic"], root, &redb_env),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "topic"], root, &redb_env),
        "switch topic",
    );
    fs::write(root.join("topic.txt"), "topic\n").expect("write topic");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "topic.txt"], root, &redb_env),
        "add topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], root, &redb_env),
        "commit c2",
    );
    let c2_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c2_out, "rev-parse c2");
    let c2 = String::from_utf8_lossy(&c2_out.stdout).trim().to_string();
    assert_ne!(c1, c2);

    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.remote", "origin"],
            root,
            &redb_env,
        ),
        "config topic.remote",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.custom", "src-val"],
            root,
            &redb_env,
        ),
        "config topic.custom",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
            &redb_env,
        ),
        "metadata topic.owner",
    );

    // Return to main and create destination branches `dst` and `dst2` at `c1`.
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], root, &redb_env),
        "switch main",
    );
    for dst_name in ["dst", "dst2"] {
        assert_cli_success(
            &run_libra_command_with_env(&["branch", "--create-reflog", dst_name], root, &redb_env),
            "create dst branch",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", &format!("branch.{dst_name}.remote"), "upstream"],
                root,
                &redb_env,
            ),
            "config dst.remote",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", &format!("branch.{dst_name}.keep"), "dst-only"],
                root,
                &redb_env,
            ),
            "config dst.keep",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "owner", "bob"],
                root,
                &redb_env,
            ),
            "metadata dst.owner",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "tier", "prod"],
                root,
                &redb_env,
            ),
            "metadata dst.tier",
        );
    }

    let read_reflog = |branch: &str| -> Vec<serde_json::Value> {
        let out = run_libra_command_with_env(
            &["--json", "reflog", "show", &format!("refs/heads/{branch}")],
            root,
            &redb_env,
        );
        assert_cli_success(&out, &format!("reflog show {branch}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse reflog json");
        parsed["data"]["entries"]
            .as_array()
            .expect("entries array")
            .clone()
    };

    let read_metadata = |branch: &str| -> serde_json::Value {
        let out = run_libra_command_with_env(
            &["--json", "metadata", "list", "--branch", branch],
            root,
            &redb_env,
        );
        assert_cli_success(&out, &format!("metadata list {branch}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse metadata json");
        parsed["data"].clone()
    };

    // Case 1: `-c` CAS conflict must roll back copied config and metadata cleanly.
    let race_c_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_RACE", "update-dest-before-cas"),
        ("LIBRA_TEST_BRANCH_COPY_RACE_OID", c1.as_str()),
    ];
    let out_c =
        run_libra_command_with_env(&["branch", "-c", "topic", "raced-dst"], root, &race_c_env);
    assert!(!out_c.status.success(), "Redb -c must fail on CAS conflict");
    let stderr_c = String::from_utf8_lossy(&out_c.stderr);
    assert!(stderr_c.contains("already exists"), "{stderr_c}");
    assert!(stderr_c.contains("LBR-CONFLICT-002"), "{stderr_c}");
    assert!(!stderr_c.contains("LBR-IO-002"), "{stderr_c}");
    let raced_tip = run_libra_command_with_env(&["rev-parse", "raced-dst"], root, &redb_env);
    assert_cli_success(&raced_tip, "rev-parse raced-dst after CAS conflict");
    assert_eq!(
        String::from_utf8_lossy(&raced_tip.stdout).trim(),
        c1,
        "Redb -c must preserve the competing destination tip"
    );
    assert!(
        !run_libra_command_with_env(
            &["config", "get", "branch.raced-dst.remote"],
            root,
            &redb_env
        )
        .status
        .success(),
        "Redb -c rollback must remove branch.raced-dst.remote"
    );
    assert!(
        !run_libra_command_with_env(
            &["config", "get", "branch.raced-dst.custom"],
            root,
            &redb_env
        )
        .status
        .success(),
        "Redb -c rollback must remove branch.raced-dst.custom"
    );
    assert_eq!(
        read_metadata("raced-dst")["entries"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0,
        "Redb -c rollback must clear copied metadata on raced-dst"
    );

    // Case 2: `-C` CAS conflict must preserve prior destination reflog, config, and metadata.
    let dst_reflog_before = read_reflog("dst");
    assert!(
        !dst_reflog_before.is_empty(),
        "dst must have pre-existing reflog entries"
    );
    let dst_meta_before = read_metadata("dst");

    let race_force_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_RACE", "update-dest-before-cas"),
        ("LIBRA_TEST_BRANCH_COPY_RACE_OID", c2.as_str()),
    ];
    let out_cf =
        run_libra_command_with_env(&["branch", "-C", "topic", "dst"], root, &race_force_env);
    assert!(
        !out_cf.status.success(),
        "Redb -C must fail on CAS conflict"
    );
    let stderr_cf = String::from_utf8_lossy(&out_cf.stderr);
    assert!(stderr_cf.contains("concurrent modification"), "{stderr_cf}");
    assert!(stderr_cf.contains("LBR-IO-002"), "{stderr_cf}");
    assert!(!stderr_cf.contains("already exists"), "{stderr_cf}");
    assert_eq!(
        read_reflog("dst"),
        dst_reflog_before,
        "Redb -C CAS conflict must preserve destination reflog history"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst.remote"], root, &redb_env)
                .stdout
        )
        .trim(),
        "upstream",
        "Redb -C CAS conflict must restore branch.dst.remote"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst.keep"], root, &redb_env)
                .stdout
        )
        .trim(),
        "dst-only",
        "Redb -C CAS conflict must restore branch.dst.keep"
    );
    assert!(
        !run_libra_command_with_env(&["config", "get", "branch.dst.custom"], root, &redb_env)
            .status
            .success(),
        "Redb -C CAS conflict must remove copied branch.dst.custom"
    );
    assert_eq!(
        read_metadata("dst"),
        dst_meta_before,
        "Redb -C CAS conflict must restore destination metadata"
    );

    // Case 3: `-C` post-CAS stale reflog cleanup failure must roll back ref,
    // remove newly appended reflog rows, and preserve original destination
    // reflog, config, and metadata.
    let dst2_reflog_before = read_reflog("dst2");
    assert!(
        !dst2_reflog_before.is_empty(),
        "dst2 must have pre-existing reflog entries"
    );
    let dst2_meta_before = read_metadata("dst2");
    let fail_cleanup_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_FAIL", "stale-reflog-cleanup"),
    ];
    let out_cleanup_fail =
        run_libra_command_with_env(&["branch", "-C", "topic", "dst2"], root, &fail_cleanup_env);
    assert!(
        !out_cleanup_fail.status.success(),
        "Redb -C must fail when stale reflog cleanup fails"
    );
    let dst2_oid_after_fail = run_libra_command_with_env(&["rev-parse", "dst2"], root, &redb_env);
    assert_cli_success(&dst2_oid_after_fail, "rev-parse dst2 after cleanup failure");
    assert_eq!(
        String::from_utf8_lossy(&dst2_oid_after_fail.stdout).trim(),
        c1,
        "Redb -C cleanup failure must revert dst2 ref to original commit"
    );
    assert_eq!(
        read_reflog("dst2"),
        dst2_reflog_before,
        "Redb -C cleanup failure must preserve original dst2 reflog and drop appended rows"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst2.remote"], root, &redb_env)
                .stdout
        )
        .trim(),
        "upstream"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst2.keep"], root, &redb_env)
                .stdout
        )
        .trim(),
        "dst-only"
    );
    assert!(
        !run_libra_command_with_env(&["config", "get", "branch.dst2.custom"], root, &redb_env)
            .status
            .success()
    );
    assert_eq!(read_metadata("dst2"), dst2_meta_before);

    // Case 4: `-C` happy path on Redb replaces destination reflog/config/metadata cleanly.
    let topic_reflog = read_reflog("topic");
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "-C", "topic", "dst2"], root, &redb_env),
        "Redb branch -C topic dst2 happy path",
    );
    let dst2_oid_after_ok = run_libra_command_with_env(&["rev-parse", "dst2"], root, &redb_env);
    assert_cli_success(&dst2_oid_after_ok, "rev-parse dst2 after ok");
    assert_eq!(
        String::from_utf8_lossy(&dst2_oid_after_ok.stdout).trim(),
        c2
    );
    let dst2_reflog_after_ok = read_reflog("dst2");
    assert_eq!(
        dst2_reflog_after_ok.len(),
        topic_reflog.len() + 1,
        "Redb -C happy path must prune stale dst2 reflogs and retain topic reflog + copy entry"
    );
    assert_eq!(
        dst2_reflog_after_ok[0]["message"].as_str(),
        Some("Branch: copied refs/heads/topic to refs/heads/dst2")
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst2.remote"], root, &redb_env)
                .stdout
        )
        .trim(),
        "origin"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command_with_env(&["config", "get", "branch.dst2.custom"], root, &redb_env)
                .stdout
        )
        .trim(),
        "src-val"
    );
    assert!(
        !run_libra_command_with_env(&["config", "get", "branch.dst2.keep"], root, &redb_env)
            .status
            .success()
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_copy_rollback_preserves_concurrent_edits_and_reflog_history() {
    let repo = tempdir().expect("create redb copy concurrency repo");
    let root = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Redb Tester"], root, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "redb@example.com"],
            root,
            &redb_env,
        ),
        "config user.email",
    );

    fs::write(root.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], root, &redb_env),
        "add base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], root, &redb_env),
        "commit c1",
    );
    let c1_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c1_out, "rev-parse c1");
    let c1 = String::from_utf8_lossy(&c1_out.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["branch", "--create-reflog", "topic"], root, &redb_env),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "topic"], root, &redb_env),
        "switch topic",
    );
    fs::write(root.join("topic.txt"), "topic\n").expect("write topic");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "topic.txt"], root, &redb_env),
        "add topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], root, &redb_env),
        "commit c2",
    );
    let c2_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c2_out, "rev-parse c2");
    let c2 = String::from_utf8_lossy(&c2_out.stdout).trim().to_string();

    fs::write(root.join("extra.txt"), "extra\n").expect("write extra");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "extra.txt"], root, &redb_env),
        "add extra",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c3", "--no-verify"], root, &redb_env),
        "commit c3",
    );
    let c3_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c3_out, "rev-parse c3");
    let c3 = String::from_utf8_lossy(&c3_out.stdout).trim().to_string();

    // Reset `topic` back to `c2` while keeping `c3` as a valid commit OID.
    assert_cli_success(
        &run_libra_command_with_env(&["reset", "--hard", &c2], root, &redb_env),
        "reset topic to c2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], root, &redb_env),
        "switch main",
    );

    let cfg_get = |key: &str| -> Option<String> {
        let out = run_libra_command_with_env(&["config", "get", key], root, &redb_env);
        if out.status.success() {
            Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            None
        }
    };

    let meta_get = |branch: &str, key: &str| -> Option<String> {
        let out = run_libra_command_with_env(
            &["--json", "metadata", "list", "--branch", branch],
            root,
            &redb_env,
        );
        assert_cli_success(&out, &format!("metadata list {branch}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse metadata json");
        parsed["data"]["entries"].as_array().and_then(|arr| {
            arr.iter()
                .find(|e| e["key"].as_str() == Some(key))
                .and_then(|e| e["value"].as_str())
                .map(str::to_string)
        })
    };

    let read_reflog = |branch: &str| -> Vec<serde_json::Value> {
        let out = run_libra_command_with_env(
            &["--json", "reflog", "show", &format!("refs/heads/{branch}")],
            root,
            &redb_env,
        );
        assert_cli_success(&out, &format!("reflog show {branch}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse reflog json");
        parsed["data"]["entries"]
            .as_array()
            .expect("entries array")
            .clone()
    };

    // Seed source `topic` and destination branches `dst_cas`, `dst_post`, `dst_same_oid`.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.remote", "origin"],
            root,
            &redb_env,
        ),
        "config topic.remote",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.custom", "src-val"],
            root,
            &redb_env,
        ),
        "config topic.custom",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
            &redb_env,
        ),
        "metadata topic.owner",
    );
    for dst_name in ["dst_cas", "dst_post", "dst_same_oid"] {
        assert_cli_success(
            &run_libra_command_with_env(&["branch", "--create-reflog", dst_name], root, &redb_env),
            "create dst branch",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", &format!("branch.{dst_name}.remote"), "upstream"],
                root,
                &redb_env,
            ),
            "config dst.remote",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["config", &format!("branch.{dst_name}.keep"), "dst-only"],
                root,
                &redb_env,
            ),
            "config dst.keep",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "owner", "bob"],
                root,
                &redb_env,
            ),
            "metadata dst.owner",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "tier", "prod"],
                root,
                &redb_env,
            ),
            "metadata dst.tier",
        );
    }

    // 1) Pre-CAS conflict with concurrent source + destination config & metadata edits:
    // Ref CAS runs BEFORE config/metadata mutation, so neither source nor destination
    // concurrent edits are ever overwritten.
    let pre_cas_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_RACE", "update-dest-before-cas"),
        ("LIBRA_TEST_BRANCH_COPY_RACE_OID", c3.as_str()),
        ("LIBRA_TEST_BRANCH_COPY_RACE_EDITS", "1"),
    ];
    let out_pre =
        run_libra_command_with_env(&["branch", "-C", "topic", "dst_cas"], root, &pre_cas_env);
    assert!(!out_pre.status.success(), "pre-CAS race must fail");
    assert_eq!(
        cfg_get("branch.topic.custom").as_deref(),
        Some("src-concurrent")
    );
    assert_eq!(
        cfg_get("branch.dst_cas.remote").as_deref(),
        Some("dst-concurrent")
    );
    assert_eq!(
        meta_get("topic", "owner").as_deref(),
        Some("src-concurrent")
    );
    assert_eq!(
        meta_get("dst_cas", "owner").as_deref(),
        Some("dst-concurrent")
    );

    // Restore `topic` config/metadata for the next subcases.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "branch.topic.custom", "src-val"],
            root,
            &redb_env,
        ),
        "restore topic.custom",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
            &redb_env,
        ),
        "restore topic.owner",
    );

    // 2) Post-CAS stale-reflog cleanup failure with concurrent source edits,
    // concurrent destination edits, AND a concurrent destination ref+reflog update:
    // - Concurrent source config/metadata edits are untouched (copy rollback never touches source).
    // - Concurrent destination config/metadata edits + newly added keys are preserved via CAS.
    // - Unedited destination keys written by the failed copy ARE reverted.
    // - Concurrent destination ref (`c3`) and its reflog entry are preserved (atomic ref+reflog CAS).
    let post_cas_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE", "ref-and-edits"),
        ("LIBRA_TEST_BRANCH_COPY_POST_CAS_OID", c3.as_str()),
        ("LIBRA_TEST_BRANCH_COPY_FAIL", "stale-reflog-cleanup"),
    ];
    let out_post =
        run_libra_command_with_env(&["branch", "-C", "topic", "dst_post"], root, &post_cas_env);
    assert!(
        !out_post.status.success(),
        "post-CAS cleanup failure must fail"
    );

    // Source concurrent edits preserved:
    assert_eq!(
        cfg_get("branch.topic.custom").as_deref(),
        Some("src-post-cas")
    );
    assert_eq!(meta_get("topic", "owner").as_deref(), Some("src-post-cas"));

    // Destination concurrent edits + newly added keys preserved:
    assert_eq!(
        cfg_get("branch.dst_post.remote").as_deref(),
        Some("dst-post-cas")
    );
    assert_eq!(
        cfg_get("branch.dst_post.extra").as_deref(),
        Some("dst-extra-live")
    );
    assert_eq!(
        meta_get("dst_post", "owner").as_deref(),
        Some("dst-post-cas")
    );
    assert_eq!(
        meta_get("dst_post", "extra").as_deref(),
        Some("dst-extra-live")
    );

    // Unedited destination keys written/cleared by the failed copy were reverted:
    assert_eq!(cfg_get("branch.dst_post.keep").as_deref(), Some("dst-only"));
    assert_eq!(cfg_get("branch.dst_post.custom"), None);
    assert_eq!(meta_get("dst_post", "tier").as_deref(), Some("prod"));

    // Concurrent destination ref update and reflog row were preserved:
    let dst_post_oid = run_libra_command_with_env(&["rev-parse", "dst_post"], root, &redb_env);
    assert_cli_success(&dst_post_oid, "rev-parse dst_post");
    assert_eq!(String::from_utf8_lossy(&dst_post_oid.stdout).trim(), c3);
    let dst_post_reflog = read_reflog("dst_post");
    assert!(
        dst_post_reflog
            .iter()
            .any(|e| e["message"].as_str() == Some("concurrent post-cas branch update")),
        "concurrent post-CAS reflog entry must never be deleted on rollback: {dst_post_reflog:?}"
    );

    // 3) Post-CAS stale-reflog cleanup failure with a concurrent SAME-OID reflog
    // append: compensating ref CAS SUCCEEDS (reverts ref to `c1`), deletes ONLY
    // the exact reflog IDs written by THIS copy, and preserves BOTH the original
    // pre-copy reflog AND the concurrent same-OID reflog row!
    let same_oid_before = read_reflog("dst_same_oid");
    let same_oid_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE", "same-oid-reflog"),
        ("LIBRA_TEST_BRANCH_COPY_FAIL", "stale-reflog-cleanup"),
    ];
    let out_same_oid = run_libra_command_with_env(
        &["branch", "-C", "topic", "dst_same_oid"],
        root,
        &same_oid_env,
    );
    assert!(
        !out_same_oid.status.success(),
        "same-oid cleanup failure must fail"
    );
    let dst_same_oid = run_libra_command_with_env(&["rev-parse", "dst_same_oid"], root, &redb_env);
    assert_cli_success(&dst_same_oid, "rev-parse dst_same_oid");
    assert_eq!(
        String::from_utf8_lossy(&dst_same_oid.stdout).trim(),
        c1,
        "compensating ref CAS must revert dst_same_oid to original commit c1"
    );
    let same_oid_after = read_reflog("dst_same_oid");
    assert_eq!(
        same_oid_after.len(),
        same_oid_before.len() + 1,
        "rollback must delete ONLY exact copy reflog IDs, preserving original + concurrent rows: {same_oid_after:?}"
    );
    assert_eq!(
        same_oid_after[0]["message"].as_str(),
        Some("concurrent same-oid reflog entry"),
        "concurrent same-oid reflog row must be preserved"
    );
    assert!(
        !same_oid_after.iter().any(|e| {
            e["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("Branch: copied "))
        }),
        "failed copy's own reflog row must be removed"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_copy_rollback_detects_aba_ref_update_and_preserves_reflog() {
    let repo = tempdir().expect("create redb copy ABA repo");
    let root = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Redb Tester"], root, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "redb@example.com"],
            root,
            &redb_env,
        ),
        "config user.email",
    );

    fs::write(root.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], root, &redb_env),
        "add base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], root, &redb_env),
        "commit c1",
    );
    let c1_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c1_out, "rev-parse c1");
    let c1 = String::from_utf8_lossy(&c1_out.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["branch", "--create-reflog", "topic"], root, &redb_env),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "topic"], root, &redb_env),
        "switch topic",
    );
    fs::write(root.join("topic.txt"), "topic\n").expect("write topic");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "topic.txt"], root, &redb_env),
        "add topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], root, &redb_env),
        "commit c2",
    );
    let c2_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c2_out, "rev-parse c2");
    let c2 = String::from_utf8_lossy(&c2_out.stdout).trim().to_string();

    fs::write(root.join("extra.txt"), "extra\n").expect("write extra");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "extra.txt"], root, &redb_env),
        "add extra",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c3", "--no-verify"], root, &redb_env),
        "commit c3",
    );
    let c3_out = run_libra_command_with_env(&["rev-parse", "HEAD"], root, &redb_env);
    assert_cli_success(&c3_out, "rev-parse c3");
    let c3 = String::from_utf8_lossy(&c3_out.stdout).trim().to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["reset", "--hard", &c2], root, &redb_env),
        "reset topic to c2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], root, &redb_env),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "--create-reflog", "dst_aba"], root, &redb_env),
        "create dst_aba at c1",
    );

    // Concurrent ABA race: after Step 1 moves `dst_aba` from `c1` -> `c2`,
    // a concurrent writer moves `dst_aba` `c2` -> `c3` and back `c3` -> `c2`
    // before Step 4 fails. Compensation must detect the per-ref generation
    // mismatch (ABA) and leave BOTH the ref (`c2`) AND its reflog rows intact.
    let aba_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE", "ref-aba"),
        ("LIBRA_TEST_BRANCH_COPY_POST_CAS_OID", c3.as_str()),
        ("LIBRA_TEST_BRANCH_COPY_FAIL", "stale-reflog-cleanup"),
    ];
    let out = run_libra_command_with_env(&["branch", "-C", "topic", "dst_aba"], root, &aba_env);
    assert!(!out.status.success(), "post-CAS cleanup failure must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("concurrent modification"),
        "expected ABA rollback conflict to be surfaced in stderr, got: {stderr}"
    );

    let dst_oid_out = run_libra_command_with_env(&["rev-parse", "dst_aba"], root, &redb_env);
    assert_cli_success(&dst_oid_out, "rev-parse dst_aba");
    let dst_oid = String::from_utf8_lossy(&dst_oid_out.stdout)
        .trim()
        .to_string();
    assert_ne!(
        dst_oid, c1,
        "ABA rollback must NOT clobber dst_aba back to c1"
    );
    assert_eq!(
        dst_oid, c2,
        "dst_aba must remain at the concurrent ABA target c2"
    );

    let reflog_out = run_libra_command_with_env(
        &["--json", "reflog", "show", "refs/heads/dst_aba"],
        root,
        &redb_env,
    );
    assert_cli_success(&reflog_out, "reflog show dst_aba");
    let parsed: serde_json::Value =
        serde_json::from_slice(&reflog_out.stdout).expect("parse reflog json");
    let entries = parsed["data"]["entries"].as_array().expect("entries array");
    assert!(
        entries
            .iter()
            .any(|e| e["message"].as_str() == Some("concurrent aba move away")),
        "concurrent ABA move-away reflog entry must be preserved: {entries:?}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["message"].as_str() == Some("concurrent aba move back")),
        "concurrent ABA move-back reflog entry must be preserved: {entries:?}"
    );
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_copy_and_rollback_preserve_concurrent_type_only_metadata_edits() {
    let repo = tempdir().expect("create redb metadata type-only concurrency repo");
    let root = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Redb Tester"], root, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "redb@example.com"],
            root,
            &redb_env,
        ),
        "config user.email",
    );

    fs::write(root.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], root, &redb_env),
        "add base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], root, &redb_env),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "--create-reflog", "topic"], root, &redb_env),
        "branch topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "topic"], root, &redb_env),
        "switch topic",
    );
    fs::write(root.join("topic.txt"), "topic\n").expect("write topic");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "topic.txt"], root, &redb_env),
        "add topic",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], root, &redb_env),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], root, &redb_env),
        "switch main",
    );

    assert_cli_success(
        &run_libra_command_with_env(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
            &redb_env,
        ),
        "metadata topic.owner",
    );

    for dst_name in ["dst_copy_type", "dst_rb_type"] {
        assert_cli_success(
            &run_libra_command_with_env(&["branch", "--create-reflog", dst_name], root, &redb_env),
            "create dst branch",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "owner", "bob"],
                root,
                &redb_env,
            ),
            "metadata dst.owner",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["metadata", "set", "--branch", dst_name, "tier", "prod"],
                root,
                &redb_env,
            ),
            "metadata dst.tier",
        );
    }

    let meta_get_typed = |branch: &str, key: &str| -> Option<(String, String)> {
        let out = run_libra_command_with_env(
            &["--json", "metadata", "list", "--branch", branch],
            root,
            &redb_env,
        );
        assert_cli_success(&out, &format!("metadata list {branch}"));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("parse metadata json");
        parsed["data"]["entries"].as_array().and_then(|arr| {
            arr.iter()
                .find(|e| e["key"].as_str() == Some(key))
                .and_then(|e| {
                    Some((
                        e["value"].as_str()?.to_string(),
                        e["value_type"].as_str()?.to_string(),
                    ))
                })
        })
    };

    // 1) Concurrent type-only edits BEFORE Step 2 metadata CAS:
    // `tier` changes ("prod", "text") -> ("prod", "json") (copy wants to delete it),
    // `owner` changes ("bob", "text") -> ("bob", "json") (copy wants to overwrite it).
    // Full `(value, value_type)` CAS must detect both type-only changes and leave
    // BOTH keys untouched!
    let pre_meta_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_COPY_PRE_META_RACE", "type-only-edit"),
    ];
    let copy_out = run_libra_command_with_env(
        &["branch", "-C", "topic", "dst_copy_type"],
        root,
        &pre_meta_env,
    );
    assert_cli_success(&copy_out, "branch -C topic dst_copy_type");
    assert_eq!(
        meta_get_typed("dst_copy_type", "tier"),
        Some(("prod".to_string(), "json".to_string())),
        "copy Step 2 deletion CAS must NOT delete a key whose value_type changed concurrently"
    );
    assert_eq!(
        meta_get_typed("dst_copy_type", "owner"),
        Some(("bob".to_string(), "json".to_string())),
        "copy Step 2 upsert CAS must NOT overwrite a key whose value_type changed concurrently"
    );

    // 2) Concurrent type-only edit AFTER Step 2 writes `owner = ("alice", "text")`
    // and BEFORE Step 4 fails and triggers rollback:
    // `owner` changes ("alice", "text") -> ("alice", "json").
    // Rollback's full `(value, value_type)` CAS must detect the conflict and
    // preserve `("alice", "json")`, while reverting untouched `tier` back to
    // `("prod", "text")`.
    let post_meta_env = [
        ("LIBRA_STORAGE_BACKEND", "redb"),
        ("LIBRA_TEST", "1"),
        (
            "LIBRA_TEST_BRANCH_COPY_POST_CAS_RACE",
            "meta-type-only-edit",
        ),
        ("LIBRA_TEST_BRANCH_COPY_FAIL", "stale-reflog-cleanup"),
    ];
    let rb_out = run_libra_command_with_env(
        &["branch", "-C", "topic", "dst_rb_type"],
        root,
        &post_meta_env,
    );
    assert!(
        !rb_out.status.success(),
        "post-CAS cleanup failure must fail"
    );
    assert_eq!(
        meta_get_typed("dst_rb_type", "owner"),
        Some(("alice".to_string(), "json".to_string())),
        "rollback CAS must NOT overwrite a key whose value_type changed concurrently"
    );
    assert_eq!(
        meta_get_typed("dst_rb_type", "tier"),
        Some(("prod".to_string(), "text".to_string())),
        "rollback CAS must still restore untouched destination metadata keys"
    );
}

// ---------------------------------------------------------------------------
// BR-13 (plan-20261117-branch.md / #692): `branch -c -f` / `--copy --force`
// ---------------------------------------------------------------------------

fn br13_copy_dir_recursive(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).expect("create target dir");
    for entry in fs::read_dir(src).expect("read src dir") {
        let entry = entry.expect("dir entry");
        let ty = entry.file_type().expect("file type");
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            br13_copy_dir_recursive(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), dst_path).expect("copy file");
        }
    }
}

fn br13_setup_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("create BR-13 fixture");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );
    fs::write(root.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "existing"], root),
        "create existing at c1",
    );
    fs::write(root.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "topic"], root),
        "create topic at c2",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.remote", "origin"], root),
        "set branch.topic.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.merge", "refs/heads/topic"], root),
        "set branch.topic.merge",
    );
    assert_cli_success(
        &run_libra_command(
            &["metadata", "set", "--branch", "topic", "owner", "alice"],
            root,
        ),
        "set topic metadata",
    );
    repo
}

#[cfg(not(feature = "storage-redb"))]
#[allow(clippy::type_complexity)]
fn br13_assert_sqlite_snap_equiv(lhs_root: &Path, rhs_root: &Path, label: &str) {
    let lhs = br09_read_snap(lhs_root);
    let rhs = br09_read_snap(rhs_root);
    assert_eq!(lhs.reference, rhs.reference, "{label}: reference table");
    assert_eq!(lhs.config_kv, rhs.config_kv, "{label}: config_kv table");
    assert_eq!(lhs.config, rhs.config, "{label}: config table");
    let strip_reflog_ts = |rows: &[(
        String,
        String,
        String,
        String,
        String,
        i64,
        String,
        String,
        Option<String>,
    )]| {
        rows.iter()
            .map(|r| {
                (
                    r.0.clone(),
                    r.1.clone(),
                    r.2.clone(),
                    r.3.clone(),
                    r.4.clone(),
                    r.6.clone(),
                    r.7.clone(),
                    r.8.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        strip_reflog_ts(&lhs.reflog),
        strip_reflog_ts(&rhs.reflog),
        "{label}: reflog table"
    );
    assert_eq!(
        lhs.metadata_kv, rhs.metadata_kv,
        "{label}: metadata_kv table"
    );
}

fn br13_assert_cli_state_equiv(lhs_root: &Path, rhs_root: &Path, label: &str) {
    let refs_l = run_libra_command(&["show-ref"], lhs_root);
    let refs_r = run_libra_command(&["show-ref"], rhs_root);
    assert_cli_success(&refs_l, "show-ref lhs");
    assert_cli_success(&refs_r, "show-ref rhs");
    assert_eq!(refs_l.stdout, refs_r.stdout, "{label}: show-ref");

    let cfg_l = run_libra_command(&["config", "--list"], lhs_root);
    let cfg_r = run_libra_command(&["config", "--list"], rhs_root);
    assert_cli_success(&cfg_l, "config --list lhs");
    assert_cli_success(&cfg_r, "config --list rhs");
    assert_eq!(cfg_l.stdout, cfg_r.stdout, "{label}: config --list");

    let meta_l = run_libra_command(
        &["--json", "metadata", "list", "--branch", "existing"],
        lhs_root,
    );
    let meta_r = run_libra_command(
        &["--json", "metadata", "list", "--branch", "existing"],
        rhs_root,
    );
    assert_cli_success(&meta_l, "metadata list lhs");
    assert_cli_success(&meta_r, "metadata list rhs");
    let ml: serde_json::Value = serde_json::from_slice(&meta_l.stdout).expect("meta lhs json");
    let mr: serde_json::Value = serde_json::from_slice(&meta_r.stdout).expect("meta rhs json");
    let extract_meta = |v: &serde_json::Value| -> Vec<(String, String, String)> {
        v["data"]["entries"]
            .as_array()
            .expect("meta entries")
            .iter()
            .map(|e| {
                (
                    e["key"].as_str().unwrap_or("").to_string(),
                    e["value"].as_str().unwrap_or("").to_string(),
                    e["value_type"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    };
    assert_eq!(extract_meta(&ml), extract_meta(&mr), "{label}: metadata");

    let rl_l = run_libra_command(
        &["--json", "reflog", "show", "refs/heads/existing"],
        lhs_root,
    );
    let rl_r = run_libra_command(
        &["--json", "reflog", "show", "refs/heads/existing"],
        rhs_root,
    );
    assert_cli_success(&rl_l, "reflog lhs");
    assert_cli_success(&rl_r, "reflog rhs");
    let rjl: serde_json::Value = serde_json::from_slice(&rl_l.stdout).expect("reflog lhs json");
    let rjr: serde_json::Value = serde_json::from_slice(&rl_r.stdout).expect("reflog rhs json");
    let extract_rl = |v: &serde_json::Value| -> Vec<(String, String, String)> {
        v["data"]["entries"]
            .as_array()
            .expect("reflog entries")
            .iter()
            .map(|e| {
                (
                    e["old_oid"].as_str().unwrap_or("").to_string(),
                    e["new_oid"].as_str().unwrap_or("").to_string(),
                    e["summary"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    };
    assert_eq!(extract_rl(&rjl), extract_rl(&rjr), "{label}: reflog");
}

#[test]
fn copy_with_force_flag() {
    // AC1: `branch -c -f topic existing` == `branch -C topic existing` on byte-identical repo clone.
    {
        let tested = br13_setup_fixture();
        let control = tempdir().expect("create AC1 control");
        br13_copy_dir_recursive(tested.path(), control.path());

        let out_tested =
            run_libra_command(&["branch", "-c", "-f", "topic", "existing"], tested.path());
        assert_cli_success(&out_tested, "AC1 branch -c -f topic existing");
        let out_control = run_libra_command(&["branch", "-C", "topic", "existing"], control.path());
        assert_cli_success(&out_control, "AC1 branch -C topic existing");

        br13_assert_cli_state_equiv(tested.path(), control.path(), "AC1 -c -f vs -C");
        #[cfg(not(feature = "storage-redb"))]
        br13_assert_sqlite_snap_equiv(tested.path(), control.path(), "AC1 -c -f vs -C");
    }

    // AC2: `branch --copy --force topic existing` == `branch -C topic existing`.
    {
        let tested = br13_setup_fixture();
        let control = tempdir().expect("create AC2 control");
        br13_copy_dir_recursive(tested.path(), control.path());

        let out_tested = run_libra_command(
            &["branch", "--copy", "--force", "topic", "existing"],
            tested.path(),
        );
        assert_cli_success(&out_tested, "AC2 branch --copy --force topic existing");
        let out_control = run_libra_command(&["branch", "-C", "topic", "existing"], control.path());
        assert_cli_success(&out_control, "AC2 branch -C topic existing");

        br13_assert_cli_state_equiv(tested.path(), control.path(), "AC2 --copy --force vs -C");
        #[cfg(not(feature = "storage-redb"))]
        br13_assert_sqlite_snap_equiv(tested.path(), control.path(), "AC2 --copy --force vs -C");
    }

    // AC3 & AC4: `branch -f` == `branch`, and `branch --list -f` == `branch --list`.
    {
        let repo = br13_setup_fixture();
        let bare = run_libra_command(&["branch"], repo.path());
        assert_cli_success(&bare, "baseline branch");
        let with_f = run_libra_command(&["branch", "-f"], repo.path());
        assert_cli_success(&with_f, "AC3 branch -f");
        assert_eq!(
            with_f.stdout, bare.stdout,
            "AC3 branch -f must match branch"
        );

        let list = run_libra_command(&["branch", "--list"], repo.path());
        assert_cli_success(&list, "baseline branch --list");
        let list_f = run_libra_command(&["branch", "--list", "-f"], repo.path());
        assert_cli_success(&list_f, "AC4 branch --list -f");
        assert_eq!(
            list_f.stdout, list.stdout,
            "AC4 branch --list -f must match branch --list"
        );
    }
}

// ---------------------------------------------------------------------------
// BR-29 (plan-20261117-branch.md / #684 5/9): `branch` `@{push}` name interpretation
// ---------------------------------------------------------------------------

fn br29_setup_push_fp() -> (tempfile::TempDir, tempfile::TempDir, tempfile::TempDir) {
    let origin = tempdir().expect("origin");
    let op = origin.path();
    init_repo_via_cli(op);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], op),
        "origin name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], op),
        "origin email",
    );
    fs::write(op.join("a.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], op), "origin add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "origin main", "--no-verify"], op),
        "origin main commit",
    );
    for (br, content) in [
        ("topic", "origin topic\n"),
        ("feature", "origin feature\n"),
        ("published", "origin published\n"),
    ] {
        assert_cli_success(&run_libra_command(&["switch", "-c", br], op), br);
        fs::write(op.join("a.txt"), content).expect("write branch file");
        assert_cli_success(&run_libra_command(&["add", "a.txt"], op), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", br, "--no-verify"], op),
            br,
        );
        assert_cli_success(&run_libra_command(&["switch", "main"], op), "switch main");
    }

    let other = tempdir().expect("other");
    let otp = other.path();
    init_repo_via_cli(otp);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], otp),
        "other name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], otp),
        "other email",
    );
    fs::write(otp.join("b.txt"), "other main\n").expect("write other");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], otp), "other add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other main", "--no-verify"], otp),
        "other commit",
    );

    let local = tempdir().expect("local");
    let lp = local.path();
    init_repo_via_cli(lp);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], lp),
        "local name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], lp),
        "local email",
    );
    fs::write(lp.join("l.txt"), "local c1\n").expect("write local c1");
    assert_cli_success(&run_libra_command(&["add", "l.txt"], lp), "local add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local c1", "--no-verify"], lp),
        "local c1",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "scratch"], lp),
        "branch scratch",
    );
    assert_cli_success(&run_libra_command(&["branch", "up"], lp), "branch up");
    assert_cli_success(&run_libra_command(&["branch", "topic"], lp), "branch topic");

    fs::write(lp.join("l.txt"), "local c2\n").expect("write local c2");
    assert_cli_success(&run_libra_command(&["add", "l.txt"], lp), "local add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local c2", "--no-verify"], lp),
        "local c2",
    );
    assert_cli_success(&run_libra_command(&["branch", "two"], lp), "branch two");

    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &op.to_string_lossy()], lp),
        "add origin",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "other", &otp.to_string_lossy()], lp),
        "add other",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], lp), "fetch origin");
    assert_cli_success(&run_libra_command(&["fetch", "other"], lp), "fetch other");

    assert_cli_success(
        &run_libra_command(&["config", "push.default", "upstream"], lp),
        "set push.default=upstream",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], lp),
        "branch.main.remote=origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/main"], lp),
        "branch.main.merge=refs/heads/main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.remote", "origin"], lp),
        "branch.topic.remote=origin",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.topic.merge", "refs/heads/topic"], lp),
        "branch.topic.merge=refs/heads/topic",
    );

    (local, origin, other)
}

#[test]
fn branch_push_name_interpretation() {
    // AC5: `branch -f scratch @{push}` sets `scratch` to `refs/remotes/origin/main`.
    {
        let (local, _origin, _other) = br29_setup_push_fp();
        let lp = local.path();
        let expected = String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], lp).stdout,
        )
        .trim()
        .to_string();
        assert_cli_success(
            &run_libra_command(&["branch", "-f", "scratch", "@{push}"], lp),
            "AC5 branch -f scratch @{push}",
        );
        let actual =
            String::from_utf8_lossy(&run_libra_command(&["rev-parse", "scratch"], lp).stdout)
                .trim()
                .to_string();
        assert_eq!(actual, expected, "AC5 scratch must match origin/main");
    }

    // AC6: `branch --set-upstream-to=topic@{push}` sets `branch.main.merge=refs/heads/topic`.
    {
        let (local, _origin, _other) = br29_setup_push_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["branch", "--set-upstream-to=topic@{push}"], lp),
            "AC6 branch --set-upstream-to=topic@{push}",
        );
        let merge = run_libra_command(&["config", "get", "branch.main.merge"], lp);
        assert_cli_success(&merge, "get branch.main.merge");
        assert_eq!(
            String::from_utf8_lossy(&merge.stdout).trim(),
            "refs/heads/topic",
            "AC6 branch.main.merge must be refs/heads/topic"
        );
    }

    // AC7: local upstream `up` (`branch.main.remote=.`, `merge=refs/heads/up`):
    // `branch -f @{push} two` updates `up` to `two`'s commit ID.
    {
        let (local, _origin, _other) = br29_setup_push_fp();
        let lp = local.path();
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.remote", "."], lp),
            "AC7 branch.main.remote=.",
        );
        assert_cli_success(
            &run_libra_command(&["config", "branch.main.merge", "refs/heads/up"], lp),
            "AC7 branch.main.merge=refs/heads/up",
        );
        let two_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "two"], lp).stdout)
            .trim()
            .to_string();
        assert_cli_success(
            &run_libra_command(&["branch", "-f", "@{push}", "two"], lp),
            "AC7 branch -f @{push} two",
        );
        let up_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "up"], lp).stdout)
            .trim()
            .to_string();
        assert_eq!(up_oid, two_oid, "AC7 up must point to two");
    }

    // AC8: remote tracking `@{push}` (`refs/remotes/origin/main`):
    // `branch -f @{push} two` fails non-zero and leaves SNAP unchanged.
    {
        let (local, _origin, _other) = br29_setup_push_fp();
        let lp = local.path();
        let snap_before = br04_repo_snap(lp);
        let out = run_libra_command(&["branch", "-f", "@{push}", "two"], lp);
        assert!(
            !out.status.success(),
            "AC8 remote-tracking @{{push}} as local branch name must fail"
        );
        let snap_after = br04_repo_snap(lp);
        assert_eq!(snap_after, snap_before, "AC8 SNAP must remain unchanged");
    }
}

/// BR-14 (plan-20261117-branch.md / #693): `-i` short flag alias for
/// `--ignore-case` in both `--list <pattern>` and default branch listing.
#[test]
fn short_ignore_case_flag() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["a", "Alpha", "beta"] {
        assert_cli_success(
            &run_libra_command(&["branch", name], root),
            &format!("create branch {name}"),
        );
    }

    // AC1: `libra branch -i --list 'a*'` outputs `"  a\n  Alpha\n"`.
    let filtered = run_libra_command(&["branch", "-i", "--list", "a*"], root);
    assert_cli_success(&filtered, "AC1 branch -i --list 'a*'");
    assert_eq!(
        String::from_utf8_lossy(&filtered.stdout),
        "  a\n  Alpha\n",
        "AC1 stdout must match case-insensitive sorted listing"
    );

    // AC2: `libra branch -i` stdout is byte-identical to `libra branch --ignore-case`.
    let short_out = run_libra_command(&["branch", "-i"], root);
    assert_cli_success(&short_out, "AC2 branch -i");
    let long_out = run_libra_command(&["branch", "--ignore-case"], root);
    assert_cli_success(&long_out, "AC2 branch --ignore-case");
    assert_eq!(
        short_out.stdout, long_out.stdout,
        "AC2 `branch -i` must be byte-identical to `branch --ignore-case`"
    );
}

/// BR-15 (plan-20261117-branch.md / #694): `--show-current` stays silent
/// (empty stdout and stderr, exit 0) on detached HEAD, while printing `<name>\n`
/// on attached and unborn branches.
#[test]
fn show_current_detached_silent() {
    // Repo A: committed repo on `main`, then detached HEAD.
    let repo_a = create_committed_repo_via_cli();
    let root_a = repo_a.path();

    // AC3: attached branch `main` outputs `"main\n"`.
    let attached = run_libra_command(&["branch", "--show-current"], root_a);
    assert_cli_success(&attached, "AC3 branch --show-current on main");
    assert_eq!(
        String::from_utf8_lossy(&attached.stdout),
        "main\n",
        "AC3 attached stdout mismatch"
    );

    // Detach HEAD and verify precondition `rev-parse --abbrev-ref HEAD == HEAD`.
    let head_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root_a).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &head_oid], root_a),
        "detach HEAD",
    );
    let abbrev = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], root_a);
    assert_cli_success(&abbrev, "precondition rev-parse --abbrev-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&abbrev.stdout).trim(),
        "HEAD",
        "precondition: HEAD must be detached"
    );

    // AC1 & AC2: detached HEAD outputs empty stdout and empty stderr with exit 0.
    let detached = run_libra_command(&["branch", "--show-current"], root_a);
    assert_cli_success(&detached, "AC1/AC2 branch --show-current on detached HEAD");
    assert!(
        detached.stdout.is_empty(),
        "AC1 expected empty stdout on detached HEAD, got: {:?}",
        String::from_utf8_lossy(&detached.stdout)
    );
    assert!(
        detached.stderr.is_empty(),
        "AC2 expected empty stderr on detached HEAD, got: {:?}",
        String::from_utf8_lossy(&detached.stderr)
    );

    // Repo B: unborn branch (`libra init` with no commits).
    let repo_b = tempfile::tempdir().expect("tempdir for unborn repo");
    assert_cli_success(
        &run_libra_command(&["init"], repo_b.path()),
        "init unborn repo",
    );
    // AC4: unborn `main` outputs `"main\n"`.
    let unborn = run_libra_command(&["branch", "--show-current"], repo_b.path());
    assert_cli_success(&unborn, "AC4 branch --show-current on unborn main");
    assert_eq!(
        String::from_utf8_lossy(&unborn.stdout),
        "main\n",
        "AC4 unborn stdout mismatch"
    );
}

/// BR-16 (plan-20261117-branch.md / #695): repeatable `--merged` (union) and
/// `--no-merged` (exclude reachable from any target).
#[test]
fn repeated_merged_filters() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let commit_file = |file: &str, content: &str, msg: &str| {
        std::fs::write(root.join(file), content).expect("write file");
        assert_cli_success(&run_libra_command(&["add", file], root), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], root),
            msg,
        );
    };

    // main at root r.
    // a1 = r -> x1, tipA = x1 -> x2.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "a1", "main"], root),
        "a1",
    );
    commit_file("a1.txt", "x1\n", "x1");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "tipA", "a1"], root),
        "tipA",
    );
    commit_file("a2.txt", "x2\n", "x2");

    // b1 = r -> y1, tipB = y1 -> y2.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "b1", "main"], root),
        "b1",
    );
    commit_file("b1.txt", "y1\n", "y1");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "tipB", "b1"], root),
        "tipB",
    );
    commit_file("b2.txt", "y2\n", "y2");

    // lone = r -> z1.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "lone", "main"], root),
        "lone",
    );
    commit_file("lone.txt", "z1\n", "z1");

    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");

    let parse_names = |stdout: &[u8]| -> std::collections::BTreeSet<String> {
        String::from_utf8_lossy(stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                line.strip_prefix("* ")
                    .or_else(|| line.strip_prefix("  "))
                    .unwrap_or(line)
                    .trim()
                    .to_string()
            })
            .collect()
    };

    // AC1: `--merged tipA --merged tipB` yields `{main, a1, tipA, b1, tipB}`.
    let merged = run_libra_command(&["branch", "--merged", "tipA", "--merged", "tipB"], root);
    assert_cli_success(&merged, "AC1 branch --merged tipA --merged tipB");
    let expected_merged: std::collections::BTreeSet<String> = ["main", "a1", "tipA", "b1", "tipB"]
        .into_iter()
        .map(String::from)
        .collect();
    assert_eq!(
        parse_names(&merged.stdout),
        expected_merged,
        "AC1 repeated --merged must return union of merged branches"
    );

    // AC2: `--no-merged tipA --no-merged tipB` yields `{lone}`.
    let no_merged = run_libra_command(
        &["branch", "--no-merged", "tipA", "--no-merged", "tipB"],
        root,
    );
    assert_cli_success(&no_merged, "AC2 branch --no-merged tipA --no-merged tipB");
    let expected_no_merged: std::collections::BTreeSet<String> =
        ["lone"].into_iter().map(String::from).collect();
    assert_eq!(
        parse_names(&no_merged.stdout),
        expected_no_merged,
        "AC2 repeated --no-merged must exclude branches merged into any target"
    );
}

/// BR-17 (plan-20261117-branch.md / #696): `libra branch --forked <pattern>`
/// (literal + wildcard, repeatable union, positional pattern narrowing,
/// `--no-merged` + `--format`, and unknown literal branch rejection).
#[test]
fn forked_branch_listing() {
    // Build remote `forked-upstream` with `main`, `one`, `two` all at `base`.
    let upstream_remote = create_committed_repo_via_cli();
    let up = upstream_remote.path();
    assert_cli_success(&run_libra_command(&["branch", "one"], up), "remote one");
    assert_cli_success(&run_libra_command(&["branch", "two"], up), "remote two");

    // Build remote `forked-other` with branch `foreign`.
    let other_remote = create_committed_repo_via_cli();
    let op = other_remote.path();
    std::fs::write(op.join("other.txt"), "foreign\n").expect("write other.txt");
    assert_cli_success(&run_libra_command(&["add", "other.txt"], op), "add other");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "foreign commit", "--no-verify"], op),
        "commit foreign",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "foreign"], op),
        "remote foreign",
    );

    // Build local repository matching Git `t/t3200-branch.sh:1760-1791`:
    // clone `forked-upstream` so `main` starts at `base` tracking `origin/main`,
    // then fetch `other`.
    let local_parent = tempfile::tempdir().expect("tempdir for local repo parent");
    let lp = local_parent.path().join("local");
    assert_cli_success(
        &run_libra_command(
            &["clone", &up.to_string_lossy(), &lp.to_string_lossy()],
            local_parent.path(),
        ),
        "clone forked-upstream",
    );
    let lp = lp.as_path();
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], lp),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], lp),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "other", &op.to_string_lossy()], lp),
        "remote add other",
    );
    assert_cli_success(&run_libra_command(&["fetch", "other"], lp), "fetch other");

    // Create `local-base` (untracked) and tracked branches.
    assert_cli_success(
        &run_libra_command(&["branch", "local-base", "main"], lp),
        "create local-base",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "local-one", "origin/one"], lp),
        "create local-one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "local-two", "origin/two"], lp),
        "create local-two",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "local-foreign", "other/foreign"], lp),
        "create local-foreign",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "local-onbase", "local-base"], lp),
        "create local-onbase",
    );

    // Advance `local-one` and `local-foreign` by one commit each.
    assert_cli_success(
        &run_libra_command(&["switch", "local-one"], lp),
        "switch local-one",
    );
    std::fs::write(lp.join("one.txt"), "local one\n").expect("write one.txt");
    assert_cli_success(&run_libra_command(&["add", "one.txt"], lp), "add one.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local one commit", "--no-verify"], lp),
        "commit local-one",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "local-foreign"], lp),
        "switch local-foreign",
    );
    std::fs::write(lp.join("foreign.txt"), "local foreign\n").expect("write foreign.txt");
    assert_cli_success(
        &run_libra_command(&["add", "foreign.txt"], lp),
        "add foreign.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local foreign commit", "--no-verify"], lp),
        "commit local-foreign",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], lp), "switch main");

    // AC1: `libra branch --forked origin/one --format='%(refname:short)'` -> `local-one\n`.
    let ac1 = run_libra_command(
        &[
            "branch",
            "--forked",
            "origin/one",
            "--format=%(refname:short)",
        ],
        lp,
    );
    assert_cli_success(&ac1, "AC1 --forked origin/one");
    assert_eq!(
        String::from_utf8_lossy(&ac1.stdout),
        "local-one\n",
        "AC1 stdout mismatch"
    );

    // AC2: `--forked local-base --forked 'other/*'` -> `local-foreign\nlocal-onbase\n`.
    let ac2 = run_libra_command(
        &[
            "branch",
            "--forked",
            "local-base",
            "--forked",
            "other/*",
            "--format=%(refname:short)",
        ],
        lp,
    );
    assert_cli_success(&ac2, "AC2 repeated --forked union");
    assert_eq!(
        String::from_utf8_lossy(&ac2.stdout),
        "local-foreign\nlocal-onbase\n",
        "AC2 stdout mismatch"
    );

    // AC3: `--forked 'origin/*' --no-merged origin/one` -> `local-one\n`.
    let ac3 = run_libra_command(
        &[
            "branch",
            "--forked",
            "origin/*",
            "--no-merged",
            "origin/one",
            "--format=%(refname:short)",
        ],
        lp,
    );
    assert_cli_success(&ac3, "AC3 --forked + --no-merged + --format");
    assert_eq!(
        String::from_utf8_lossy(&ac3.stdout),
        "local-one\n",
        "AC3 stdout mismatch"
    );

    // AC4: `--forked 'origin/*' 'local-*'` -> `local-one\nlocal-two\n`.
    let ac4 = run_libra_command(
        &[
            "branch",
            "--forked",
            "origin/*",
            "local-*",
            "--format=%(refname:short)",
        ],
        lp,
    );
    assert_cli_success(&ac4, "AC4 --forked with positional pattern narrowing");
    assert_eq!(
        String::from_utf8_lossy(&ac4.stdout),
        "local-one\nlocal-two\n",
        "AC4 stdout mismatch"
    );

    // AC5: `--forked nope` exits non-zero and stderr contains `not a valid branch or pattern`.
    let ac5 = run_libra_command(&["branch", "--forked", "nope"], lp);
    assert!(
        !ac5.status.success(),
        "AC5 --forked nope must fail, stdout={}",
        String::from_utf8_lossy(&ac5.stdout)
    );
    let ac5_stderr = String::from_utf8_lossy(&ac5.stderr);
    assert!(
        ac5_stderr.contains("not a valid branch or pattern"),
        "AC5 expected stderr to contain 'not a valid branch or pattern', got:\n{ac5_stderr}"
    );
}

/// BR-18 (plan-20261117-branch.md / #699): `libra branch --sort=objecttype`
/// and `--sort=-objecttype` break ties ascending by refname, and
/// `--no-sort --sort=objecttype` clears configured `branch.sort=-refname`.
#[test]
fn sort_objecttype() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["b", "a", "c"] {
        assert_cli_success(
            &run_libra_command(&["branch", name], root),
            &format!("create branch {name}"),
        );
    }

    // AC1: `--sort=objecttype --format='%(refname:short)'` -> `a\nb\nc\nmain\n`.
    let ac1 = run_libra_command(
        &["branch", "--sort=objecttype", "--format=%(refname:short)"],
        root,
    );
    assert_cli_success(&ac1, "AC1 --sort=objecttype");
    assert_eq!(
        String::from_utf8_lossy(&ac1.stdout),
        "a\nb\nc\nmain\n",
        "AC1 stdout mismatch"
    );

    // AC2: `--sort=-objecttype --format='%(refname:short)'` -> `a\nb\nc\nmain\n`
    // (ties still break ascending by refname even when primary is reversed).
    let ac2 = run_libra_command(
        &["branch", "--sort=-objecttype", "--format=%(refname:short)"],
        root,
    );
    assert_cli_success(&ac2, "AC2 --sort=-objecttype");
    assert_eq!(
        String::from_utf8_lossy(&ac2.stdout),
        "a\nb\nc\nmain\n",
        "AC2 stdout mismatch"
    );

    // AC3: `branch.sort=-refname` and current branch `b`, then
    // `--no-sort --sort=objecttype` -> `"  a\n* b\n  c\n  main\n"`.
    assert_cli_success(
        &run_libra_command(&["config", "branch.sort", "--", "-refname"], root),
        "configure branch.sort=-refname",
    );
    assert_cli_success(&run_libra_command(&["switch", "b"], root), "switch b");

    let ac3 = run_libra_command(&["branch", "--no-sort", "--sort=objecttype"], root);
    assert_cli_success(&ac3, "AC3 --no-sort --sort=objecttype");
    assert_eq!(
        String::from_utf8_lossy(&ac3.stdout),
        "  a\n* b\n  c\n  main\n",
        "AC3 stdout mismatch"
    );
}

/// BR-19 (plan-20261117-branch.md / #700 1/3): repeatable `--sort` multi-key
/// priority (later key is primary, earlier key tie-breaks) and `--no-sort`
/// clearing all prior keys.
#[test]
fn repeated_sort_keys() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    let commit_at = |file: &str, content: &str, msg: &str, date: &str| {
        std::fs::write(root.join(file), content).expect("write commit file");
        assert_cli_success(&run_libra_command(&["add", file], root), "add");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                root,
                &[("GIT_COMMITTER_DATE", date), ("GIT_AUTHOR_DATE", date)],
            ),
            msg,
        );
    };

    // Commit `one` at 2020-01-01 with branches `b1`, `a1`.
    commit_at("one.txt", "one\n", "one", "2020-01-01T00:00:00Z");
    assert_cli_success(&run_libra_command(&["branch", "b1"], root), "branch b1");
    assert_cli_success(&run_libra_command(&["branch", "a1"], root), "branch a1");

    // Commit `two` at 2021-01-01 (`main`) with branches `z2`, `y2`.
    commit_at("two.txt", "two\n", "two", "2021-01-01T00:00:00Z");
    assert_cli_success(&run_libra_command(&["branch", "z2"], root), "branch z2");
    assert_cli_success(&run_libra_command(&["branch", "y2"], root), "branch y2");

    // AC1: `--sort=-refname --sort=-committerdate` -> `z2\ny2\nmain\nb1\na1\n`.
    let ac1 = run_libra_command(
        &[
            "branch",
            "--sort=-refname",
            "--sort=-committerdate",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&ac1, "AC1 repeated --sort");
    assert_eq!(
        String::from_utf8_lossy(&ac1.stdout),
        "z2\ny2\nmain\nb1\na1\n",
        "AC1 stdout mismatch"
    );

    // AC2: `--sort=-refname --no-sort --sort=committerdate` matches `--sort=committerdate`.
    let ac2 = run_libra_command(
        &[
            "branch",
            "--sort=-refname",
            "--no-sort",
            "--sort=committerdate",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&ac2, "AC2 --sort --no-sort --sort");
    let ac2_ref = run_libra_command(
        &[
            "branch",
            "--sort=committerdate",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&ac2_ref, "AC2 reference --sort=committerdate");
    assert_eq!(
        ac2.stdout, ac2_ref.stdout,
        "AC2 stdout must match reference"
    );

    // AC3: `--sort=-refname --no-sort` matches default refname order.
    let ac3 = run_libra_command(
        &[
            "branch",
            "--sort=-refname",
            "--no-sort",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&ac3, "AC3 --sort --no-sort");
    let ac3_ref = run_libra_command(&["branch", "--format=%(refname:short)"], root);
    assert_cli_success(&ac3_ref, "AC3 reference default order");
    assert_eq!(ac3.stdout, ac3_ref.stdout, "AC3 stdout must match default");
}

/// BR-20 (plan-20261117-branch.md / #700 2/3): `libra branch --format` shares
/// the `%(ahead-behind:<committish>)` atom engine with `for-each-ref`.
#[test]
fn format_ahead_behind_atom() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    let commit_file = |file: &str, content: &str, msg: &str| {
        std::fs::write(root.join(file), content).expect("write file");
        assert_cli_success(&run_libra_command(&["add", file], root), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], root),
            msg,
        );
    };

    // Fixture: main = c1 -> c2 -> c3; other = c1 -> o1.
    commit_file("c1.txt", "c1\n", "c1");
    assert_cli_success(
        &run_libra_command(&["branch", "other"], root),
        "branch other",
    );
    commit_file("c2.txt", "c2\n", "c2");
    commit_file("c3.txt", "c3\n", "c3");
    assert_cli_success(
        &run_libra_command(&["switch", "other"], root),
        "switch other",
    );
    commit_file("o1.txt", "o1\n", "o1");
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");

    // AC2: `libra branch --format='%(refname:short) %(ahead-behind:other)'`
    let ac2 = run_libra_command(
        &["branch", "--format=%(refname:short) %(ahead-behind:other)"],
        root,
    );
    assert_cli_success(&ac2, "AC2 branch --format ahead-behind");
    assert_eq!(
        String::from_utf8_lossy(&ac2.stdout),
        "main 2 1\nother 0 0\n",
        "AC2 stdout mismatch"
    );
}

/// BR-21 (plan-20261117-branch.md / #701): `libra branch --format` emits the
/// detached HEAD pseudo-entry first (`%(HEAD)`=`*`, `%(refname)` &
/// `%(refname:short)`=`(HEAD detached at <7-hex>)` or `from` after moving),
/// omits it when attached or with `-r`.
#[test]
fn format_includes_detached_head() {
    let setup_repo = || -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_cli_success(&run_libra_command(&["init"], root), "init");
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Test User"], root),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "test@example.com"], root),
            "config user.email",
        );

        std::fs::write(root.join("c1.txt"), "c1\n").expect("write c1");
        assert_cli_success(&run_libra_command(&["add", "c1.txt"], root), "add c1");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
            "commit c1",
        );
        let c1_out = run_libra_command(&["rev-parse", "HEAD"], root);
        assert_cli_success(&c1_out, "rev-parse c1");
        let c1 = String::from_utf8_lossy(&c1_out.stdout).trim().to_string();

        assert_cli_success(&run_libra_command(&["branch", "side"], root), "branch side");

        std::fs::write(root.join("c2.txt"), "c2\n").expect("write c2");
        assert_cli_success(&run_libra_command(&["add", "c2.txt"], root), "add c2");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
            "commit c2",
        );
        (dir, c1)
    };

    // Repo A: attached first (AC7), then detached at c1 (AC1–AC3, AC6, AC8).
    let (repo_a, c1_a) = setup_repo();
    let root_a = repo_a.path();
    let short_a: String = c1_a.chars().take(7).collect();

    // AC7: attached `main` has no pseudo-entry.
    let attached = run_libra_command(
        &["branch", "--format=%(HEAD)|%(refname)|%(refname:short)"],
        root_a,
    );
    assert_cli_success(&attached, "AC7 attached branch --format");
    let attached_stdout = String::from_utf8_lossy(&attached.stdout);
    let attached_col2: Vec<&str> = attached_stdout
        .lines()
        .map(|l| l.split('|').nth(1).unwrap_or(""))
        .collect();
    assert_eq!(
        attached_col2,
        vec!["refs/heads/main", "refs/heads/side"],
        "AC7 attached refname sequence mismatch"
    );

    // Detach at c1 (precondition: rev-parse --abbrev-ref HEAD == HEAD).
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &c1_a], root_a),
        "switch --detach c1 (repo A)",
    );
    let pre_a = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], root_a);
    assert_cli_success(&pre_a, "precondition rev-parse --abbrev-ref HEAD");
    assert_eq!(
        String::from_utf8_lossy(&pre_a.stdout).trim(),
        "HEAD",
        "precondition: repo A must be detached"
    );

    let out_a = run_libra_command(
        &["branch", "--format=%(HEAD)|%(refname)|%(refname:short)"],
        root_a,
    );
    assert_cli_success(&out_a, "AC1-AC3/AC6 repo A branch --format");
    let stdout_a = String::from_utf8_lossy(&out_a.stdout);
    let rows_a: Vec<Vec<&str>> = stdout_a
        .lines()
        .map(|line| line.split('|').collect())
        .collect();
    assert_eq!(rows_a.len(), 3, "repo A must emit 3 rows: {stdout_a}");
    let expected_at = format!("(HEAD detached at {short_a})");
    // AC1, AC2, AC3
    assert_eq!(rows_a[0][0], "*", "AC1 first field must be '*'");
    assert_eq!(rows_a[0][1], expected_at, "AC2 second field mismatch");
    assert_eq!(rows_a[0][2], expected_at, "AC3 third field mismatch");
    // AC6
    let col2_a: Vec<&str> = rows_a.iter().map(|r| r[1]).collect();
    assert_eq!(
        col2_a,
        vec![expected_at.as_str(), "refs/heads/main", "refs/heads/side"],
        "AC6 refname sequence mismatch"
    );

    // AC8: `-r --format='%(refname)'` with no remote-tracking branches -> empty stdout.
    let ac8 = run_libra_command(&["branch", "-r", "--format=%(refname)"], root_a);
    assert_cli_success(&ac8, "AC8 branch -r --format");
    assert!(
        ac8.stdout.is_empty(),
        "AC8 expected empty stdout on -r, got: {:?}",
        String::from_utf8_lossy(&ac8.stdout)
    );

    // Repo B: detach at c1 then commit once -> `(HEAD detached from <s>)` (AC4, AC5).
    let (repo_b, c1_b) = setup_repo();
    let root_b = repo_b.path();
    let short_b: String = c1_b.chars().take(7).collect();
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &c1_b], root_b),
        "switch --detach c1 (repo B)",
    );
    std::fs::write(root_b.join("d.txt"), "detached move\n").expect("write d.txt");
    assert_cli_success(&run_libra_command(&["add", "d.txt"], root_b), "add d.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "detached commit", "--no-verify"], root_b),
        "commit on detached HEAD",
    );

    let out_b = run_libra_command(
        &["branch", "--format=%(HEAD)|%(refname)|%(refname:short)"],
        root_b,
    );
    assert_cli_success(&out_b, "AC4-AC5 repo B branch --format");
    let stdout_b = String::from_utf8_lossy(&out_b.stdout);
    let first_b: Vec<&str> = stdout_b
        .lines()
        .next()
        .expect("repo B first line")
        .split('|')
        .collect();
    let expected_from = format!("(HEAD detached from {short_b})");
    assert_eq!(first_b[0], "*", "repo B first field must be '*'");
    assert_eq!(first_b[1], expected_from, "AC4 second field mismatch");
    assert_eq!(first_b[2], expected_from, "AC5 third field mismatch");
}

/// Shared fixture for BR-22 (`branch -r -d`/`-D`): local repo + local-path
/// remote `origin` with branches `feat` and `feat2`, fetched into `origin/*`,
/// plus a same-named local branch `feat` carrying `branch.feat.description=keep`
/// and a branch metadata entry.
fn setup_br22_fixture(env: &[(&str, &str)]) -> tempfile::TempDir {
    let workspace = tempfile::tempdir().expect("tempdir");
    let remote_dir = workspace.path().join("remote");
    let local_dir = workspace.path().join("local");
    std::fs::create_dir_all(&remote_dir).expect("mkdir remote");
    std::fs::create_dir_all(&local_dir).expect("mkdir local");

    let run_in = |dir: &std::path::Path, args: &[&str], label: &str| {
        let out = run_libra_command_with_env(args, dir, env);
        assert_cli_success(&out, label);
    };

    // Build remote repo with `main`, `feat`, `feat2`.
    run_in(&remote_dir, &["init"], "init remote");
    run_in(
        &remote_dir,
        &["config", "user.name", "Test User"],
        "remote name",
    );
    run_in(
        &remote_dir,
        &["config", "user.email", "test@example.com"],
        "remote email",
    );
    std::fs::write(remote_dir.join("base.txt"), "base\n").expect("write base");
    run_in(&remote_dir, &["add", "base.txt"], "add base");
    run_in(
        &remote_dir,
        &["commit", "-m", "base", "--no-verify"],
        "commit base",
    );

    run_in(&remote_dir, &["switch", "-c", "feat"], "switch -c feat");
    std::fs::write(remote_dir.join("feat.txt"), "feat\n").expect("write feat");
    run_in(&remote_dir, &["add", "feat.txt"], "add feat");
    run_in(
        &remote_dir,
        &["commit", "-m", "feat commit", "--no-verify"],
        "commit feat",
    );

    run_in(&remote_dir, &["switch", "main"], "switch main");
    run_in(&remote_dir, &["switch", "-c", "feat2"], "switch -c feat2");
    std::fs::write(remote_dir.join("feat2.txt"), "feat2\n").expect("write feat2");
    run_in(&remote_dir, &["add", "feat2.txt"], "add feat2");
    run_in(
        &remote_dir,
        &["commit", "-m", "feat2 commit", "--no-verify"],
        "commit feat2",
    );
    run_in(&remote_dir, &["switch", "main"], "switch back main");

    // Build local repo, add remote `origin`, fetch, and create local `feat`
    // with config & metadata that must stay untouched when deleting `origin/feat`.
    run_in(&local_dir, &["init"], "init local");
    run_in(
        &local_dir,
        &["config", "user.name", "Test User"],
        "local name",
    );
    run_in(
        &local_dir,
        &["config", "user.email", "test@example.com"],
        "local email",
    );
    std::fs::write(local_dir.join("local.txt"), "local\n").expect("write local");
    run_in(&local_dir, &["add", "local.txt"], "add local");
    run_in(
        &local_dir,
        &["commit", "-m", "local base", "--no-verify"],
        "commit local",
    );

    let remote_str = remote_dir.to_str().expect("utf-8 remote path");
    run_in(
        &local_dir,
        &["remote", "add", "origin", remote_str],
        "remote add origin",
    );
    run_in(&local_dir, &["fetch", "origin"], "fetch origin");

    run_in(&local_dir, &["branch", "feat"], "create local branch feat");
    run_in(
        &local_dir,
        &["config", "branch.feat.description", "keep"],
        "config branch.feat.description",
    );
    run_in(
        &local_dir,
        &["metadata", "set", "--branch", "feat", "owner", "keep-meta"],
        "metadata set feat owner",
    );

    workspace
}

/// BR-22 (plan-20261117-branch.md / #866 1/2): `libra branch -r -d` / `-D`
/// deletes `<remote>/<branch>` and its reflog without touching same-named local
/// branch state, and rejects missing names and full `refs/remotes/...` names
/// with zero side effects.
#[test]
fn delete_remote_tracking_branch() {
    let ws = setup_br22_fixture(&[]);
    let root = ws.path().join("local");

    // Precondition: reflog row for `refs/remotes/origin/feat` exists (written by fetch).
    let pre_reflog = run_libra_command(&["reflog", "show", "refs/remotes/origin/feat"], &root);
    assert_cli_success(
        &pre_reflog,
        "precondition reflog show refs/remotes/origin/feat",
    );
    assert!(
        !String::from_utf8_lossy(&pre_reflog.stdout)
            .trim()
            .is_empty(),
        "precondition: refs/remotes/origin/feat reflog must be non-empty before delete"
    );

    #[cfg(not(feature = "storage-redb"))]
    let snap_before_ac1 = {
        let snap = br09_read_snap(&root);
        assert!(
            snap.reflog
                .iter()
                .any(|row| row.0 == "refs/remotes/origin/feat"),
            "precondition: SNAP must contain reflog row for refs/remotes/origin/feat"
        );
        snap
    };

    // AC1: `libra branch -r -d origin/feat` prints `Deleted remote-tracking branch origin/feat (was <7-hex>).`
    let ac1 = run_libra_command(&["branch", "-r", "-d", "origin/feat"], &root);
    assert_cli_success(&ac1, "AC1 branch -r -d origin/feat");
    let ac1_stdout = String::from_utf8_lossy(&ac1.stdout);
    let line = ac1_stdout
        .lines()
        .find(|l| l.starts_with("Deleted remote-tracking branch origin/feat (was "))
        .unwrap_or_else(|| panic!("AC1 missing expected deleted line in stdout:\n{ac1_stdout}"));
    let prefix = "Deleted remote-tracking branch origin/feat (was ";
    let suffix = ").";
    let hex = line
        .strip_prefix(prefix)
        .and_then(|s| s.strip_suffix(suffix))
        .unwrap_or_else(|| panic!("AC1 line format mismatch: {line}"));
    assert_eq!(hex.len(), 7, "AC1 short oid must be 7 hex chars: {line}");
    assert!(
        hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "AC1 short oid must be lowercase hex: {line}"
    );

    // Verify via CLI on BOTH backends that remote ref & reflog are gone and local `feat` is intact.
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/origin/feat"],
            &root
        )
        .status
        .success(),
        "refs/remotes/origin/feat must be deleted"
    );
    let post_reflog = run_libra_command(&["reflog", "show", "refs/remotes/origin/feat"], &root);
    assert!(
        !post_reflog.status.success()
            || String::from_utf8_lossy(&post_reflog.stdout)
                .trim()
                .is_empty(),
        "refs/remotes/origin/feat reflog must be deleted"
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/heads/feat"], &root),
        "local branch feat must remain intact",
    );
    let desc_out = run_libra_command(&["config", "--get", "branch.feat.description"], &root);
    assert_cli_success(&desc_out, "branch.feat.description must remain intact");
    assert_eq!(String::from_utf8_lossy(&desc_out.stdout).trim(), "keep");
    let meta_out = run_libra_command(&["metadata", "get", "--branch", "feat", "owner"], &root);
    assert_cli_success(&meta_out, "metadata feat owner must remain intact");
    assert!(String::from_utf8_lossy(&meta_out.stdout).contains("keep-meta"));

    // AC2: exact SQLite 5-table SNAP diff.
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after_ac1 = br09_read_snap(&root);
        assert!(
            !snap_after_ac1.reference.iter().any(|r| {
                matches!(
                    r.0.as_deref(),
                    Some("feat") | Some("refs/remotes/origin/feat")
                ) && r.3.as_deref() == Some("origin")
            }),
            "AC2 reference row for refs/remotes/origin/feat must be absent"
        );
        assert!(
            !snap_after_ac1
                .reflog
                .iter()
                .any(|r| r.0 == "refs/remotes/origin/feat"),
            "AC2 reflog rows for refs/remotes/origin/feat must be absent"
        );
        let mut expected_before = snap_before_ac1.clone();
        expected_before.reference.retain(|r| {
            !(matches!(
                r.0.as_deref(),
                Some("feat") | Some("refs/remotes/origin/feat")
            ) && r.3.as_deref() == Some("origin"))
        });
        expected_before
            .reflog
            .retain(|r| r.0 != "refs/remotes/origin/feat");
        assert_eq!(
            snap_after_ac1, expected_before,
            "AC2 SNAP must differ ONLY by deleted reference & reflog rows"
        );
    }

    // AC3: `libra branch -r -D origin/feat2` deletes origin/feat2.
    let ac3 = run_libra_command(&["branch", "-r", "-D", "origin/feat2"], &root);
    assert_cli_success(&ac3, "AC3 branch -r -D origin/feat2");
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/origin/feat2"],
            &root
        )
        .status
        .success(),
        "AC3 refs/remotes/origin/feat2 must be deleted"
    );
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after_ac3 = br09_read_snap(&root);
        assert!(
            !snap_after_ac3.reference.iter().any(|r| {
                matches!(
                    r.0.as_deref(),
                    Some("feat2") | Some("refs/remotes/origin/feat2")
                ) && r.3.as_deref() == Some("origin")
            }),
            "AC3 reference table must not contain refs/remotes/origin/feat2"
        );
    }

    // AC4 & AC5: missing `origin/nope` fails with exact message and unchanged SNAP.
    #[cfg(not(feature = "storage-redb"))]
    let snap_before_ac4 = br09_read_snap(&root);
    let ac4 = run_libra_command(&["branch", "-r", "-d", "origin/nope"], &root);
    assert!(!ac4.status.success(), "AC4 expected non-zero exit");
    let ac4_stderr = String::from_utf8_lossy(&ac4.stderr);
    assert!(
        ac4_stderr.contains("remote-tracking branch 'origin/nope' not found"),
        "AC4 stderr mismatch: {ac4_stderr}"
    );
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after_ac4 = br09_read_snap(&root);
        assert_eq!(
            snap_after_ac4, snap_before_ac4,
            "AC5 SNAP must be unchanged after missing remote delete"
        );
    }

    // AC6: fresh fixture rejects full ref name `refs/remotes/origin/feat` with zero side effects.
    let ws6 = setup_br22_fixture(&[]);
    let root6 = ws6.path().join("local");
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/origin/feat"],
            &root6,
        ),
        "AC6 precondition: refs/remotes/origin/feat exists",
    );
    #[cfg(not(feature = "storage-redb"))]
    let snap_before_ac6 = br09_read_snap(&root6);

    let ac6 = run_libra_command(&["branch", "-r", "-d", "refs/remotes/origin/feat"], &root6);
    assert!(!ac6.status.success(), "AC6 full ref name must be rejected");
    let ac6_stderr = String::from_utf8_lossy(&ac6.stderr);
    assert!(
        ac6_stderr.contains("remote-tracking branch 'refs/remotes/origin/feat' not found"),
        "AC6 stderr mismatch: {ac6_stderr}"
    );
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/origin/feat"],
            &root6,
        ),
        "AC6 refs/remotes/origin/feat must remain intact after rejection",
    );
    #[cfg(not(feature = "storage-redb"))]
    {
        let snap_after_ac6 = br09_read_snap(&root6);
        assert_eq!(
            snap_after_ac6, snap_before_ac6,
            "AC6 SNAP must be unchanged after full-name rejection"
        );
    }
}

/// BR-22 AC7 & AC8: fault injection on BOTH `BEFORE DELETE ON reference` and
/// `BEFORE DELETE ON reflog` proves the remote-tracking branch and its reflog
/// are deleted atomically inside a single transaction.
#[cfg(feature = "storage-sqlite")]
#[test]
fn delete_remote_tracking_branch_rolls_back_midway_failure() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    let cases = [
        (
            "AC7",
            "CREATE TRIGGER br_fi BEFORE DELETE ON reference WHEN OLD.name IN ('feat', 'refs/remotes/origin/feat') AND OLD.remote = 'origin' BEGIN SELECT RAISE(ABORT, 'br-fi'); END;",
        ),
        (
            "AC8",
            "CREATE TRIGGER br_fi BEFORE DELETE ON reflog WHEN OLD.ref_name = 'refs/remotes/origin/feat' BEGIN SELECT RAISE(ABORT, 'br-fi'); END;",
        ),
    ];

    for (label, trigger_sql) in cases {
        let ws = setup_br22_fixture(&env);
        let root = ws.path().join("local");

        let pre_snap = br09_read_snap(&root);
        assert!(
            pre_snap
                .reflog
                .iter()
                .any(|row| row.0 == "refs/remotes/origin/feat"),
            "{label} precondition: refs/remotes/origin/feat reflog row must exist"
        );

        let url = format!(
            "sqlite://{}?mode=rw",
            root.join(".libra").join("libra.db").display()
        );
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                trigger_sql.to_string(),
            ))
            .await
            .expect("install br_fi trigger");
            db.close().await.ok();
        });

        let snap_before = br09_read_snap(&root);
        let out = run_libra_command_with_env(&["branch", "-r", "-d", "origin/feat"], &root, &env);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{label} delete must fail under FI");
        assert!(
            stderr.contains("br-fi"),
            "{label} stderr must contain 'br-fi': {stderr}"
        );
        let snap_after = br09_read_snap(&root);
        assert_eq!(
            snap_after, snap_before,
            "{label} SNAP before and after failed delete must be identical"
        );
    }
}

/// BR-23 (plan-20261117-branch.md / #700 3/3): `--sort=[-]ahead-behind:<rev>`
/// orders branches by `(ahead, behind)` tuple (breaking ties by earlier keys
/// then ascending refname), keeps the detached HEAD pseudo-entry first, and
/// rejects missing targets and empty specs with Git-matching diagnostics.
#[test]
fn sort_ahead_behind() {
    let init_repo = || -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        assert_cli_success(&run_libra_command(&["init"], root), "init");
        assert_cli_success(
            &run_libra_command(&["config", "user.name", "Test User"], root),
            "config user.name",
        );
        assert_cli_success(
            &run_libra_command(&["config", "user.email", "test@example.com"], root),
            "config user.email",
        );
        dir
    };
    let commit_in = |root: &std::path::Path, file: &str, content: &str, msg: &str| {
        std::fs::write(root.join(file), content).expect("write file");
        assert_cli_success(&run_libra_command(&["add", file], root), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", msg, "--no-verify"], root),
            msg,
        );
    };

    // Repo T (t3203#33 shape with detached HEAD at `h`).
    let repo_t = init_repo();
    let root_t = repo_t.path();
    commit_in(root_t, "r.txt", "r\n", "r");
    commit_in(root_t, "h.txt", "h\n", "h");
    let h_out = run_libra_command(&["rev-parse", "HEAD"], root_t);
    assert_cli_success(&h_out, "rev-parse h");
    let h_oid = String::from_utf8_lossy(&h_out.stdout).trim().to_string();
    let h_short: String = h_oid.chars().take(7).collect();

    assert_cli_success(
        &run_libra_command(&["branch", "ambiguous"], root_t),
        "branch ambiguous",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-two"], root_t),
        "branch branch-two",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "branch-one"], root_t),
        "switch -c branch-one",
    );
    commit_in(root_t, "b1.txt", "b1\n", "b1");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], root_t),
        "switch main",
    );
    commit_in(root_t, "m1.txt", "m1\n", "m1");
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &h_oid], root_t),
        "switch --detach h",
    );
    let pre_t = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], root_t);
    assert_cli_success(&pre_t, "precondition repo T detached");
    assert_eq!(String::from_utf8_lossy(&pre_t.stdout).trim(), "HEAD");

    // AC1: ascending `--sort=refname --sort=ahead-behind:HEAD`.
    let ac1 = run_libra_command(
        &[
            "branch",
            "--format=%(refname) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=ahead-behind:HEAD",
        ],
        root_t,
    );
    assert_cli_success(&ac1, "AC1 repo T ascending");
    assert_eq!(
        String::from_utf8_lossy(&ac1.stdout),
        format!(
            "(HEAD detached at {h_short}) 0 0\n\
             refs/heads/ambiguous 0 0\n\
             refs/heads/branch-two 0 0\n\
             refs/heads/branch-one 1 0\n\
             refs/heads/main 1 0\n"
        ),
        "AC1 stdout mismatch"
    );

    // AC2: descending `--sort=refname --sort=-ahead-behind:HEAD`.
    let ac2 = run_libra_command(
        &[
            "branch",
            "--format=%(refname) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=-ahead-behind:HEAD",
        ],
        root_t,
    );
    assert_cli_success(&ac2, "AC2 repo T descending");
    assert_eq!(
        String::from_utf8_lossy(&ac2.stdout),
        format!(
            "(HEAD detached at {h_short}) 0 0\n\
             refs/heads/branch-one 1 0\n\
             refs/heads/main 1 0\n\
             refs/heads/ambiguous 0 0\n\
             refs/heads/branch-two 0 0\n"
        ),
        "AC2 stdout mismatch"
    );

    // Repo U: main = c1->c2->c3 (HEAD); a at c1 (0 2); b = c1->b1 (1 2); c = c3->c4 (1 0).
    let repo_u = init_repo();
    let root_u = repo_u.path();
    commit_in(root_u, "c1.txt", "c1\n", "c1");
    assert_cli_success(&run_libra_command(&["branch", "a"], root_u), "branch a");
    assert_cli_success(&run_libra_command(&["branch", "b"], root_u), "branch b");
    commit_in(root_u, "c2.txt", "c2\n", "c2");
    commit_in(root_u, "c3.txt", "c3\n", "c3");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "c"], root_u),
        "switch -c c",
    );
    commit_in(root_u, "c4.txt", "c4\n", "c4");
    assert_cli_success(&run_libra_command(&["switch", "b"], root_u), "switch b");
    commit_in(root_u, "b1.txt", "b1\n", "b1");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], root_u),
        "switch main",
    );

    // AC3: ascending ahead then behind.
    let ac3 = run_libra_command(
        &[
            "branch",
            "--format=%(refname:short) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=ahead-behind:HEAD",
        ],
        root_u,
    );
    assert_cli_success(&ac3, "AC3 repo U ascending");
    assert_eq!(
        String::from_utf8_lossy(&ac3.stdout),
        "main 0 0\na 0 2\nc 1 0\nb 1 2\n",
        "AC3 stdout mismatch"
    );

    // AC4: descending ahead then behind.
    let ac4 = run_libra_command(
        &[
            "branch",
            "--format=%(refname:short) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=-ahead-behind:HEAD",
        ],
        root_u,
    );
    assert_cli_success(&ac4, "AC4 repo U descending");
    assert_eq!(
        String::from_utf8_lossy(&ac4.stdout),
        "b 1 2\nc 1 0\na 0 2\nmain 0 0\n",
        "AC4 stdout mismatch"
    );

    // AC5: missing target -> `failed to find 'nope'`.
    let ac5 = run_libra_command(&["branch", "--sort=ahead-behind:nope"], root_u);
    assert!(!ac5.status.success(), "AC5 expected non-zero exit");
    let ac5_stderr = String::from_utf8_lossy(&ac5.stderr);
    assert!(
        ac5_stderr.contains("failed to find 'nope'"),
        "AC5 stderr mismatch: {ac5_stderr}"
    );

    // AC6: missing committish -> `expected format: %(ahead-behind:<committish>)`.
    let ac6 = run_libra_command(&["branch", "--sort=ahead-behind"], root_u);
    assert!(!ac6.status.success(), "AC6 expected non-zero exit");
    let ac6_stderr = String::from_utf8_lossy(&ac6.stderr);
    assert!(
        ac6_stderr.contains("expected format: %(ahead-behind:<committish>)"),
        "AC6 stderr mismatch: {ac6_stderr}"
    );
}

// issues/541 URM-01: branch -r fails closed on remote HEAD SELECT error with zero writes.
#[cfg(feature = "storage-sqlite")]
#[test]
fn urm01_remote_head_select_failure() {
    use std::fs;

    use sea_orm::{ConnectionTrait, Database, Statement};

    let repo = tempfile::tempdir().expect("tempdir");
    let p = repo.path();
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], p, &env),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &env),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "a@b.c"], p, &env),
        "email",
    );
    fs::write(p.join("a.txt"), "a\n").expect("write");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c", "--no-verify"], p, &env),
        "commit",
    );
    let oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], p, &env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(
            &["remote", "add", "origin", "https://example.com/r.git"],
            p,
            &env,
        ),
        "remote add",
    );

    let url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    let snapshot = || {
        let u = url.clone();
        rt.block_on(async move {
            let mut opts = sea_orm::ConnectOptions::new(u);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect");
            let refs = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, COALESCE(name,''), kind, COALESCE(\"commit\",''), COALESCE(remote,'') \
                     FROM reference_backing ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query refs");
            let logs = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, ref_name, old_oid, new_oid, action FROM reflog ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query reflogs");
            let refs_s: Vec<String> = refs
                .into_iter()
                .map(|r| {
                    format!(
                        "{}|{}|{}|{}|{}",
                        r.try_get_by_index::<i64>(0).unwrap_or_default(),
                        r.try_get_by_index::<String>(1).unwrap_or_default(),
                        r.try_get_by_index::<String>(2).unwrap_or_default(),
                        r.try_get_by_index::<String>(3).unwrap_or_default(),
                        r.try_get_by_index::<String>(4).unwrap_or_default()
                    )
                })
                .collect();
            let logs_s: Vec<String> = logs
                .into_iter()
                .map(|r| {
                    format!(
                        "{}|{}|{}|{}|{}",
                        r.try_get_by_index::<i64>(0).unwrap_or_default(),
                        r.try_get_by_index::<String>(1).unwrap_or_default(),
                        r.try_get_by_index::<String>(2).unwrap_or_default(),
                        r.try_get_by_index::<String>(3).unwrap_or_default(),
                        r.try_get_by_index::<String>(4).unwrap_or_default()
                    )
                })
                .collect();
            db.close().await.ok();
            (refs_s, logs_s)
        })
    };

    rt.block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url.clone());
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect");
        for sql in [
            format!(
                "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('refs/remotes/origin/main', 'Branch', '{oid}', 'origin')"
            ),
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('main', 'Head', NULL, 'origin')".to_string(),
            "ALTER TABLE reference RENAME TO reference_backing".to_string(),
            "CREATE VIEW reference AS \
             SELECT id, \
               CASE WHEN kind = 'Head' AND remote IS NOT NULL \
                 THEN CAST(abs(-9223372036854775808) AS TEXT) \
                 ELSE name END AS name, \
               kind, \"commit\", remote, worktree_id \
             FROM reference_backing"
                .to_string(),
        ] {
            db.execute_raw(Statement::from_string(sea_orm::DatabaseBackend::Sqlite, sql))
                .await
                .expect("exec fault setup sql");
        }
        db.close().await.ok();
    });

    let before = snapshot();
    let list_out = run_libra_command_with_env(&["branch", "-r"], p, &env);
    assert!(
        !list_out.status.success(),
        "branch -r must fail on remote HEAD SELECT error; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&list_out.stdout),
        String::from_utf8_lossy(&list_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&list_out.stderr);
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
    assert_eq!(
        snapshot(),
        before,
        "branch -r SELECT error must write zero refs/reflogs"
    );

    let create_out = run_libra_command_with_env(
        &["branch", "--track=direct", "new-from-origin", "origin"],
        p,
        &env,
    );
    assert!(
        !create_out.status.success(),
        "branch create from bare remote must fail on remote HEAD SELECT error"
    );
    assert!(
        !String::from_utf8_lossy(&create_out.stderr).contains("panicked"),
        "must not panic"
    );
    assert_eq!(
        snapshot(),
        before,
        "branch create SELECT error must write zero refs/reflogs"
    );
}

// =========================================================================
// Issue #556 — SY-04: `branch -d` / `-D` deleting `refs/heads/*` symrefs
// =========================================================================

#[test]
fn sy04_delete_dangling_symref_output() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/dangling-symref", "nowhere"],
            root,
        ),
        "seed dangling-symref",
    );

    let out = run_libra_command(&["branch", "-d", "dangling-symref"], root);
    assert_cli_success(&out, "branch -d dangling-symref");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Deleted branch dangling-symref (was nowhere).\n"
    );

    let after = run_libra_command(&["symbolic-ref", "refs/heads/dangling-symref"], root);
    assert_eq!(after.status.code(), Some(128));
}

#[test]
fn sy04_delete_self_symref_output() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "seed self-reference",
    );

    let out = run_libra_command(&["branch", "-d", "self-reference"], root);
    assert_cli_success(&out, "branch -d self-reference");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Deleted branch self-reference (was refs/heads/self-reference).\n"
    );

    let after = run_libra_command(
        &["symbolic-ref", "--no-recurse", "refs/heads/self-reference"],
        root,
    );
    assert_eq!(after.status.code(), Some(128));
}

#[test]
fn sy04_delete_does_not_touch_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "real-target"], root),
        "create real-target branch",
    );
    let target_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/real-target"], root).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/alias-branch",
                "refs/heads/real-target",
            ],
            root,
        ),
        "seed alias-branch",
    );

    let del = run_libra_command(&["branch", "-d", "alias-branch"], root);
    assert_cli_success(&del, "branch -d alias-branch");
    assert_eq!(
        String::from_utf8_lossy(&del.stdout),
        "Deleted branch alias-branch (was refs/heads/real-target).\n"
    );

    // Target branch must remain completely intact at its original commit.
    let target_after = run_libra_command(&["rev-parse", "refs/heads/real-target"], root);
    assert_cli_success(&target_after, "real-target must still exist");
    assert_eq!(
        String::from_utf8_lossy(&target_after.stdout).trim(),
        target_oid
    );
}

#[test]
fn sy04_force_delete_same_symbolic_path() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "kept-target"], root),
        "create kept-target",
    );
    let kept_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/kept-target"], root).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/force-sym",
                "refs/heads/kept-target",
            ],
            root,
        ),
        "seed force-sym",
    );
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/force-dangling", "nowhere"],
            root,
        ),
        "seed force-dangling",
    );

    let d1 = run_libra_command(&["branch", "-D", "force-sym"], root);
    assert_cli_success(&d1, "branch -D force-sym");
    assert_eq!(
        String::from_utf8_lossy(&d1.stdout),
        "Deleted branch force-sym (was refs/heads/kept-target).\n"
    );

    let d2 = run_libra_command(&["branch", "-D", "force-dangling"], root);
    assert_cli_success(&d2, "branch -D force-dangling");
    assert_eq!(
        String::from_utf8_lossy(&d2.stdout),
        "Deleted branch force-dangling (was nowhere).\n"
    );

    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/kept-target"], root).stdout
        )
        .trim(),
        kept_oid
    );
}

#[test]
fn sy04_delete_fault_is_atomic_and_silent() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "target-branch"], root),
        "create target-branch",
    );
    let target_oid = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/heads/target-branch"], root).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/fault-del",
                "refs/heads/target-branch",
            ],
            root,
        ),
        "seed fault-del",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.fault-del.dummy", "keep"], root),
        "seed config",
    );

    let db_path = root.join(".libra").join("libra.db");
    if db_path.exists() {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let url = format!("sqlite://{}?mode=rw", db_path.display());

        // Seed a reflog row on `refs/heads/fault-del` and inject a fault on
        // `BEFORE DELETE ON reflog` so the outer write transaction MUST roll
        // back the preceding `symbolic_reference` DELETE too!
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url.clone());
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!(
                    "INSERT INTO reflog (ref_name, old_oid, new_oid, committer_name, committer_email, timestamp, action, message) \
                     VALUES ('refs/heads/fault-del', '{target_oid}', '{target_oid}', 't', 't@t', 1700000000, 'branch', 'seed')"
                ),
            ))
            .await
            .expect("seed reflog row");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "CREATE TRIGGER sy04_reflog_fault BEFORE DELETE ON reflog WHEN OLD.ref_name = 'refs/heads/fault-del' \
                 BEGIN SELECT RAISE(ABORT, 'sy04-reflog-delete-fault'); END;"
                    .to_string(),
            ))
            .await
            .expect("install reflog delete fault trigger");
            let _ = db.close().await;
        });

        let out = run_libra_command(&["branch", "-d", "fault-del"], root);
        assert!(
            !out.status.success(),
            "branch -d must fail under reflog fault"
        );
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains("Deleted branch"),
            "failed delete must not print Deleted branch, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("sy04-reflog-delete-fault"),
            "stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );

        // Drop trigger and verify ALL state rolled back atomically.
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "DROP TRIGGER sy04_reflog_fault".to_string(),
            ))
            .await
            .expect("drop fault trigger");
            let row = db
                .query_one_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT COUNT(*) AS cnt FROM reflog WHERE ref_name = 'refs/heads/fault-del'"
                        .to_string(),
                ))
                .await
                .expect("count reflog")
                .expect("count row");
            let cnt: i64 = row.try_get("", "cnt").unwrap();
            assert_eq!(cnt, 1, "reflog row must remain intact after rollback");
            let _ = db.close().await;
        });
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let redb_dir = root.join(".libra").join("redb");
            let git_redb = std::fs::read_dir(&redb_dir)
                .expect("read redb dir")
                .filter_map(Result::ok)
                .map(|e| e.path())
                .find(|p| {
                    p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("git.") && n.ends_with(".redb"))
                })
                .expect("locate git.*.redb");
            let orig_mode = std::fs::metadata(&git_redb).unwrap().permissions().mode();
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444");
            let out = run_libra_command(&["branch", "-d", "fault-del"], root);
            std::fs::set_permissions(&git_redb, std::fs::Permissions::from_mode(orig_mode))
                .expect("restore permissions");
            assert!(!out.status.success());
            assert!(!String::from_utf8_lossy(&out.stdout).contains("Deleted branch"));
        }
    }

    // Symbolic ref, target branch, and config remain untouched.
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/fault-del"], root).stdout
        ),
        "refs/heads/target-branch\n"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/target-branch"], root).stdout
        )
        .trim(),
        target_oid
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["config", "get", "branch.fault-del.dummy"], root).stdout
        )
        .trim(),
        "keep"
    );
}

#[test]
fn sy04_upstream_fixture_map() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // TC-0228 chain: symbolic-ref -> branch -d -> exact output -> missing read.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/dangling-symref", "nowhere"],
            root,
        ),
        "TC-0228 create",
    );
    let d1 = run_libra_command(&["branch", "-d", "dangling-symref"], root);
    assert_cli_success(&d1, "TC-0228 branch -d");
    assert_eq!(
        String::from_utf8_lossy(&d1.stdout),
        "Deleted branch dangling-symref (was nowhere).\n"
    );
    assert_eq!(
        run_libra_command(&["symbolic-ref", "refs/heads/dangling-symref"], root)
            .status
            .code(),
        Some(128)
    );

    // TC-0229 chain: self-reference -> branch -d -> exact output -> missing read.
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/self-reference",
                "refs/heads/self-reference",
            ],
            root,
        ),
        "TC-0229 create",
    );
    let d2 = run_libra_command(&["branch", "-d", "self-reference"], root);
    assert_cli_success(&d2, "TC-0229 branch -d");
    assert_eq!(
        String::from_utf8_lossy(&d2.stdout),
        "Deleted branch self-reference (was refs/heads/self-reference).\n"
    );
    assert_eq!(
        run_libra_command(
            &["symbolic-ref", "--no-recurse", "refs/heads/self-reference"],
            root
        )
        .status
        .code(),
        Some(128)
    );
}

// =========================================================================
// Issue #556 — SY-05: `branch -m` symref source rejection & destination replace
// =========================================================================

#[test]
fn sy05_rename_source_symref_rejected() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/topic", "refs/heads/main"],
            root,
        ),
        "seed topic symref",
    );

    let out = run_libra_command(&["branch", "-m", "topic", "new-topic"], root);
    assert_eq!(out.status.code(), Some(128), "must exit 128");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "error: refname refs/heads/topic is a symbolic ref, renaming it is not supported"
        ),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("fatal: branch rename failed"),
        "expected fatal: branch rename failed, stderr: {stderr}"
    );
}

#[test]
fn sy05_rename_source_rejection_zero_write() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();
    let main_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim()
            .to_string();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/topic", "refs/heads/main"],
            root,
        ),
        "seed topic symref",
    );

    let out = run_libra_command(&["branch", "-m", "topic", "new-topic"], root);
    assert_eq!(out.status.code(), Some(128));

    // Source symref unchanged, destination does not exist, main unchanged.
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/topic"], root).stdout
        ),
        "refs/heads/main\n"
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/new-topic"], root)
            .status
            .success()
    );
    assert_eq!(
        run_libra_command(&["symbolic-ref", "refs/heads/new-topic"], root)
            .status
            .code(),
        Some(128)
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/main"], root).stdout)
            .trim(),
        main_oid
    );
}

#[test]
fn sy05_rename_self_source_rejected() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/self-ref", "refs/heads/self-ref"],
            root,
        ),
        "seed self-ref",
    );

    let out = run_libra_command(&["branch", "-m", "self-ref", "renamed-self"], root);
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "error: refname refs/heads/self-ref is a symbolic ref, renaming it is not supported"
        ),
        "stderr={stderr}"
    );
    assert!(stderr.contains("fatal: branch rename failed"));

    // Self-ref row still intact via `--no-recurse`.
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["symbolic-ref", "--no-recurse", "refs/heads/self-ref"],
                root
            )
            .stdout
        ),
        "refs/heads/self-ref\n"
    );
}

#[test]
fn sy05_rename_direct_to_symref_destination() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "create branch m",
    );
    let m_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/m"], root).stdout)
            .trim()
            .to_string();

    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "seed broken_symref",
    );

    let out = run_libra_command(&["branch", "-m", "m", "broken_symref"], root);
    assert_cli_success(&out, "branch -m m broken_symref");

    // Source `m` is gone, destination `broken_symref` is a direct branch at `m`'s commit,
    // and `refs/heads/broken_symref` is no longer a symbolic ref.
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/m"], root)
            .status
            .success()
    );
    let dst_oid = run_libra_command(&["rev-parse", "refs/heads/broken_symref"], root);
    assert_cli_success(&dst_oid, "broken_symref must now resolve as direct branch");
    assert_eq!(String::from_utf8_lossy(&dst_oid.stdout).trim(), m_oid);
    assert_eq!(
        run_libra_command(&["symbolic-ref", "refs/heads/broken_symref"], root)
            .status
            .code(),
        Some(128)
    );
}

#[test]
fn sy05_rename_moves_destination_reflog() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "create branch m with reflog",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "seed broken_symref",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "-m", "m", "broken_symref"], root),
        "branch -m m broken_symref",
    );

    assert_cli_success(
        &run_libra_command(&["reflog", "exists", "refs/heads/broken_symref"], root),
        "reflog exists refs/heads/broken_symref",
    );
    let show = run_libra_command(
        &["--json", "reflog", "show", "refs/heads/broken_symref"],
        root,
    );
    assert_cli_success(&show, "reflog show broken_symref");
    let json = parse_json_stdout(&show);
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert!(!entries.is_empty(), "destination reflog must have entries");
    assert_eq!(
        entries[0]["message"].as_str(),
        Some("Branch: renamed refs/heads/m to refs/heads/broken_symref")
    );

    // Old source reflog no longer exists.
    let old_exists = run_libra_command(&["reflog", "exists", "refs/heads/m"], root);
    assert!(
        !old_exists.status.success(),
        "source reflog refs/heads/m must no longer exist"
    );
}

#[test]
fn sy05_rename_does_not_move_to_dangling_target() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "create branch m",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "seed broken_symref",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "-m", "m", "broken_symref"], root),
        "branch -m m broken_symref",
    );

    assert!(
        !run_libra_command(&["reflog", "exists", "refs/heads/i_am_broken"], root)
            .status
            .success(),
        "dangling target reflog must NOT exist"
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/i_am_broken"], root)
            .status
            .success(),
        "dangling target branch must NOT exist"
    );
}

#[test]
fn sy05_rename_fault_rolls_back_all_state() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "create branch m",
    );
    let m_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/heads/m"], root).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["config", "branch.m.custom", "keep-me"], root),
        "set branch.m.custom",
    );
    assert_cli_success(
        &run_libra_command(
            &["metadata", "set", "--branch", "m", "owner", "alice"],
            root,
        ),
        "set branch metadata",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "seed broken_symref",
    );

    let assert_all_intact = |label: &str| {
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["rev-parse", "refs/heads/m"], root).stdout
            )
            .trim(),
            m_oid,
            "{label}: source branch m must remain intact"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["symbolic-ref", "refs/heads/broken_symref"], root).stdout
            ),
            "refs/heads/i_am_broken\n",
            "{label}: destination symref must remain intact"
        );
        assert_cli_success(
            &run_libra_command(&["reflog", "exists", "refs/heads/m"], root),
            &format!("{label}: source reflog must remain"),
        );
        assert!(
            !run_libra_command(&["reflog", "exists", "refs/heads/broken_symref"], root)
                .status
                .success(),
            "{label}: destination reflog must not exist"
        );
        assert_eq!(
            String::from_utf8_lossy(
                &run_libra_command(&["config", "get", "branch.m.custom"], root).stdout
            )
            .trim(),
            "keep-me",
            "{label}: source config must remain"
        );
        assert!(
            !run_libra_command(&["config", "get", "branch.broken_symref.custom"], root)
                .status
                .success(),
            "{label}: destination config must not exist"
        );
        let meta = run_libra_command(&["metadata", "get", "--branch", "m", "owner"], root);
        assert_cli_success(&meta, &format!("{label}: source metadata must remain"));
        assert_eq!(String::from_utf8_lossy(&meta.stdout).trim(), "alice");
    };

    // Fault point 1 (both SQLite & Redb): built-in pre-commit failpoint.
    let fail_env = [
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_BRANCH_RENAME_FAIL", "before-commit"),
    ];
    let pre_commit_fail =
        run_libra_command_with_env(&["branch", "-m", "m", "broken_symref"], root, &fail_env);
    assert!(
        !pre_commit_fail.status.success(),
        "before-commit failpoint must fail"
    );
    assert_all_intact("before-commit");

    // Fault points 2–6 (SQLite triggers on symbolic_reference delete, reference
    // insert, reference delete, reflog insert, and metadata_kv update).
    let db_path = root.join(".libra").join("libra.db");
    if db_path.exists() {
        use sea_orm::{ConnectionTrait, Database, Statement};
        let url = format!("sqlite://{}?mode=rw", db_path.display());
        let trigger_cases = [
            (
                "symref-delete",
                "CREATE TRIGGER sy05_fi BEFORE DELETE ON symbolic_reference WHEN OLD.name = 'refs/heads/broken_symref' BEGIN SELECT RAISE(ABORT, 'sy05-fi-symdel'); END;",
            ),
            (
                "branch-insert",
                "CREATE TRIGGER sy05_fi BEFORE INSERT ON reference WHEN NEW.kind = 'Branch' AND NEW.name = 'broken_symref' BEGIN SELECT RAISE(ABORT, 'sy05-fi-brins'); END;",
            ),
            (
                "metadata-update",
                "CREATE TRIGGER sy05_fi BEFORE UPDATE ON metadata_kv WHEN NEW.target_id = 'broken_symref' BEGIN SELECT RAISE(ABORT, 'sy05-fi-meta'); END;",
            ),
            (
                "reflog-insert",
                "CREATE TRIGGER sy05_fi BEFORE INSERT ON reflog WHEN NEW.ref_name = 'refs/heads/broken_symref' BEGIN SELECT RAISE(ABORT, 'sy05-fi-reflog'); END;",
            ),
            (
                "branch-delete",
                "CREATE TRIGGER sy05_fi BEFORE DELETE ON reference WHEN OLD.kind = 'Branch' AND OLD.name = 'm' BEGIN SELECT RAISE(ABORT, 'sy05-fi-brdel'); END;",
            ),
        ];

        for (label, create_sql) in trigger_cases {
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mut opts = sea_orm::ConnectOptions::new(url.clone());
                opts.sqlx_logging(false);
                let db = Database::connect(opts).await.expect("connect sqlite");
                db.execute_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    create_sql.to_string(),
                ))
                .await
                .expect("install fault trigger");
                let _ = db.close().await;
            });

            let out = run_libra_command(&["branch", "-m", "m", "broken_symref"], root);
            assert!(
                !out.status.success(),
                "{label}: rename must fail under injected trigger fault"
            );

            tokio::runtime::Runtime::new().unwrap().block_on(async {
                let mut opts = sea_orm::ConnectOptions::new(url.clone());
                opts.sqlx_logging(false);
                let db = Database::connect(opts).await.expect("connect sqlite");
                db.execute_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "DROP TRIGGER IF EXISTS sy05_fi".to_string(),
                ))
                .await
                .expect("drop fault trigger");
                let _ = db.close().await;
            });

            assert_all_intact(label);
        }
    }
}

#[test]
fn sy05_upstream_fixture_map() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // TC-0251: symbolic ref source `topic -> refs/heads/main` refused.
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/topic", "refs/heads/main"],
            root,
        ),
        "TC-0251 seed topic",
    );
    let tc251 = run_libra_command(&["branch", "-m", "topic", "new-topic"], root);
    assert_eq!(tc251.status.code(), Some(128));
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["symbolic-ref", "refs/heads/topic"], root).stdout
        ),
        "refs/heads/main\n"
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/new-topic"], root)
            .status
            .success()
    );

    // TC-0239: direct `m` -> dangling `broken_symref -> refs/heads/i_am_broken`,
    // verifying both `reflog exists` assertions.
    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "TC-0239 seed m",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "TC-0239 seed broken_symref",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "m", "broken_symref"], root),
        "TC-0239 branch -m m broken_symref",
    );
    assert_cli_success(
        &run_libra_command(&["reflog", "exists", "refs/heads/broken_symref"], root),
        "TC-0239 destination reflog must exist",
    );
    assert!(
        !run_libra_command(&["reflog", "exists", "refs/heads/i_am_broken"], root)
            .status
            .success(),
        "TC-0239 dangling target reflog must NOT exist"
    );
}

#[test]
fn sy05_git_reference_diagnostics() {
    use std::process::Command;

    let git_check = Command::new("git").arg("--version").output();
    let Ok(ver) = git_check else {
        panic!("system git is required for sy05_git_reference_diagnostics");
    };
    assert!(ver.status.success(), "git --version must succeed");

    // 1. Fresh isolated external Git repo verifying diagnostic punctuation & destination reflog.
    let git_dir = tempdir().expect("tempdir for external git reference repo");
    let g = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(git_dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("spawn git")
    };
    assert!(g(&["init", "-b", "main"]).status.success());
    assert!(g(&["config", "user.name", "Ref Tester"]).status.success());
    assert!(
        g(&["config", "user.email", "ref@example.com"])
            .status
            .success()
    );
    fs::write(git_dir.path().join("f.txt"), "x\n").unwrap();
    assert!(g(&["add", "f.txt"]).status.success());
    assert!(g(&["commit", "-m", "c1"]).status.success());
    assert!(
        g(&["symbolic-ref", "refs/heads/topic", "refs/heads/main"])
            .status
            .success()
    );

    let git_src_err = g(&["branch", "-m", "topic", "new-topic"]);
    assert_eq!(git_src_err.status.code(), Some(128));
    let git_stderr = String::from_utf8_lossy(&git_src_err.stderr);
    assert!(
        git_stderr.contains(
            "error: refname refs/heads/topic is a symbolic ref, renaming it is not supported"
        ),
        "git stderr={git_stderr}"
    );
    assert!(
        git_stderr.contains("fatal: branch rename failed"),
        "git stderr={git_stderr}"
    );

    assert!(g(&["branch", "m"]).status.success());
    assert!(
        g(&[
            "symbolic-ref",
            "refs/heads/broken_symref",
            "refs/heads/i_am_broken",
        ])
        .status
        .success()
    );
    assert!(g(&["branch", "-m", "m", "broken_symref"]).status.success());
    assert!(
        g(&["reflog", "exists", "refs/heads/broken_symref"])
            .status
            .success()
    );
    assert!(
        !g(&["reflog", "exists", "refs/heads/i_am_broken"])
            .status
            .success()
    );

    // 2. Compare Libra's exact diagnostic lines & reflog behavior in its own isolated repo.
    let libra_repo = create_committed_repo_via_cli();
    let root = libra_repo.path();
    assert_cli_success(
        &run_libra_command(
            &["symbolic-ref", "refs/heads/topic", "refs/heads/main"],
            root,
        ),
        "libra seed topic",
    );
    let libra_src_err = run_libra_command(&["branch", "-m", "topic", "new-topic"], root);
    assert_eq!(libra_src_err.status.code(), git_src_err.status.code());
    let libra_stderr = String::from_utf8_lossy(&libra_src_err.stderr);
    assert!(
        libra_stderr.contains(
            "error: refname refs/heads/topic is a symbolic ref, renaming it is not supported"
        ),
        "libra stderr={libra_stderr}"
    );
    assert!(
        libra_stderr.contains("fatal: branch rename failed"),
        "libra stderr={libra_stderr}"
    );

    assert_cli_success(
        &run_libra_command(&["branch", "--create-reflog", "m"], root),
        "libra seed m",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/broken_symref",
                "refs/heads/i_am_broken",
            ],
            root,
        ),
        "libra seed broken_symref",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "m", "broken_symref"], root),
        "libra branch -m m broken_symref",
    );
    assert_cli_success(
        &run_libra_command(&["reflog", "exists", "refs/heads/broken_symref"], root),
        "libra destination reflog exists",
    );
    assert!(
        !run_libra_command(&["reflog", "exists", "refs/heads/i_am_broken"], root)
            .status
            .success()
    );
}

// ===========================================================================
// RBT-05 (#675): worktree '+' marker & color.branch.worktree + detached-from tag
// ===========================================================================

#[test]
fn rbt05_worktree_marker_and_color_branch_worktree() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(&run_libra_command(&["tag", "fromtag"], root), "tag fromtag");
    assert_cli_success(
        &run_libra_command(&["branch", "branch-one"], root),
        "branch branch-one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-two"], root),
        "branch branch-two",
    );

    let wt_parent = tempdir().expect("worktree parent");
    let wt_path = wt_parent.path().join("wt-two");
    assert_cli_success(
        &run_libra_command(
            &["worktree", "add", &wt_path.to_string_lossy(), "branch-two"],
            root,
        ),
        "worktree add branch-two",
    );

    // Plain listing from main worktree marks branch-two with `+ `.
    let plain = run_libra_command(&["branch"], root);
    assert_cli_success(&plain, "branch plain from main");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        "  branch-one\n+ branch-two\n* main\n",
        "plain listing from main worktree"
    );

    // `--column=always` also preserves the `+ ` marker.
    let col = run_libra_command(&["branch", "--column=always"], root);
    assert_cli_success(&col, "branch --column=always from main");
    let col_stdout = String::from_utf8_lossy(&col.stdout);
    assert!(
        col_stdout.contains("+ branch-two"),
        "expected '+ branch-two' in --column output: {col_stdout:?}"
    );

    // Default `color.branch.worktree` is cyan (`\x1b[36m`).
    let color_default = run_libra_command(&["branch", "--color=always"], root);
    assert_cli_success(&color_default, "branch --color=always default");
    assert_eq!(
        color_default.stdout,
        b"  branch-one\x1b[m\n+ \x1b[36mbranch-two\x1b[m\n* \x1b[32mmain\x1b[m\n",
        "default worktree color stdout: {:?}",
        String::from_utf8_lossy(&color_default.stdout)
    );

    // Custom `color.branch.worktree` overrides the default cyan slot.
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.worktree", "yellow"], root),
        "config color.branch.worktree yellow",
    );
    let color_custom = run_libra_command(&["branch", "--color=always"], root);
    assert_cli_success(&color_custom, "branch --color=always custom");
    assert_eq!(
        color_custom.stdout,
        b"  branch-one\x1b[m\n+ \x1b[33mbranch-two\x1b[m\n* \x1b[32mmain\x1b[m\n",
        "custom worktree color stdout: {:?}",
        String::from_utf8_lossy(&color_custom.stdout)
    );

    // From the linked worktree, `branch-two` is current (`*`) and `main` gets `+ `.
    let wt_plain = run_libra_command(&["branch"], &wt_path);
    assert_cli_success(&wt_plain, "branch plain from linked worktree");
    assert_eq!(
        String::from_utf8_lossy(&wt_plain.stdout),
        "  branch-one\n* branch-two\n+ main\n",
        "plain listing from linked worktree"
    );
    let wt_color = run_libra_command(&["branch", "--color=always"], &wt_path);
    assert_cli_success(&wt_color, "branch --color=always from linked worktree");
    assert_eq!(
        wt_color.stdout,
        b"  branch-one\x1b[m\n* \x1b[32mbranch-two\x1b[m\n+ \x1b[33mmain\x1b[m\n",
        "color listing from linked worktree: {:?}",
        String::from_utf8_lossy(&wt_color.stdout)
    );

    // Detached HEAD in main worktree alongside linked worktree branch-two (TC-0196).
    assert_cli_success(
        &run_libra_command(&["checkout", "fromtag"], root),
        "checkout fromtag",
    );
    let detached_color = run_libra_command(&["branch", "--color=always"], root);
    assert_cli_success(&detached_color, "branch --color=always detached+worktree");
    assert_eq!(
        detached_color.stdout,
        b"* \x1b[32m(HEAD detached at fromtag)\x1b[m\n  branch-one\x1b[m\n+ \x1b[33mbranch-two\x1b[m\n  main\x1b[m\n",
        "detached+worktree color stdout: {:?}",
        String::from_utf8_lossy(&detached_color.stdout)
    );
}

#[test]
fn rbt05_detached_head_from_tag_and_sort_cascades() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("one.txt"), "one\n").expect("write one");
    assert_cli_success(&run_libra_command(&["add", "one.txt"], root), "add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    let c1_oid = libra_stdout(&["rev-parse", "HEAD"], root)
        .trim()
        .to_string();
    let c1_short: String = c1_oid.chars().take(7).collect();
    assert_cli_success(&run_libra_command(&["tag", "fromtag"], root), "tag fromtag");
    assert_cli_success(
        &run_libra_command(&["branch", "branch-two"], root),
        "branch branch-two",
    );

    fs::write(root.join("two.txt"), "two\n").expect("write two");
    assert_cli_success(&run_libra_command(&["add", "two.txt"], root), "add two");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "two with a deliberately longer commit message so objectsize differs cleanly",
                "--no-verify",
            ],
            root,
        ),
        "commit two",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-temp"], root),
        "branch branch-temp",
    );
    // Verify `branch -M` force rename cascade (`#675` body / TC-0153).
    assert_cli_success(
        &run_libra_command(&["branch", "branch-one"], root),
        "branch branch-one",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-M", "branch-temp", "branch-one"], root),
        "branch -M branch-temp branch-one",
    );

    // AC2: `checkout fromtag` records `moving from main to fromtag` and renders `at fromtag`.
    assert_cli_success(
        &run_libra_command(&["checkout", "fromtag"], root),
        "checkout fromtag",
    );
    let reflog = libra_stdout(&["reflog", "show", "-n", "1", "HEAD"], root);
    assert!(
        reflog.contains("moving from main to fromtag"),
        "HEAD reflog should record target tag name, got: {reflog}"
    );
    assert_eq!(
        libra_stdout(&["branch"], root),
        "* (HEAD detached at fromtag)\n  branch-one\n  branch-two\n  main\n",
        "branch output at fromtag"
    );
    assert_eq!(
        libra_stdout(&["branch", "--format=%(refname)"], root),
        "(HEAD detached at fromtag)\nrefs/heads/branch-one\nrefs/heads/branch-two\nrefs/heads/main\n",
        "branch --format at fromtag"
    );

    // Advance on detached HEAD -> `(HEAD detached from fromtag)`.
    fs::write(root.join("three.txt"), "three\n").expect("write three");
    assert_cli_success(&run_libra_command(&["add", "three.txt"], root), "add three");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "three", "--no-verify"], root),
        "commit three",
    );
    assert_eq!(
        libra_stdout(&["branch"], root),
        "* (HEAD detached from fromtag)\n  branch-one\n  branch-two\n  main\n",
        "branch output after advancing from fromtag"
    );

    // TC-0298 (`t3203#24`): `--sort=[-]objectsize` with `(HEAD detached from fromtag)`.
    assert_eq!(
        libra_stdout(&["branch", "--sort=objectsize"], root),
        "* (HEAD detached from fromtag)\n  branch-two\n  branch-one\n  main\n",
        "TC-0298 --sort=objectsize"
    );
    assert_eq!(
        libra_stdout(&["branch", "--sort=-objectsize"], root),
        "* (HEAD detached from fromtag)\n  branch-one\n  main\n  branch-two\n",
        "TC-0298 --sort=-objectsize"
    );

    // TC-0300 (`t3203#26`): `--sort=[-]version:refname` with `(HEAD detached from fromtag)`.
    assert_eq!(
        libra_stdout(&["branch", "--sort=version:refname"], root),
        "* (HEAD detached from fromtag)\n  branch-one\n  branch-two\n  main\n",
        "TC-0300 --sort=version:refname"
    );
    assert_eq!(
        libra_stdout(&["branch", "--sort=-version:refname"], root),
        "* (HEAD detached from fromtag)\n  main\n  branch-two\n  branch-one\n",
        "TC-0300 --sort=-version:refname"
    );

    // AC2 via `switch --detach fromtag` as well, and AC3 `switch -` regression guard.
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "fromtag"], root),
        "switch --detach fromtag",
    );
    assert_eq!(
        libra_stdout(&["branch"], root).lines().next(),
        Some("* (HEAD detached at fromtag)")
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-"], root),
        "switch - back to main",
    );
    assert_eq!(
        libra_stdout(&["branch", "--show-current"], root).trim(),
        "main",
        "switch - must return to main"
    );

    // AC3: detaching onto a raw OID falls back to `(HEAD detached at/from <7-hex>)`.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", &c1_oid], root),
        "switch --detach raw oid",
    );
    assert_eq!(
        libra_stdout(&["branch"], root).lines().next(),
        Some(format!("* (HEAD detached at {c1_short})").as_str())
    );
    fs::write(root.join("four.txt"), "four\n").expect("write four");
    assert_cli_success(&run_libra_command(&["add", "four.txt"], root), "add four");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "four", "--no-verify"], root),
        "commit four",
    );
    assert_eq!(
        libra_stdout(&["branch"], root).lines().next(),
        Some(format!("* (HEAD detached from {c1_short})").as_str())
    );
}

// ===========================================================================
// RBT-07 (#684): branch -d/-D and -r -d/-D shorthand (@{upstream}/@{push}/@{-N})
// ===========================================================================

#[test]
fn rbt07_delete_shorthand_local_upstream_push_and_prior() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // AC1: `branch -D @{upstream}` deletes local upstream (`TC-0185` / `t3204#8`).
    assert_cli_success(
        &run_libra_command(&["branch", "up-del"], root),
        "create up-del",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "up-del"], root),
        "set upstream up-del",
    );
    let del_u = run_libra_command(&["branch", "-D", "@{upstream}"], root);
    assert_cli_success(&del_u, "branch -D @{upstream}");
    assert!(
        String::from_utf8_lossy(&del_u.stdout).contains("Deleted branch up-del (was "),
        "stdout: {}",
        String::from_utf8_lossy(&del_u.stdout)
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/up-del"], root)
            .status
            .success()
    );

    // Safe `-d @{u}` refuses unmerged local upstream, succeeds when merged.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "unmerged-up"], root),
        "switch -c unmerged-up",
    );
    fs::write(root.join("u.txt"), "unmerged\n").expect("write u.txt");
    assert_cli_success(&run_libra_command(&["add", "u.txt"], root), "add u.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "unmerged", "--no-verify"], root),
        "commit unmerged",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "unmerged-up"], root),
        "set upstream unmerged-up",
    );
    let safe_fail = run_libra_command(&["branch", "-d", "@{u}"], root);
    assert_eq!(
        safe_fail.status.code(),
        Some(1),
        "unmerged -d @{{u}} must exit 1"
    );
    assert!(
        String::from_utf8_lossy(&safe_fail.stderr).contains("is not fully merged"),
        "stderr: {}",
        String::from_utf8_lossy(&safe_fail.stderr)
    );
    let force_ok = run_libra_command(&["branch", "-D", "@{u}"], root);
    assert_cli_success(&force_ok, "branch -D @{u}");
    assert!(String::from_utf8_lossy(&force_ok.stdout).contains("Deleted branch unmerged-up (was "));

    // Safe `-d @{upstream}` on a merged local upstream succeeds.
    assert_cli_success(
        &run_libra_command(&["branch", "merged-up"], root),
        "create merged-up",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "merged-up"], root),
        "set upstream merged-up",
    );
    let safe_ok = run_libra_command(&["branch", "-d", "@{upstream}"], root);
    assert_cli_success(&safe_ok, "branch -d @{upstream}");
    assert!(String::from_utf8_lossy(&safe_ok.stdout).contains("Deleted branch merged-up (was "));

    // `<branch>@{upstream}` and `@{push}` (with `push.default=upstream`) resolve local targets.
    assert_cli_success(&run_libra_command(&["branch", "side"], root), "create side");
    assert_cli_success(
        &run_libra_command(&["branch", "side-up"], root),
        "create side-up",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "side-up", "side"], root),
        "set side upstream",
    );
    let del_named_up = run_libra_command(&["branch", "-D", "side@{upstream}"], root);
    assert_cli_success(&del_named_up, "branch -D side@{upstream}");
    assert!(String::from_utf8_lossy(&del_named_up.stdout).contains("Deleted branch side-up (was "));

    assert_cli_success(
        &run_libra_command(&["config", "push.default", "upstream"], root),
        "config push.default upstream",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "push-target"], root),
        "create push-target",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "push-target"], root),
        "set upstream push-target",
    );
    let del_push = run_libra_command(&["branch", "-D", "@{push}"], root);
    assert_cli_success(&del_push, "branch -D @{push}");
    assert!(String::from_utf8_lossy(&del_push.stdout).contains("Deleted branch push-target (was "));

    // `@{-1}` and `@{-1}@{upstream}` resolve prior branch & prior branch's upstream.
    assert_cli_success(
        &run_libra_command(&["branch", "prior-up"], root),
        "create prior-up",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "prior-up", "side"], root),
        "set side upstream to prior-up",
    );
    assert_cli_success(&run_libra_command(&["switch", "side"], root), "switch side");
    assert_cli_success(&run_libra_command(&["switch", "main"], root), "switch main");
    let del_prior_up = run_libra_command(&["branch", "-D", "@{-1}@{upstream}"], root);
    assert_cli_success(&del_prior_up, "branch -D @{-1}@{upstream}");
    assert!(
        String::from_utf8_lossy(&del_prior_up.stdout).contains("Deleted branch prior-up (was ")
    );
    let del_prior = run_libra_command(&["branch", "-D", "@{-1}"], root);
    assert_cli_success(&del_prior, "branch -D @{-1}");
    assert!(String::from_utf8_lossy(&del_prior.stdout).contains("Deleted branch side (was "));
}

#[test]
fn rbt07_delete_shorthand_remote_upstream_and_ambiguity_guards() {
    let workspace = tempdir().expect("workspace");
    let remote_dir = workspace.path().join("remote");
    let local_dir = workspace.path().join("local");
    fs::create_dir_all(&remote_dir).expect("mkdir remote");
    fs::create_dir_all(&local_dir).expect("mkdir local");

    // Seed local remote repo with `remote-del` and `remote-push`.
    assert_cli_success(&run_libra_command(&["init"], &remote_dir), "init remote");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], &remote_dir),
        "remote user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], &remote_dir),
        "remote user.email",
    );
    fs::write(remote_dir.join("a.txt"), "a\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &remote_dir), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &remote_dir),
        "commit remote",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "remote-del"], &remote_dir),
        "remote branch remote-del",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "remote-safe"], &remote_dir),
        "remote branch remote-safe",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "remote-push"], &remote_dir),
        "remote branch remote-push",
    );

    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &remote_dir.to_string_lossy(),
                &local_dir.to_string_lossy(),
            ],
            workspace.path(),
        ),
        "clone local",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], &local_dir),
        "local user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], &local_dir),
        "local user.email",
    );

    // AC2 (`TC-0187` / `t3204#10`): create local lookalikes matching remote upstream name.
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "origin/remote-del"], &local_dir),
        "set upstream origin/remote-del",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "origin/remote-del"], &local_dir),
        "create local lookalike origin/remote-del",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "remotes/origin/remote-del"], &local_dir),
        "create local lookalike remotes/origin/remote-del",
    );

    let local_del_remote_up = run_libra_command(&["branch", "-D", "@{upstream}"], &local_dir);
    assert_eq!(
        local_del_remote_up.status.code(),
        Some(1),
        "AC2 must fail with exit 1; stderr: {}",
        String::from_utf8_lossy(&local_del_remote_up.stderr)
    );
    for must_exist in [
        "refs/remotes/origin/remote-del",
        "refs/heads/origin/remote-del",
        "refs/heads/remotes/origin/remote-del",
    ] {
        assert_cli_success(
            &run_libra_command(&["rev-parse", "--verify", must_exist], &local_dir),
            &format!("AC2 ref must remain intact: {must_exist}"),
        );
    }

    // AC3 (`TC-0186` / `t3204#9`): `-r -D @{upstream}`, `-r -d @{upstream}`, `-r -D @{push}`.
    let r_del_up = run_libra_command(&["branch", "-r", "-D", "@{upstream}"], &local_dir);
    assert_cli_success(&r_del_up, "branch -r -D @{upstream}");
    assert!(
        String::from_utf8_lossy(&r_del_up.stdout)
            .contains("Deleted remote-tracking branch origin/remote-del (was "),
        "stdout: {}",
        String::from_utf8_lossy(&r_del_up.stdout)
    );
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/remotes/origin/remote-del"],
            &local_dir
        )
        .status
        .success()
    );
    // Lookalike local branches remain untouched.
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/heads/origin/remote-del"],
            &local_dir,
        ),
        "local lookalike origin/remote-del still exists",
    );

    assert_cli_success(
        &run_libra_command(&["branch", "-u", "origin/remote-safe"], &local_dir),
        "set upstream origin/remote-safe",
    );
    let r_del_safe = run_libra_command(&["branch", "-r", "-d", "@{upstream}"], &local_dir);
    assert_cli_success(&r_del_safe, "branch -r -d @{upstream}");
    assert!(
        String::from_utf8_lossy(&r_del_safe.stdout)
            .contains("Deleted remote-tracking branch origin/remote-safe (was ")
    );

    assert_cli_success(
        &run_libra_command(&["config", "push.default", "upstream"], &local_dir),
        "config push.default upstream",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "origin/remote-push"], &local_dir),
        "set upstream origin/remote-push",
    );
    let r_del_push = run_libra_command(&["branch", "-r", "-D", "@{push}"], &local_dir);
    assert_cli_success(&r_del_push, "branch -r -D @{push}");
    assert!(
        String::from_utf8_lossy(&r_del_push.stdout)
            .contains("Deleted remote-tracking branch origin/remote-push (was ")
    );

    // AC3 (`TC-0200` / `t3204#11`): `-r -D @{-1}` and `-r -D @{upstream}` on local upstream refuse.
    assert_cli_success(
        &run_libra_command(&["branch", "local-up"], &local_dir),
        "create local-up",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "local-up"], &local_dir),
        "switch local-up",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &local_dir),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-u", "local-up"], &local_dir),
        "set upstream local-up",
    );

    let r_del_prior = run_libra_command(&["branch", "-r", "-D", "@{-1}"], &local_dir);
    assert_eq!(r_del_prior.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&r_del_prior.stderr)
            .contains("remote-tracking branch '@{-1}' not found")
    );
    let r_del_local_up = run_libra_command(&["branch", "-r", "-D", "@{upstream}"], &local_dir);
    assert_eq!(r_del_local_up.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&r_del_local_up.stderr)
            .contains("remote-tracking branch '@{upstream}' not found")
    );
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/heads/local-up"],
            &local_dir,
        ),
        "local-up must remain intact",
    );

    // AC4: no upstream configured and detached HEAD fail cleanly without mutations.
    assert_cli_success(
        &run_libra_command(&["branch", "--unset-upstream"], &local_dir),
        "unset upstream",
    );
    let no_up = run_libra_command(&["branch", "-D", "@{upstream}"], &local_dir);
    assert_eq!(no_up.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&no_up.stderr).contains("no upstream configured for branch 'main'"),
        "stderr: {}",
        String::from_utf8_lossy(&no_up.stderr)
    );
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], &local_dir),
        "detach HEAD",
    );
    let detached_del = run_libra_command(&["branch", "-D", "@{upstream}"], &local_dir);
    assert_eq!(detached_del.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&detached_del.stderr).contains("HEAD does not point to a branch"),
        "stderr: {}",
        String::from_utf8_lossy(&detached_del.stderr)
    );
}

// ===========================================================================
// RBT-09 (#687): 0-arg -c/--copy/-C/-M and >2-arg rename/copy exit 128
// ===========================================================================

#[test]
fn rbt09_zero_arg_copy_rename_and_too_many_args_exit_128() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    assert_cli_success(
        &run_libra_command(&["branch", "alpha"], root),
        "create alpha",
    );
    assert_cli_success(&run_libra_command(&["branch", "beta"], root), "create beta");

    // AC1: 0-arg `-m`, `-M`, `-c`, `--copy`, `-C`, `--copy-force` all exit 128 + `branch name required`.
    for argv in [
        &["branch", "-m"][..],
        &["branch", "-M"][..],
        &["branch", "-c"][..],
        &["branch", "--copy"][..],
        &["branch", "-C"][..],
        &["branch", "--copy-force"][..],
    ] {
        let out = run_libra_command(argv, root);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(128),
            "0-arg {argv:?} must exit 128; stderr: {stderr}"
        );
        assert!(
            stderr.contains("branch name required"),
            "0-arg {argv:?} missing 'branch name required': {stderr}"
        );
    }

    // JSON error envelope for 0-arg `--copy`.
    let json_copy = run_libra_command(&["--json", "branch", "--copy"], root);
    assert_eq!(json_copy.status.code(), Some(128));
    let json_stderr = String::from_utf8_lossy(&json_copy.stderr);
    assert!(
        json_stderr.contains("branch name required"),
        "json --copy stderr: {json_stderr}"
    );

    // AC2: >2-arg rename exits 128 with `too many arguments for a rename operation`.
    for argv in [
        &["branch", "-m", "alpha", "beta", "gamma"][..],
        &["branch", "-M", "alpha", "beta", "gamma"][..],
        &["branch", "-m", "-f", "alpha", "beta", "gamma"][..],
    ] {
        let out = run_libra_command(argv, root);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(128),
            ">2-arg {argv:?} must exit 128; stderr: {stderr}"
        );
        assert!(
            stderr.contains("too many arguments for a rename operation"),
            ">2-arg {argv:?} stderr: {stderr}"
        );
    }

    // AC2: >2-arg copy exits 128 with `too many arguments for a copy operation`.
    for argv in [
        &["branch", "-c", "alpha", "beta", "gamma"][..],
        &["branch", "--copy", "alpha", "beta", "gamma"][..],
        &["branch", "-C", "alpha", "beta", "gamma"][..],
        &["branch", "-c", "-f", "alpha", "beta", "gamma"][..],
    ] {
        let out = run_libra_command(argv, root);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            out.status.code(),
            Some(128),
            ">2-arg {argv:?} must exit 128; stderr: {stderr}"
        );
        assert!(
            stderr.contains("too many arguments for a copy operation"),
            ">2-arg {argv:?} stderr: {stderr}"
        );
    }

    // Verify no branches were mutated or created.
    assert_eq!(
        libra_stdout(&["branch", "--format=%(refname:short)"], root),
        "alpha\nbeta\nmain\n"
    );

    // Detached HEAD still reports `branch name required` on 0-arg `-c` / `--copy`.
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], root),
        "detach HEAD",
    );
    for argv in [&["branch", "-c"][..], &["branch", "--copy"][..]] {
        let out = run_libra_command(argv, root);
        assert_eq!(out.status.code(), Some(128));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("branch name required"),
            "detached {argv:?} stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

// ===========================================================================
// RBT-10 (#699): `--sort=[-]type` sort key and `%(type)` parity (TC-0299)
// ===========================================================================

#[test]
fn sort_type() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    for name in ["b", "a", "c"] {
        assert_cli_success(
            &run_libra_command(&["branch", name], root),
            &format!("create branch {name}"),
        );
    }

    // AC1: `--sort=type` and `--sort=-type` both tie-break ascending by refname.
    let asc = run_libra_command(
        &["branch", "--sort=type", "--format=%(refname:short)"],
        root,
    );
    assert_cli_success(&asc, "AC1 --sort=type");
    assert_eq!(String::from_utf8_lossy(&asc.stdout), "a\nb\nc\nmain\n");

    let desc = run_libra_command(
        &["branch", "--sort=-type", "--format=%(refname:short)"],
        root,
    );
    assert_cli_success(&desc, "AC1 --sort=-type");
    assert_eq!(String::from_utf8_lossy(&desc.stdout), "a\nb\nc\nmain\n");

    // `branch --format=%(refname:short)|%(type)` renders empty tag-header `%(type)` for commits.
    let fmt = run_libra_command(&["branch", "--format=%(refname:short)|%(type)"], root);
    assert_cli_success(&fmt, "branch --format %(type)");
    assert_eq!(String::from_utf8_lossy(&fmt.stdout), "a|\nb|\nc|\nmain|\n");

    // AC2: `branch.sort=type` and `branch.sort=-type` config values accepted.
    assert_cli_success(
        &run_libra_command(&["config", "branch.sort", "type"], root),
        "config branch.sort=type",
    );
    assert_eq!(
        libra_stdout(&["branch", "--format=%(refname:short)"], root),
        "a\nb\nc\nmain\n"
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.sort", "--", "-type"], root),
        "config branch.sort=-type",
    );
    assert_eq!(
        libra_stdout(&["branch", "--format=%(refname:short)"], root),
        "a\nb\nc\nmain\n"
    );

    // AC2: `--no-sort --sort=type` and `--sort=-refname --no-sort --sort=type` clear prior keys.
    assert_cli_success(
        &run_libra_command(&["config", "branch.sort", "--", "-refname"], root),
        "config branch.sort=-refname",
    );
    let reset_cfg = run_libra_command(
        &[
            "branch",
            "--no-sort",
            "--sort=type",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&reset_cfg, "--no-sort --sort=type");
    assert_eq!(
        String::from_utf8_lossy(&reset_cfg.stdout),
        "a\nb\nc\nmain\n"
    );
    let reset_cli = run_libra_command(
        &[
            "branch",
            "--sort=-refname",
            "--no-sort",
            "--sort=type",
            "--format=%(refname:short)",
        ],
        root,
    );
    assert_cli_success(&reset_cli, "--sort=-refname --no-sort --sort=type");
    assert_eq!(
        String::from_utf8_lossy(&reset_cli.stdout),
        "a\nb\nc\nmain\n"
    );

    // AC4: invalid sort key hint includes `type`.
    let bad = run_libra_command(&["branch", "--sort=no_such_key"], root);
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("objecttype, type,"),
        "expected 'type' in supported sort keys hint, got: {bad_stderr}"
    );
}

// ===========================================================================
// RBT-12 (#701): `--omit-empty` (TC-0307) & detached HEAD `--format` (TC-0304)
// ===========================================================================

#[test]
fn rbt12_omit_empty_and_detached_format_t3203() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    assert_cli_success(&run_libra_command(&["init"], root), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test User"], root),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], root),
        "config user.email",
    );

    fs::write(root.join("one.txt"), "one\n").expect("write one");
    assert_cli_success(&run_libra_command(&["add", "one.txt"], root), "add one");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    assert_cli_success(&run_libra_command(&["tag", "fromtag"], root), "tag fromtag");
    for name in ["ambiguous", "branch-one", "branch-two"] {
        assert_cli_success(
            &run_libra_command(&["branch", name], root),
            &format!("create {name}"),
        );
    }

    assert_cli_success(
        &run_libra_command(&["checkout", "fromtag"], root),
        "checkout fromtag",
    );
    fs::write(root.join("two.txt"), "two\n").expect("write two");
    assert_cli_success(&run_libra_command(&["add", "two.txt"], root), "add two");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "two", "--no-verify"], root),
        "commit two",
    );

    // AC2 (`TC-0304` / `t3203#31`): `--format="Refname is %(refname)"` starts with detached-from-tag.
    let tc0304 = run_libra_command(&["branch", "--format=Refname is %(refname)"], root);
    assert_cli_success(&tc0304, "TC-0304 branch --format");
    assert_eq!(
        String::from_utf8_lossy(&tc0304.stdout),
        "Refname is (HEAD detached from fromtag)\n\
         Refname is refs/heads/ambiguous\n\
         Refname is refs/heads/branch-one\n\
         Refname is refs/heads/branch-two\n\
         Refname is refs/heads/main\n",
        "TC-0304 stdout mismatch"
    );

    // AC3 (`TC-0307` / `t3203#35`): blank line preserved without `--omit-empty`, omitted with it.
    let cond_fmt =
        "--format=%(if:notequals=refs/heads/main)%(refname)%(then)Refname is %(refname)%(end)";
    let with_blank = run_libra_command(&["branch", cond_fmt], root);
    assert_cli_success(&with_blank, "TC-0307 without --omit-empty");
    assert_eq!(
        String::from_utf8_lossy(&with_blank.stdout),
        "Refname is (HEAD detached from fromtag)\n\
         Refname is refs/heads/ambiguous\n\
         Refname is refs/heads/branch-one\n\
         Refname is refs/heads/branch-two\n\
         \n",
        "without --omit-empty must preserve blank line for refs/heads/main"
    );

    let omitted = run_libra_command(&["branch", "--omit-empty", cond_fmt], root);
    assert_cli_success(&omitted, "TC-0307 with --omit-empty");
    assert_eq!(
        String::from_utf8_lossy(&omitted.stdout),
        "Refname is (HEAD detached from fromtag)\n\
         Refname is refs/heads/ambiguous\n\
         Refname is refs/heads/branch-one\n\
         Refname is refs/heads/branch-two\n",
        "with --omit-empty must drop blank line for refs/heads/main"
    );

    // AC1: `--omit-empty` conflicts with non-list actions (e.g. `-d`).
    let conflict = run_libra_command(&["branch", "--omit-empty", "-d", "branch-one"], root);
    assert!(
        !conflict.status.success(),
        "--omit-empty -d must fail; stdout: {}",
        String::from_utf8_lossy(&conflict.stdout)
    );
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/heads/branch-one"], root),
        "branch-one must not be deleted",
    );
}

/// Wave AB Codex Round 3 P2: `branch --sort=type` must propagate object read
/// failures instead of silently collapsing unreadable refs to an empty sort key.
#[test]
fn branch_sort_type_propagates_missing_object_error() {
    let repo = tempfile::tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Sort Author"], root),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "sort@example.com"], root),
        "user.email",
    );
    fs::write(root.join("a.txt"), "base\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "broken"], root),
        "checkout -b broken",
    );
    fs::write(root.join("b.txt"), "broken\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], root), "add b.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "broken tip", "--no-verify"], root),
        "commit broken",
    );
    let broken_out = run_libra_command(&["rev-parse", "HEAD"], root);
    assert_cli_success(&broken_out, "rev-parse broken");
    let broken_oid = String::from_utf8_lossy(&broken_out.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], root),
        "checkout main",
    );

    let loose_commit = root
        .join(".libra/objects")
        .join(&broken_oid[..2])
        .join(&broken_oid[2..]);
    fs::remove_file(&loose_commit).expect("remove loose commit object");

    let out = run_libra_command(&["branch", "--sort=type"], root);
    assert!(
        !out.status.success(),
        "branch --sort=type must fail when a ref target object is unreadable"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failed to read object type") && stderr.contains(&broken_oid),
        "expected contextual object read error, got:\n{stderr}"
    );
}

// ===========================================================================
// RBT-06 (#680) + RBT-02 DEFER-UR-06: unconfigured-remote refs & remote HEADs
// in `branch -a/-r`, `color.branch` > `color.ui` cascade, `NO_COLOR`/`TERM=dumb`/
// `--machine`, `color.branch.{upstream,plain}`, detached/unborn/`--column` color
// ===========================================================================

#[test]
fn rbt06_t3205_unconfigured_remote_refs_and_heads() {
    let repo = tempdir().expect("rbt06 t3205 repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::write(root.join("a.txt"), "one\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    assert_cli_success(&run_libra_command(&["branch", "x"], root), "branch x");

    // Seed `refs/remotes/origin/main` WITHOUT configuring `remote.origin.url`
    // (exact upstream `t3205#3` TC-0197 & `t3205#4` TC-0163 fixture).
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", "HEAD"], root),
        "update-ref refs/remotes/origin/main HEAD",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.current", "cyan"], root),
        "color.branch.current=cyan",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.local", "blue"], root),
        "color.branch.local=blue",
    );
    assert_cli_success(
        &run_libra_command(&["config", "color.branch.remote", "yellow"], root),
        "color.branch.remote=yellow",
    );

    // TC-0197 (`t3205#3`): `branch --color -a` lists unconfigured remote with yellow slot.
    let all = run_libra_command(&["branch", "--color=always", "-a"], root);
    assert_cli_success(&all, "branch --color=always -a");
    assert_eq!(
        all.stdout,
        b"* \x1b[36mmain\x1b[m\n  \x1b[34mx\x1b[m\n  \x1b[33mremotes/origin/main\x1b[m\n",
        "TC-0197 stdout: {:?}",
        String::from_utf8_lossy(&all.stdout)
    );

    // `branch --color -r` lists unconfigured remote without `remotes/` prefix.
    let rem = run_libra_command(&["branch", "--color=always", "-r"], root);
    assert_cli_success(&rem, "branch --color=always -r");
    assert_eq!(
        rem.stdout,
        b"  \x1b[33morigin/main\x1b[m\n",
        "branch -r stdout: {:?}",
        String::from_utf8_lossy(&rem.stdout)
    );

    // TC-0163 (`t3205#4`): `branch --color -v -a` pads to longest displayed name.
    let short = libra_stdout(&["rev-parse", "--short", "HEAD"], root)
        .trim()
        .to_string();
    let verbose = run_libra_command(&["branch", "--color=always", "-v", "-a"], root);
    assert_cli_success(&verbose, "branch --color=always -v -a");
    let expected_v = format!(
        "* \x1b[36mmain               \x1b[m {short} one\n  \x1b[34mx                  \x1b[m {short} one\n  \x1b[33mremotes/origin/main\x1b[m {short} one\n"
    );
    assert_eq!(
        verbose.stdout,
        expected_v.as_bytes(),
        "TC-0163 stdout: {:?}",
        String::from_utf8_lossy(&verbose.stdout)
    );

    // AC4: unconfigured remote symbolic HEAD (`symbolic-ref refs/remotes/origin/HEAD ...`)
    // AND direct detached remote HEAD (`DEFER-UR-06`: `update-ref --no-deref refs/remotes/unconf/HEAD HEAD`).
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            root,
        ),
        "symbolic-ref refs/remotes/origin/HEAD",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "update-ref",
                "--no-deref",
                "refs/remotes/unconf/HEAD",
                "HEAD",
            ],
            root,
        ),
        "detached refs/remotes/unconf/HEAD",
    );

    let r_plain = run_libra_command(&["branch", "-r"], root);
    assert_cli_success(
        &r_plain,
        "branch -r with unconfigured symref & detached HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&r_plain.stdout),
        "  origin/HEAD -> origin/main\n  origin/main\n  unconf/HEAD\n"
    );

    let r_color_v = run_libra_command(&["branch", "--color=always", "-r", "-v"], root);
    assert_cli_success(&r_color_v, "branch --color=always -r -v");
    let expected_rv = format!(
        "  \x1b[33morigin/HEAD\x1b[m -> origin/main\n  \x1b[33morigin/main\x1b[m {short} one\n  \x1b[33munconf/HEAD\x1b[m {short} one\n"
    );
    assert_eq!(
        r_color_v.stdout,
        expected_rv.as_bytes(),
        "branch -r -v color stdout: {:?}",
        String::from_utf8_lossy(&r_color_v.stdout)
    );
}

#[test]
fn rbt06_color_cascade_env_slots_and_column_alignment() {
    let repo = tempdir().expect("rbt06 color cascade repo");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // 1. Unborn HEAD respects color config & `color.branch.current` (not hardcoded `.green()`).
    let unborn_plain = run_libra_command(&["branch"], root);
    assert_cli_success(&unborn_plain, "unborn branch plain");
    assert_eq!(unborn_plain.stdout, b"* main\n");

    let unborn_colored = run_libra_command(
        &[
            "-c",
            "color.branch=always",
            "-c",
            "color.branch.current=magenta",
            "branch",
        ],
        root,
    );
    assert_cli_success(&unborn_colored, "unborn branch color.branch=always");
    assert_eq!(unborn_colored.stdout, b"* \x1b[35mmain\x1b[m\n");

    // Seed commits, a second branch, and an upstream tracking relationship.
    fs::write(root.join("a.txt"), "one\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], root), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    assert_cli_success(&run_libra_command(&["branch", "feat"], root), "branch feat");
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/remotes/origin/main", "HEAD"], root),
        "seed origin/main",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.remote", "origin"], root),
        "branch.main.remote",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.main.merge", "refs/heads/main"], root),
        "branch.main.merge",
    );

    // 2. Cascade: `color.ui=always` enables color when `color.branch` is unset.
    let via_ui = run_libra_command(&["-c", "color.ui=always", "branch"], root);
    assert_cli_success(&via_ui, "color.ui=always");
    assert!(
        via_ui.stdout.contains(&0x1b),
        "expected ANSI under color.ui=always: {:?}",
        String::from_utf8_lossy(&via_ui.stdout)
    );

    // `color.branch=never` overrides `color.ui=always`.
    let branch_never = run_libra_command(
        &[
            "-c",
            "color.ui=always",
            "-c",
            "color.branch=never",
            "branch",
        ],
        root,
    );
    assert_cli_success(
        &branch_never,
        "color.branch=never overrides color.ui=always",
    );
    assert!(!branch_never.stdout.contains(&0x1b));

    // Explicit `--color=auto` (piped) overrides `color.branch=always`.
    let explicit_auto = run_libra_command(
        &["-c", "color.branch=always", "branch", "--color=auto"],
        root,
    );
    assert_cli_success(&explicit_auto, "--color=auto overrides color.branch=always");
    assert!(!explicit_auto.stdout.contains(&0x1b));

    // Explicit `--no-color` overrides `color.branch=always`.
    let explicit_no_color =
        run_libra_command(&["-c", "color.branch=always", "--no-color", "branch"], root);
    assert_cli_success(
        &explicit_no_color,
        "--no-color overrides color.branch=always",
    );
    assert!(!explicit_no_color.stdout.contains(&0x1b));

    // `NO_COLOR=1` and `TERM=dumb` suppress non-explicit `color.branch=always`,
    // while explicit `--color=always` still wins; `--machine` never emits ANSI.
    let no_color_env = run_libra_command_with_env(
        &["-c", "color.branch=always", "branch"],
        root,
        &[("NO_COLOR", "1")],
    );
    assert_cli_success(&no_color_env, "NO_COLOR=1 suppresses config color");
    assert!(!no_color_env.stdout.contains(&0x1b));

    let dumb_env = run_libra_command_with_env(
        &["-c", "color.branch=always", "branch"],
        root,
        &[("TERM", "dumb")],
    );
    assert_cli_success(&dumb_env, "TERM=dumb suppresses config color");
    assert!(!dumb_env.stdout.contains(&0x1b));

    let explicit_over_env = run_libra_command_with_env(
        &["branch", "--color=always"],
        root,
        &[("NO_COLOR", "1"), ("TERM", "dumb")],
    );
    assert_cli_success(&explicit_over_env, "explicit --color=always wins over env");
    assert!(explicit_over_env.stdout.contains(&0x1b));

    let machine_out =
        run_libra_command(&["--machine", "-c", "color.branch=always", "branch"], root);
    assert_cli_success(&machine_out, "--machine suppresses ANSI");
    assert!(!machine_out.stdout.contains(&0x1b));

    // Invalid `color.branch` or `color.branch.plain` fails closed with exit 128.
    let bad_mode = run_libra_command(&["-c", "color.branch=bogus", "branch"], root);
    assert_eq!(bad_mode.status.code(), Some(128));
    let bad_plain = run_libra_command(
        &[
            "-c",
            "color.branch=never",
            "-c",
            "color.branch.plain=bogus",
            "branch",
        ],
        root,
    );
    assert_eq!(bad_plain.status.code(), Some(128));

    // 3. `color.branch.upstream` styles `[<upstream>]` in `-vv` (default blue, custom green).
    let short = libra_stdout(&["rev-parse", "--short", "HEAD"], root)
        .trim()
        .to_string();
    let vv_default = run_libra_command(&["-c", "color.branch=always", "branch", "-vv"], root);
    assert_cli_success(&vv_default, "branch -vv default upstream color");
    let vv_default_str = String::from_utf8_lossy(&vv_default.stdout);
    assert!(
        vv_default_str.contains(&format!(
            "* \x1b[32mmain\x1b[m {short} [\x1b[34morigin/main\x1b[m] one"
        )),
        "expected default blue upstream color, got: {vv_default_str:?}"
    );

    let vv_custom = run_libra_command(
        &[
            "-c",
            "color.branch=always",
            "-c",
            "color.branch.upstream=green",
            "-c",
            "color.branch.plain=magenta",
            "branch",
            "-vv",
        ],
        root,
    );
    assert_cli_success(&vv_custom, "branch -vv custom upstream color");
    let vv_custom_str = String::from_utf8_lossy(&vv_custom.stdout);
    assert!(
        vv_custom_str.contains("[\x1b[32morigin/main\x1b[m]"),
        "expected custom green upstream color, got: {vv_custom_str:?}"
    );

    // 4. `--column` renders configured colors AND aligns columns by ANSI-stripped width.
    let col_plain = run_libra_command_with_env(
        &["branch", "--column=always", "--color=never"],
        root,
        &[("COLUMNS", "80")],
    );
    assert_cli_success(&col_plain, "branch --column plain");
    let col_color = run_libra_command_with_env(
        &[
            "-c",
            "color.branch=always",
            "-c",
            "color.branch.current=yellow",
            "-c",
            "color.branch.local=blue",
            "branch",
            "--column=always",
        ],
        root,
        &[("COLUMNS", "80")],
    );
    assert_cli_success(&col_color, "branch --column color");
    assert_eq!(
        col_color.stdout,
        b"  \x1b[34mfeat\x1b[m * \x1b[33mmain\x1b[m\n",
        "column colored output mismatch: {:?}",
        String::from_utf8_lossy(&col_color.stdout)
    );
    assert_eq!(
        String::from_utf8_lossy(&col_plain.stdout),
        "  feat * main\n"
    );

    // 5. Detached HEAD uses `color.branch.current` (not hardcoded green).
    assert_cli_success(
        &run_libra_command(&["switch", "--detach", "HEAD"], root),
        "switch --detach",
    );
    let det_colored = run_libra_command(
        &[
            "-c",
            "color.branch=always",
            "-c",
            "color.branch.current=yellow",
            "branch",
        ],
        root,
    );
    assert_cli_success(&det_colored, "detached HEAD color.branch.current=yellow");
    let det_str = String::from_utf8_lossy(&det_colored.stdout);
    assert!(
        det_str.starts_with(&format!("* \x1b[33m(HEAD detached at {short})\x1b[m\n")),
        "expected yellow detached HEAD line, got: {det_str:?}"
    );
}

#[test]
fn rbt08_edit_description_and_branch_ops_expand_prior_tc0284() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Create desc-branch and switch away to second so @{-1} == desc-branch.
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "desc-branch"], root),
        "checkout -b desc-branch",
    );
    std::fs::write(root.join("d.txt"), "d\n").expect("write d");
    assert_cli_success(&run_libra_command(&["add", "d.txt"], root), "add d");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "desc commit", "--no-verify"], root),
        "commit desc",
    );
    let desc_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "second"], root),
        "checkout -b second",
    );
    std::fs::write(root.join("s.txt"), "s\n").expect("write s");
    assert_cli_success(&run_libra_command(&["add", "s.txt"], root), "add s");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second commit", "--no-verify"], root),
        "commit second",
    );
    let second_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], root).stdout)
            .trim()
            .to_string();

    // 1. TC-0284 (t3204#15): `EDITOR=... libra branch --edit-description @{-1}`
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let editor_script = root.join("fake-editor.sh");
        std::fs::write(
            &editor_script,
            "#!/bin/sh\nprintf 'prior branch description\\n' > \"$1\"\n",
        )
        .expect("write fake editor");
        let mut perms = std::fs::metadata(&editor_script)
            .expect("stat fake editor")
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&editor_script, perms).expect("chmod fake editor");

        let edit = run_libra_command_with_env(
            &["branch", "--edit-description", "@{-1}"],
            root,
            &[("EDITOR", editor_script.to_str().expect("editor utf8"))],
        );
        assert_cli_success(&edit, "branch --edit-description @{-1}");

        let desc_val =
            run_libra_command(&["config", "get", "branch.desc-branch.description"], root);
        assert_cli_success(&desc_val, "get branch.desc-branch.description");
        assert_eq!(
            String::from_utf8_lossy(&desc_val.stdout).trim(),
            "prior branch description"
        );
        let second_desc = run_libra_command(&["config", "get", "branch.second.description"], root);
        assert!(
            !second_desc.status.success(),
            "current branch description must stay unset"
        );

        // Also verify @{-1}@{upstream} with --edit-description.
        assert_cli_success(
            &run_libra_command(&["branch", "upstream-branch"], root),
            "create upstream-branch",
        );
        assert_cli_success(
            &run_libra_command(
                &["branch", "--set-upstream-to=upstream-branch", "desc-branch"],
                root,
            ),
            "set upstream of desc-branch",
        );
        let edit_up = run_libra_command_with_env(
            &["branch", "--edit-description", "@{-1}@{upstream}"],
            root,
            &[("EDITOR", editor_script.to_str().expect("editor utf8"))],
        );
        assert_cli_success(&edit_up, "branch --edit-description @{-1}@{upstream}");
        let up_desc = run_libra_command(
            &["config", "get", "branch.upstream-branch.description"],
            root,
        );
        assert_cli_success(&up_desc, "get upstream-branch description");
        assert_eq!(
            String::from_utf8_lossy(&up_desc.stdout).trim(),
            "prior branch description"
        );
    }

    // 2. DEFER-BR-07: `branch -f @{-1} HEAD` moves `desc-branch` to `second_oid`.
    assert_ne!(desc_oid, second_oid);
    assert_cli_success(
        &run_libra_command(&["branch", "-f", "@{-1}", "HEAD"], root),
        "branch -f @{-1} HEAD",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "desc-branch"], root).stdout)
            .trim(),
        second_oid
    );

    // 3. `branch @{-1}` fails with already-exists (not invalid name).
    let create_existing = run_libra_command(&["branch", "@{-1}"], root);
    assert!(!create_existing.status.success());
    let ce_stderr = String::from_utf8_lossy(&create_existing.stderr);
    assert!(
        ce_stderr.contains("desc-branch") && ce_stderr.contains("already exists"),
        "expected already-exists for desc-branch, got: {ce_stderr}"
    );

    // 4. `branch -c @{-1} copied-prior` and `branch -m @{-1} renamed-prior`.
    assert_cli_success(
        &run_libra_command(&["branch", "-c", "@{-1}", "copied-prior"], root),
        "branch -c @{-1} copied-prior",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "copied-prior"], root).stdout)
            .trim(),
        second_oid
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-m", "@{-1}", "renamed-prior"], root),
        "branch -m @{-1} renamed-prior",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "renamed-prior"], root).stdout)
            .trim(),
        second_oid
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/desc-branch"], root)
            .status
            .success(),
        "desc-branch must be renamed away"
    );

    // 5. Missing @{-99} fails cleanly with invalid branch name diagnostic.
    let bad_prior = run_libra_command(&["branch", "-m", "@{-99}", "nope"], root);
    assert!(!bad_prior.status.success());
    let bp_stderr = String::from_utf8_lossy(&bad_prior.stderr);
    assert!(
        bp_stderr.contains("@{-99}"),
        "expected diagnostic mentioning @{{-99}}, got: {bp_stderr}"
    );
}

#[test]
fn rbt11_branch_lists_heads_symrefs_and_t3203_ahead_behind_tc0301_tc0305() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Build pinned t3203 fixture:
    // - c1 tagged `fromtag`
    // - branch-one at c2 (1 commit ahead of fromtag)
    // - branch-two at c1 (at fromtag)
    // - main at c3 (2 commits ahead of fromtag)
    // - detach HEAD at `fromtag` then advance with c_det so HEAD is
    //   `(HEAD detached from fromtag)` and has distinct ahead-behind counts!
    assert_cli_success(&run_libra_command(&["tag", "fromtag"], root), "tag fromtag");
    assert_cli_success(
        &run_libra_command(&["branch", "branch-two"], root),
        "branch branch-two at c1",
    );

    std::fs::write(root.join("b2.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "b2.txt"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "branch-one"], root),
        "branch branch-one at c2",
    );
    let b1_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "branch-one"], root).stdout)
            .trim()
            .to_string();

    std::fs::write(root.join("b3.txt"), "c3\n").expect("write c3");
    assert_cli_success(&run_libra_command(&["add", "b3.txt"], root), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], root),
        "commit c3",
    );

    // Seed remote-tracking branch and refs/heads/* symbolic refs (+ dangling & cyclic).
    assert_cli_success(
        &run_libra_command(
            &["update-ref", "refs/remotes/origin/branch-one", &b1_oid],
            root,
        ),
        "seed origin/branch-one",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/ref-to-branch",
                "refs/heads/branch-one",
            ],
            root,
        ),
        "symbolic-ref ref-to-branch",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/ref-to-remote",
                "refs/remotes/origin/branch-one",
            ],
            root,
        ),
        "symbolic-ref ref-to-remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/ref-to-dangling",
                "refs/heads/missing-target",
            ],
            root,
        ),
        "symbolic-ref ref-to-dangling",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/heads/ref-to-cycle",
                "refs/heads/ref-to-cycle",
            ],
            root,
        ),
        "symbolic-ref ref-to-cycle",
    );

    // Part A: detach HEAD AT `fromtag` (ahead-behind: branch-one/ref-to-* are `1 0`,
    // branch-two is `0 0`, main is `2 0`).
    assert_cli_success(
        &run_libra_command(&["checkout", "fromtag"], root),
        "checkout fromtag",
    );

    // 1. Default `libra branch` renders `<sym> -> <short-target>` and omits dangling/cyclic.
    let plain = run_libra_command(&["branch"], root);
    assert_cli_success(&plain, "branch default listing");
    assert_eq!(
        String::from_utf8_lossy(&plain.stdout),
        concat!(
            "* (HEAD detached at fromtag)\n",
            "  branch-one\n",
            "  branch-two\n",
            "  main\n",
            "  ref-to-branch -> branch-one\n",
            "  ref-to-remote -> origin/branch-one\n",
        )
    );

    // 2. `branch -v` renders symrefs with commit OID + subject (no `->`), matching Git.
    let verbose = run_libra_command(&["branch", "-v"], root);
    assert_cli_success(&verbose, "branch -v listing");
    let v_str = String::from_utf8_lossy(&verbose.stdout);
    let b1_short = &b1_oid[..7];
    assert!(
        v_str.contains("  ref-to-branch") && v_str.contains(&format!("{b1_short} c2")),
        "branch -v should list ref-to-branch with target commit: {v_str}"
    );
    assert!(
        !v_str.contains("ref-to-branch ->"),
        "branch -v must not print '->' for local symref: {v_str}"
    );

    // 3. `%(symref)` and `%(symref:short)` reflect each symref's target.
    let sym_fmt = run_libra_command(
        &["branch", "--format=%(refname)|%(symref)|%(symref:short)"],
        root,
    );
    assert_cli_success(&sym_fmt, "branch --format %(symref)");
    assert_eq!(
        String::from_utf8_lossy(&sym_fmt.stdout),
        concat!(
            "(HEAD detached at fromtag)||\n",
            "refs/heads/branch-one||\n",
            "refs/heads/branch-two||\n",
            "refs/heads/main||\n",
            "refs/heads/ref-to-branch|refs/heads/branch-one|branch-one\n",
            "refs/heads/ref-to-remote|refs/remotes/origin/branch-one|origin/branch-one\n",
        )
    );

    // 4. Filters (`--points-at`, `<pattern>`) apply to resolved `refs/heads/*` symrefs.
    let pts = run_libra_command(&["branch", "--points-at", "branch-one"], root);
    assert_cli_success(&pts, "branch --points-at branch-one");
    assert_eq!(
        String::from_utf8_lossy(&pts.stdout),
        concat!(
            "  branch-one\n",
            "  ref-to-branch -> branch-one\n",
            "  ref-to-remote -> origin/branch-one\n",
        )
    );

    // 5. TC-0305 (t3203#32) & TC-0301 (t3203#33) with `(HEAD detached at fromtag)`:
    //    ref-to-branch 1 0, ref-to-remote 1 0, main 2 0, branch-two 0 0.
    let ab_default = run_libra_command(
        &["branch", "--format=%(refname) %(ahead-behind:HEAD)"],
        root,
    );
    assert_cli_success(&ab_default, "t3203#32 ahead-behind default");
    assert_eq!(
        String::from_utf8_lossy(&ab_default.stdout),
        concat!(
            "(HEAD detached at fromtag) 0 0\n",
            "refs/heads/branch-one 1 0\n",
            "refs/heads/branch-two 0 0\n",
            "refs/heads/main 2 0\n",
            "refs/heads/ref-to-branch 1 0\n",
            "refs/heads/ref-to-remote 1 0\n",
        )
    );

    let ab_asc = run_libra_command(
        &[
            "branch",
            "--format=%(refname) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=ahead-behind:HEAD",
        ],
        root,
    );
    assert_cli_success(&ab_asc, "t3203#33 --sort=ahead-behind:HEAD");
    assert_eq!(
        String::from_utf8_lossy(&ab_asc.stdout),
        concat!(
            "(HEAD detached at fromtag) 0 0\n",
            "refs/heads/branch-two 0 0\n",
            "refs/heads/branch-one 1 0\n",
            "refs/heads/ref-to-branch 1 0\n",
            "refs/heads/ref-to-remote 1 0\n",
            "refs/heads/main 2 0\n",
        )
    );

    let ab_desc = run_libra_command(
        &[
            "branch",
            "--format=%(refname) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=-ahead-behind:HEAD",
        ],
        root,
    );
    assert_cli_success(&ab_desc, "t3203#33 --sort=-ahead-behind:HEAD");
    assert_eq!(
        String::from_utf8_lossy(&ab_desc.stdout),
        concat!(
            "(HEAD detached at fromtag) 0 0\n",
            "refs/heads/main 2 0\n",
            "refs/heads/branch-one 1 0\n",
            "refs/heads/ref-to-branch 1 0\n",
            "refs/heads/ref-to-remote 1 0\n",
            "refs/heads/branch-two 0 0\n",
        )
    );

    // Part B: advance detached HEAD so label becomes `(HEAD detached from fromtag)`.
    std::fs::write(root.join("det.txt"), "det\n").expect("write det");
    assert_cli_success(&run_libra_command(&["add", "det.txt"], root), "add det");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "detached commit", "--no-verify"], root),
        "commit det",
    );
    let from_ab = run_libra_command(
        &[
            "branch",
            "--format=%(refname) %(ahead-behind:HEAD)",
            "--sort=refname",
            "--sort=-ahead-behind:HEAD",
        ],
        root,
    );
    assert_cli_success(&from_ab, "t3203#33 detached from fromtag");
    assert_eq!(
        String::from_utf8_lossy(&from_ab.stdout),
        concat!(
            "(HEAD detached from fromtag) 0 0\n",
            "refs/heads/main 2 1\n",
            "refs/heads/branch-one 1 1\n",
            "refs/heads/ref-to-branch 1 1\n",
            "refs/heads/ref-to-remote 1 1\n",
            "refs/heads/branch-two 0 1\n",
        )
    );
}

/// CFP-03 AC5 (`TC-0180` / `t/t3200-branch.sh#188`):
/// `libra branch --delete-merged <pattern>` with `--dry-run`, `remote.<r>.push`
/// self-push skip, `branch.<name>.deleteMerged=false`, bare remote name via
/// `refs/remotes/<r>/HEAD`, local upstream chain protection, branch-pattern
/// filtering, `-i`, and `--json`.
#[test]
fn cfp03_branch_delete_merged_git_parity() {
    let tmp = tempdir().expect("tempdir");
    let origin = tmp.path().join("origin.git");
    let custom = tmp.path().join("custom.git");
    let work = tmp.path().join("work");
    fs::create_dir_all(&origin).expect("mkdir origin");
    fs::create_dir_all(&custom).expect("mkdir custom");
    fs::create_dir_all(&work).expect("mkdir work");

    assert_cli_success(
        &run_libra_command(&["init", "--bare", origin.to_str().unwrap()], tmp.path()),
        "init bare origin",
    );
    assert_cli_success(
        &run_libra_command(&["init", "--bare", custom.to_str().unwrap()], tmp.path()),
        "init bare custom",
    );

    init_repo_via_cli(&work);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Delete Merged"], &work),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "dm@example.com"], &work),
        "user.email",
    );
    fs::write(work.join("base.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "base.txt"], &work), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &work),
        "commit base",
    );

    // 1. `--dry-run` without `--delete-merged` must fail with exit 128.
    let bad_dry = run_libra_command(&["branch", "--dry-run"], &work);
    assert_eq!(
        bad_dry.status.code(),
        Some(128),
        "expected exit 128 for --dry-run without --delete-merged, stderr={}",
        String::from_utf8_lossy(&bad_dry.stderr)
    );
    assert!(
        String::from_utf8_lossy(&bad_dry.stderr).contains("--dry-run requires --delete-merged")
    );

    // 2. Push `main` to origin & custom, fetch so tracking refs exist.
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", origin.to_str().unwrap()],
            &work,
        ),
        "remote add origin",
    );
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "custom", custom.to_str().unwrap()],
            &work,
        ),
        "remote add custom",
    );
    assert_cli_success(
        &run_libra_command(&["push", "-u", "origin", "main"], &work),
        "push -u origin main",
    );
    assert_cli_success(
        &run_libra_command(&["push", "custom", "main"], &work),
        "push custom main",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &work),
        "fetch origin",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "custom"], &work),
        "fetch custom",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "symbolic-ref",
                "refs/remotes/origin/HEAD",
                "refs/remotes/origin/main",
            ],
            &work,
        ),
        "set origin/HEAD",
    );

    // Create branches at base (merged into origin/main & custom/main):
    // - `feat/merged`: tracks origin/main -> eligible for deletion
    // - `feat/protected`: tracks origin/main, branch.feat/protected.deleteMerged = false -> skipped
    // - `feat/unmerged`: tracks origin/main, has extra commit -> NOT merged
    // - `custom-push-same`: tracks custom/main, remote.custom.push maps it to refs/heads/main -> skipped (`t3200#188`)
    // - `chain-a` -> tracks origin/main (merged)
    // - `chain-b` -> tracks local `chain-a` (merged)
    // - `chain-c` -> tracks local `chain-b` (unmerged) => `chain-b` spared & upstream cleared; `chain-a` deleted!
    // - `stay-here`: checked out so `main` is NOT current (we can verify `main` is skipped due to same-name push!)
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "feat/merged", "origin/main"], &work),
        "create feat/merged",
    );
    assert_cli_success(
        &run_libra_command(
            &["branch", "--track", "feat/protected", "origin/main"],
            &work,
        ),
        "create feat/protected",
    );
    assert_cli_success(
        &run_libra_command(
            &["config", "branch.feat/protected.deleteMerged", "false"],
            &work,
        ),
        "disable deleteMerged on feat/protected",
    );
    assert_cli_success(
        &run_libra_command(
            &["branch", "--track", "feat/unmerged", "origin/main"],
            &work,
        ),
        "create feat/unmerged",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "feat/unmerged"], &work),
        "switch feat/unmerged",
    );
    fs::write(work.join("unmerged.txt"), "unmerged\n").expect("write unmerged");
    assert_cli_success(
        &run_libra_command(&["add", "unmerged.txt"], &work),
        "add unmerged",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "unmerged", "--no-verify"], &work),
        "commit unmerged",
    );

    // Custom push refspec redirecting `custom-push-same` to `custom`'s `main` (same as its upstream!).
    assert_cli_success(
        &run_libra_command(
            &["branch", "--track", "custom-push-same", "custom/main"],
            &work,
        ),
        "create custom-push-same",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "remote.custom.push",
                "refs/heads/custom-push-same:refs/heads/main",
            ],
            &work,
        ),
        "set remote.custom.push",
    );

    // Local upstream chain: chain-a -> origin/main, chain-b -> chain-a, chain-c -> chain-b (unmerged)
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "chain-a", "origin/main"], &work),
        "create chain-a",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "--track=direct", "chain-b", "chain-a"], &work),
        "create chain-b",
    );
    assert_cli_success(
        &run_libra_command(
            &["switch", "-c", "chain-c", "--track=direct", "chain-b"],
            &work,
        ),
        "create chain-c",
    );
    fs::write(work.join("chain.txt"), "chain-c\n").expect("write chain");
    assert_cli_success(
        &run_libra_command(&["add", "chain.txt"], &work),
        "add chain",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "chain-c", "--no-verify"], &work),
        "commit chain-c",
    );

    // Switch to an unrelated branch `stay-here` so `main` is NOT checked out.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "stay-here", "main"], &work),
        "switch -c stay-here",
    );

    let branch_exists = |name: &str| {
        run_libra_command(
            &["show-ref", "--verify", &format!("refs/heads/{name}")],
            &work,
        )
        .status
        .success()
    };

    // 3. Dry run with bare remote name `origin` (resolves via `refs/remotes/origin/HEAD` -> `origin/main`).
    //    `chain-a` is protected here because `chain-b` (tracking `chain-a`) does not match `origin`!
    let dry = run_libra_command(&["branch", "--dry-run", "--delete-merged", "origin"], &work);
    assert_cli_success(&dry, "branch --dry-run --delete-merged origin");
    let dry_out = String::from_utf8_lossy(&dry.stdout);
    let dry_err = String::from_utf8_lossy(&dry.stderr);
    assert!(
        dry_out.contains("Would delete branch feat/merged"),
        "dry-run stdout:\n{dry_out}"
    );
    assert!(
        !dry_out.contains("Would delete branch chain-a"),
        "chain-a must be protected while chain-b is not matched:\n{dry_out}"
    );
    assert!(
        !dry_out.contains("Would delete branch main"),
        "same-name main must be skipped:\n{dry_out}"
    );
    assert!(
        !dry_out.contains("Would delete branch feat/unmerged"),
        "unmerged branch must be skipped:\n{dry_out}"
    );
    assert!(
        !dry_out.contains("Would delete branch chain-b"),
        "local upstream of unmerged chain-c must be spared:\n{dry_out}"
    );
    assert!(
        dry_err.contains("Skipping 'feat/protected' (branch.feat/protected.deleteMerged is false)"),
        "expected deleteMerged=false skip notice on stderr:\n{dry_err}"
    );
    assert!(
        branch_exists("feat/merged") && branch_exists("chain-a"),
        "dry-run must not delete any branch"
    );

    // Dry run matching BOTH `origin` and `chain-a` DOES plan deleting `chain-a` while sparing `chain-b`!
    let dry_both = run_libra_command(
        &[
            "branch",
            "--dry-run",
            "--delete-merged",
            "origin",
            "--delete-merged",
            "chain-a",
        ],
        &work,
    );
    assert_cli_success(
        &dry_both,
        "branch --dry-run --delete-merged origin --delete-merged chain-a",
    );
    let dry_both_out = String::from_utf8_lossy(&dry_both.stdout);
    assert!(
        dry_both_out.contains("Would delete branch feat/merged")
            && dry_both_out.contains("Would delete branch chain-a")
            && !dry_both_out.contains("Would delete branch chain-b"),
        "dry-run both stdout:\n{dry_both_out}"
    );

    // 4. Custom push mapping protection (`t/t3200-branch.sh#188`):
    //    `custom-push-same` pushes to `custom/main`, so `--delete-merged custom/main` must skip it!
    let custom_out = run_libra_command(&["branch", "--delete-merged", "custom/main"], &work);
    assert_cli_success(&custom_out, "branch --delete-merged custom/main");
    assert!(
        branch_exists("custom-push-same"),
        "branch pushing to its own upstream via remote.custom.push must not be deleted"
    );

    // Adding a negative push refspec `^refs/heads/custom-push-same` un-maps it -> now deletable!
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "--add",
                "remote.custom.push",
                "^refs/heads/custom-push-same",
            ],
            &work,
        ),
        "add negative push refspec",
    );
    let custom_del = run_libra_command(&["branch", "--delete-merged", "custom/main"], &work);
    assert_cli_success(
        &custom_del,
        "delete custom-push-same after negative push refspec",
    );
    assert!(
        !branch_exists("custom-push-same"),
        "negative push refspec removes self-push protection, so branch must be deleted"
    );

    // 5. Real `--delete-merged origin/main` + `--delete-merged chain-a`:
    //    deletes `feat/merged` and `chain-a`, spares `chain-b` (clearing its upstream!),
    //    keeps `main`, `feat/protected`, `feat/unmerged`, `chain-c`, `stay-here`.
    let real = run_libra_command(
        &[
            "branch",
            "--delete-merged",
            "origin/main",
            "--delete-merged",
            "chain-a",
        ],
        &work,
    );
    assert_cli_success(
        &real,
        "branch --delete-merged origin/main --delete-merged chain-a",
    );
    let real_out = String::from_utf8_lossy(&real.stdout);
    assert!(real_out.contains("Deleted branch feat/merged"));
    assert!(real_out.contains("Deleted branch chain-a"));
    assert!(!branch_exists("feat/merged"));
    assert!(!branch_exists("chain-a"));
    assert!(branch_exists("main"), "same-name main kept");
    assert!(branch_exists("feat/protected"), "deleteMerged=false kept");
    assert!(branch_exists("feat/unmerged"), "unmerged kept");
    assert!(branch_exists("chain-b"), "spared local upstream kept");
    assert!(branch_exists("chain-c"), "unmerged child kept");
    assert!(branch_exists("stay-here"), "current branch kept");

    // `chain-b` was spared while its local upstream `chain-a` was deleted -> upstream cleared!
    assert!(
        !run_libra_command(&["config", "get", "branch.chain-b.remote"], &work)
            .status
            .success(),
        "spared branch.chain-b.remote must be cleared when chain-a is deleted"
    );
    assert!(
        !run_libra_command(&["config", "get", "branch.chain-b.merge"], &work)
            .status
            .success(),
        "spared branch.chain-b.merge must be cleared when chain-a is deleted"
    );

    // 6. Redirecting `remote.origin.push` away from `refs/heads/main` allows deleting `main`!
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "remote.origin.push",
                "refs/heads/*:refs/heads/published/*",
            ],
            &work,
        ),
        "redirect remote.origin.push",
    );
    let json_del = run_libra_command(
        &[
            "--json",
            "branch",
            "--delete-merged",
            "origin/main",
            "MAIN",
            "-i",
        ],
        &work,
    );
    assert_cli_success(
        &json_del,
        "--json branch --delete-merged origin/main MAIN -i",
    );
    assert!(
        !branch_exists("main"),
        "main must be deleted when remote.origin.push redirects it away and -i matches MAIN"
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_del.stdout).expect("valid json output");
    assert_eq!(parsed["data"]["dry_run"], false);
    assert_eq!(parsed["data"]["deleted"][0]["name"], "main");
}

/// GIC-07 (`#686`, AC1, TC-0233 / `t/t3200-branch.sh#95`):
/// `branch -d` and `branch -D` refuse deleting a branch held by an active
/// `bisect` session in THIS or ANY OTHER worktree on both SQLite and pure-Redb.
#[test]
fn branch_delete_refuses_active_bisect_in_worktree_tc0233() {
    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    assert_cli_success(
        &run_libra_command(&["init", "--initial-branch", "main"], p),
        "init",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Test"], p),
        "name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "test@example.com"], p),
        "email",
    );
    for (idx, content) in [(1, "1\n"), (2, "2\n"), (3, "3\n")] {
        std::fs::write(p.join("a.txt"), content).unwrap();
        assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", &format!("c{idx}"), "--no-verify"], p),
            "commit",
        );
    }

    // Create linked worktree `my7` at `./my7` with branch `my7` via `--git-compat -b my7`.
    assert_cli_success(
        &run_libra_command(&["worktree", "add", "--git-compat", "-b", "my7", "my7"], p),
        "worktree add --git-compat -b my7 my7",
    );
    let wt = p.join("my7");
    let wt_str = wt.to_str().expect("utf8 wt");
    for (idx, content) in [(1, "w1\n"), (2, "w2\n")] {
        std::fs::write(wt.join("w.txt"), content).unwrap();
        assert_cli_success(
            &run_libra_command(&["-C", wt_str, "add", "w.txt"], p),
            "wt add",
        );
        assert_cli_success(
            &run_libra_command(
                &[
                    "-C",
                    wt_str,
                    "commit",
                    "-m",
                    &format!("w{idx}"),
                    "--no-verify",
                ],
                p,
            ),
            "wt commit",
        );
    }

    // Start bisect in `my7` (detaching HEAD while recording `orig_head_name = "my7"`).
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "bisect", "start", "HEAD", "HEAD~2"], p),
        "-C my7 bisect start HEAD HEAD~2",
    );

    // 1. `branch -d my7` from main worktree must fail with bisect in-use diagnostic.
    let del_main = run_libra_command(&["branch", "-d", "my7"], p);
    assert_eq!(del_main.status.code(), Some(1));
    let del_main_err = String::from_utf8_lossy(&del_main.stderr);
    assert!(
        del_main_err.contains("cannot delete branch 'my7' used by worktree")
            && del_main_err.contains("bisect"),
        "expected bisect in-use error from main, got: {del_main_err}"
    );

    // 2. `branch -d my7` from inside `my7` itself must ALSO fail.
    let del_wt = run_libra_command(&["-C", wt_str, "branch", "-d", "my7"], p);
    assert_eq!(del_wt.status.code(), Some(1));
    let del_wt_err = String::from_utf8_lossy(&del_wt.stderr);
    assert!(
        del_wt_err.contains("cannot delete branch 'my7' used by worktree")
            && del_wt_err.contains("bisect"),
        "expected bisect in-use error from wt, got: {del_wt_err}"
    );

    // 3. `branch -D my7` must ALSO fail while bisect holds `my7`.
    let force_del = run_libra_command(&["branch", "-D", "my7"], p);
    assert_eq!(force_del.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&force_del.stderr)
            .contains("cannot delete branch 'my7' used by worktree"),
        "branch -D must also refuse deleting bisect-held branch"
    );

    // Branch `my7` still exists.
    assert_cli_success(
        &run_libra_command(&["rev-parse", "--verify", "refs/heads/my7"], p),
        "my7 still exists",
    );

    // After `bisect reset` and detaching `my7`, `branch -D my7` succeeds.
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "bisect", "reset"], p),
        "-C my7 bisect reset",
    );
    assert_cli_success(
        &run_libra_command(&["-C", wt_str, "switch", "--detach", "HEAD"], p),
        "detach wt",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "my7"], p),
        "branch -D my7 after bisect reset & detach",
    );

    // 4. Main-worktree bisect also guards its own `orig_head_name` branch against `branch -d`.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "local-bisect"], p),
        "switch local-bisect",
    );
    assert_cli_success(
        &run_libra_command(&["bisect", "start", "HEAD", "HEAD~2"], p),
        "main bisect start",
    );
    let del_local = run_libra_command(&["branch", "-d", "local-bisect"], p);
    assert_eq!(del_local.status.code(), Some(1));
    let del_local_err = String::from_utf8_lossy(&del_local.stderr);
    assert!(
        del_local_err.contains("cannot delete branch 'local-bisect' used by worktree")
            && del_local_err.contains("bisect"),
        "main bisect must guard local-bisect: {del_local_err}"
    );
}

/// GIC-07 (`#686`, AC2, `DEFER-BR-02` / `t/t3200-branch.sh` #163, #164, #166, #167):
/// global `-C` works with `branch.sort` validation (`TC-0236`), `--no-sort`
/// (`TC-0295`/`TC-0297`), and explicit `--sort` override (`TC-0302`).
#[test]
fn branch_t3200_defer_br02_global_c_sort_controls_tc0236_tc0295_tc0302() {
    let outer = tempdir().expect("outer tempdir");
    let repo = outer.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_str().expect("utf8");

    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "init", "--initial-branch", "main"],
            outer.path(),
        ),
        "-C init",
    );
    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "config", "user.name", "Test"],
            outer.path(),
        ),
        "name",
    );
    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "config", "user.email", "test@example.com"],
            outer.path(),
        ),
        "email",
    );
    std::fs::write(repo.join("a.txt"), "1\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["-C", repo_str, "add", "a.txt"], outer.path()),
        "add",
    );
    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "commit", "-m", "c1", "--no-verify"],
            outer.path(),
        ),
        "c1",
    );
    assert_cli_success(
        &run_libra_command(&["-C", repo_str, "branch", "alpha"], outer.path()),
        "branch alpha",
    );
    assert_cli_success(
        &run_libra_command(&["-C", repo_str, "branch", "zeta"], outer.path()),
        "branch zeta",
    );

    // TC-0295 / TC-0297 / TC-0302 (`t3200#163,#164,#166`): configured `branch.sort=-refname`,
    // overridden by `--no-sort` and `--sort=refname`.
    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "config", "branch.sort", "-refname"],
            outer.path(),
        ),
        "set branch.sort=-refname",
    );
    let desc = run_libra_command(
        &["-C", repo_str, "branch", "--format=%(refname:short)"],
        outer.path(),
    );
    assert_cli_success(&desc, "branch with configured -refname");
    let desc_lines: Vec<&str> = std::str::from_utf8(&desc.stdout).unwrap().lines().collect();
    assert_eq!(desc_lines, vec!["zeta", "main", "alpha"]);

    let no_sort = run_libra_command(
        &[
            "-C",
            repo_str,
            "branch",
            "--no-sort",
            "--format=%(refname:short)",
        ],
        outer.path(),
    );
    assert_cli_success(&no_sort, "branch --no-sort");
    let no_sort_lines: Vec<&str> = std::str::from_utf8(&no_sort.stdout)
        .unwrap()
        .lines()
        .collect();
    assert_eq!(no_sort_lines, vec!["alpha", "main", "zeta"]);

    let asc = run_libra_command(
        &[
            "-C",
            repo_str,
            "branch",
            "--sort=refname",
            "--format=%(refname:short)",
        ],
        outer.path(),
    );
    assert_cli_success(&asc, "branch --sort=refname");
    let asc_lines: Vec<&str> = std::str::from_utf8(&asc.stdout).unwrap().lines().collect();
    assert_eq!(asc_lines, vec!["alpha", "main", "zeta"]);

    // TC-0236 (`t3200#167`): invalid `branch.sort` fails with diagnostic (and `--no-sort` overrides it).
    assert_cli_success(
        &run_libra_command(
            &["-C", repo_str, "config", "branch.sort", "invalid-sort-key"],
            outer.path(),
        ),
        "set invalid branch.sort",
    );
    let bad = run_libra_command(&["-C", repo_str, "branch"], outer.path());
    assert!(!bad.status.success(), "invalid branch.sort must fail");
    let override_bad = run_libra_command(
        &[
            "-C",
            repo_str,
            "branch",
            "--no-sort",
            "--format=%(refname:short)",
        ],
        outer.path(),
    );
    assert_cli_success(&override_bad, "--no-sort overrides invalid branch.sort");
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn branch_delete_fails_closed_when_sqlite_bisect_table_missing() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    let env = [("LIBRA_STORAGE_BACKEND", "sqlite")];

    assert_cli_success(
        &run_libra_command_with_env(&["init", "--initial-branch", "main"], p, &env),
        "init sqlite repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "Test"], p, &env),
        "set name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "test@example.com"], p, &env),
        "set email",
    );
    fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], p, &env),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "initial", "--no-verify"], p, &env),
        "commit",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "topic"], p, &env),
        "create topic branch",
    );

    // Drop `bisect_state` after migrations have already run (simulating DB
    // corruption or an incomplete migration) and verify both `-d` and `-D`
    // fail closed without deleting `topic`.
    let db_url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    let mut opts = sea_orm::ConnectOptions::new(db_url);
    opts.max_connections(1);
    let db = Database::connect(opts).await.expect("connect sqlite");
    db.execute_raw(Statement::from_string(
        sea_orm::DatabaseBackend::Sqlite,
        "DROP TABLE bisect_state".to_string(),
    ))
    .await
    .expect("drop bisect_state");
    db.close().await.expect("close sqlite");

    for flag in ["-d", "-D"] {
        let del = run_libra_command_with_env(&["branch", flag, "topic"], p, &env);
        assert!(
            !del.status.success(),
            "branch {flag} must fail closed when bisect_state table is missing; stdout={:?} stderr={:?}",
            String::from_utf8_lossy(&del.stdout),
            String::from_utf8_lossy(&del.stderr),
        );
        let stderr = String::from_utf8_lossy(&del.stderr);
        assert!(
            stderr.contains("bisect"),
            "expected bisect probe error in stderr for branch {flag}, got: {stderr}"
        );
        assert_cli_success(
            &run_libra_command_with_env(&["rev-parse", "--verify", "refs/heads/topic"], p, &env),
            "topic branch must remain intact after fail-closed delete",
        );
    }
}

/// CSR2-02 AC3 (#671): Upstream `t3200-branch.sh` #41–#43 (`TC-0220`, `TC-0221`,
/// `TC-0222`) — deleting branches while on an unborn orphan branch:
/// - Without upstream (unborn HEAD), `branch -d` refuses with `not fully merged`
///   (never `fatal: cannot get HEAD commit`).
/// - With a configured upstream that contains the branch, `branch -d` succeeds
///   even when HEAD is unborn (matching Git `builtin/branch.c:check_branch_commit`).
/// - With a configured upstream that does NOT contain the branch, `branch -d`
///   refuses with `not fully merged`.
#[test]
fn csr2_02_t3200_orphan_branch_delete_sequences() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("a.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    // Branch merged into main, with upstream tracking main.
    assert_cli_success(
        &run_libra_command(&["branch", "merged-with-upstream", &c1], p),
        "create merged-with-upstream",
    );
    assert_cli_success(
        &run_libra_command(
            &["branch", "--set-upstream-to=main", "merged-with-upstream"],
            p,
        ),
        "set upstream for merged-with-upstream",
    );

    // Advance main so c1 is strictly behind main.
    fs::write(p.join("a.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );

    // Branch without upstream (at main).
    assert_cli_success(
        &run_libra_command(&["branch", "to-delete-no-upstream"], p),
        "create to-delete-no-upstream",
    );

    // Diverged branch tracking main (NOT merged into main).
    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "unmerged-with-upstream", &c1], p),
        "checkout -b unmerged-with-upstream",
    );
    fs::write(p.join("diverge.txt"), "diverge\n").expect("write diverge");
    assert_cli_success(
        &run_libra_command(&["add", "diverge.txt"], p),
        "add diverge",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "diverge", "--no-verify"], p),
        "commit diverge",
    );
    assert_cli_success(
        &run_libra_command(
            &["branch", "--set-upstream-to=main", "unmerged-with-upstream"],
            p,
        ),
        "set upstream for unmerged-with-upstream",
    );

    // Switch to an unborn orphan branch (t3200#41-#43).
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], p),
        "checkout main",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--orphan", "orphan"], p),
        "checkout --orphan orphan",
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "HEAD"], p)
            .status
            .success(),
        "HEAD must be unborn on orphan branch"
    );

    // 1. Unborn HEAD + no upstream: `branch -d` must fail with `not fully merged` (not `cannot get HEAD commit`).
    let del_no_up = run_libra_command(&["branch", "-d", "to-delete-no-upstream"], p);
    assert_eq!(
        del_no_up.status.code(),
        Some(1),
        "branch -d on unborn HEAD without upstream must exit 1; stderr={}",
        String::from_utf8_lossy(&del_no_up.stderr)
    );
    let stderr_no_up = String::from_utf8_lossy(&del_no_up.stderr);
    assert!(
        stderr_no_up.contains("not fully merged"),
        "expected 'not fully merged' diagnostic, got: {stderr_no_up}"
    );
    assert!(
        !stderr_no_up.contains("cannot get HEAD commit"),
        "must not emit 'cannot get HEAD commit': {stderr_no_up}"
    );
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/heads/to-delete-no-upstream"],
            p,
        ),
        "to-delete-no-upstream must still exist",
    );

    // 2. Unborn HEAD + merged into configured upstream (`main`): `branch -d` must succeed.
    let del_merged_up = run_libra_command(&["branch", "-d", "merged-with-upstream"], p);
    assert_cli_success(
        &del_merged_up,
        "branch -d merged-with-upstream on unborn HEAD must succeed",
    );
    assert!(
        !run_libra_command(
            &["rev-parse", "--verify", "refs/heads/merged-with-upstream"],
            p
        )
        .status
        .success(),
        "merged-with-upstream must be deleted"
    );

    // 3. Unborn HEAD + NOT merged into configured upstream (`main`): `branch -d` must fail with `not fully merged`.
    let del_unmerged_up = run_libra_command(&["branch", "-d", "unmerged-with-upstream"], p);
    assert_eq!(
        del_unmerged_up.status.code(),
        Some(1),
        "branch -d unmerged-with-upstream must exit 1; stderr={}",
        String::from_utf8_lossy(&del_unmerged_up.stderr)
    );
    assert!(
        String::from_utf8_lossy(&del_unmerged_up.stderr).contains("not fully merged"),
        "expected 'not fully merged', got: {}",
        String::from_utf8_lossy(&del_unmerged_up.stderr)
    );

    // 4. `branch -D` force-deletes cleanly on unborn HEAD, and cleanup `checkout main` works.
    assert_cli_success(
        &run_libra_command(&["branch", "-D", "to-delete-no-upstream"], p),
        "branch -D on unborn HEAD",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "-f", "main"], p),
        "checkout back to main from unborn orphan",
    );
}

fn check_forced_destination_policy(flag: &str) {
    for (key, description) in [("protect", "protected"), ("archive", "archived")] {
        let repo = create_committed_repo_via_cli();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["branch", "target"], p),
            "create destination",
        );
        assert_cli_success(
            &run_libra_command(
                &["commit", "--allow-empty", "-m", "new tip", "--no-verify"],
                p,
            ),
            "advance source",
        );
        assert_cli_success(
            &run_libra_command(&["metadata", "set", key, "true", "--branch", "target"], p),
            "set policy",
        );
        let source = branch_tip(p, "main");
        let target = branch_tip(p, "target");
        assert_ne!(source, target);
        let log = run_libra_command(&["reflog", "show", "target"], p);
        assert_cli_success(&log, "read destination reflog");
        let result = run_libra_command(&["branch", flag, "main", "target"], p);
        assert!(
            !result.status.success(),
            "{flag} replaced a {description} destination"
        );
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(description),
            "{result:?}"
        );
        assert_eq!(branch_tip(p, "target"), target);
        assert_eq!(branch_tip(p, "main"), source);
        assert_eq!(
            run_libra_command(&["reflog", "show", "target"], p).stdout,
            log.stdout
        );
        let policy = run_libra_command(&["metadata", "get", key, "--branch", "target"], p);
        assert_cli_success(&policy, "read preserved policy");
        assert_eq!(String::from_utf8_lossy(&policy.stdout).trim(), "true");
        assert_eq!(
            run_libra_command(&["branch", "--show-current"], p).stdout,
            b"main\n"
        );
    }
}

#[test]
fn forced_rename_preserves_destination_policy_1257() {
    check_forced_destination_policy("-M");
}

#[test]
fn forced_copy_preserves_destination_policy_1257() {
    check_forced_destination_policy("-C");
}

#[test]
fn ordinary_copy_creates_current_unborn_branch_1257() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let original = branch_tip(p, "main");
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "topic"], p),
        "create unborn HEAD",
    );
    assert!(
        !run_libra_command(&["branch", "-C", "main", "topic"], p)
            .status
            .success()
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/topic"], p)
            .status
            .success()
    );
    assert_cli_success(
        &run_libra_command(&["branch", "-c", "main", "topic"], p),
        "copy to unborn HEAD",
    );
    assert_eq!(branch_tip(p, "topic"), original);
    assert_eq!(branch_tip(p, "main"), original);
    assert_eq!(
        run_libra_command(&["branch", "--show-current"], p).stdout,
        b"topic\n"
    );
}

async fn set_destination_protection(repo: &std::path::Path, name: &str) {
    let meta = libra::storage::runtime::open_repo_metadata_store_read_write(&repo.join(".libra"))
        .await
        .unwrap();
    meta.set_metadata("branch", name, "protect", "true", "text")
        .await
        .unwrap();
}

#[cfg(debug_assertions)]
#[tokio::test]
async fn forced_rename_checks_destination_created_after_preflight_1257() {
    let repo = setup_issue1040_main_repo();
    let p = repo.path();
    let source = branch_tip(p, "main");
    let competing = branch_tip(p, "main~1");
    set_destination_protection(p, "target").await;
    let before = run_libra_command(&["--json", "reflog", "show", "refs/heads/main"], p);
    assert_cli_success(&before, "read source reflog");
    let out = run_libra_command_with_env(
        &["branch", "-M", "main", "target"],
        p,
        &[
            ("LIBRA_TEST_BRANCH_RENAME_RACE", "create-dest-before-txn"),
            ("LIBRA_TEST_BRANCH_RENAME_RACE_OID", competing.as_str()),
        ],
    );
    assert!(!out.status.success(), "replaced the concurrent destination");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("protected"),
        "{out:?}"
    );
    assert_eq!(branch_tip(p, "main"), source);
    assert_eq!(branch_tip(p, "target"), competing);
    assert_eq!(
        run_libra_command(&["symbolic-ref", "HEAD"], p).stdout,
        b"refs/heads/main\n"
    );
    assert_eq!(
        run_libra_command(&["--json", "reflog", "show", "refs/heads/main"], p).stdout,
        before.stdout
    );
    let policy = run_libra_command(&["metadata", "get", "protect", "--branch", "target"], p);
    assert_cli_success(&policy, "read restored destination protection");
    assert_eq!(String::from_utf8_lossy(&policy.stdout).trim(), "true");
}

#[tokio::test]
async fn forced_rename_checks_linked_head_symref_destination_1257() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for args in [
        &["branch", "src"][..],
        &["switch", "--detach", "HEAD"],
        &["worktree", "add", "wt-policy", "main"],
    ] {
        assert_cli_success(
            &run_libra_command(args, p),
            "set up detached main and attached linked worktree",
        );
    }
    let linked = p.join(".libra/worktree/linked/wt-policy");
    let symref = "refs/heads/via-head";
    assert_cli_success(
        &run_libra_command(&["symbolic-ref", symref, "HEAD"], &linked),
        "create destination via linked HEAD",
    );
    set_destination_protection(p, "via-head").await;
    let before = branch_tip(&linked, "src");
    let out = run_libra_command(&["branch", "-M", "src", "via-head"], &linked);
    assert!(
        !out.status.success(),
        "overwrote a protected linked HEAD chain"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("protected"),
        "{out:?}"
    );
    assert_eq!(branch_tip(&linked, "src"), before);
    let target = run_libra_command(&["symbolic-ref", "--no-recurse", symref], &linked);
    assert_cli_success(&target, "read preserved symbolic destination");
    assert_eq!(target.stdout, b"HEAD\n");
}

#[cfg(all(
    debug_assertions,
    feature = "storage-redb",
    not(feature = "storage-sqlite")
))]
mod late_policy {
    use super::*;

    fn run(p: &std::path::Path, args: &[&str]) -> Vec<u8> {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &args.join(" "));
        out.stdout
    }

    fn check_replacement(args: &[&str]) {
        for (policy, description) in [("protect", "protected"), ("archive", "archived")] {
            let repo = create_committed_repo_via_cli();
            let root = repo.path();
            run(root, &["branch", "--create-reflog", "target"]);
            fs::write(root.join("tracked.txt"), "advanced\n").unwrap();
            run(root, &["add", "tracked.txt"]);
            run(root, &["commit", "-m", "advanced", "--no-verify"]);
            assert_ne!(branch_tip(root, "main"), branch_tip(root, "target"));
            for branch in ["main", "target"] {
                run(
                    root,
                    &["metadata", "set", "owner", branch, "--branch", branch],
                );
                run(
                    root,
                    &["config", &format!("branch.{branch}.marker"), branch],
                );
            }
            let state = || {
                let mut rows = vec![
                    run(root, &["symbolic-ref", "HEAD"]),
                    fs::read(root.join(".libra/index")).unwrap(),
                    fs::read(root.join("tracked.txt")).unwrap(),
                ];
                for name in ["main", "target"] {
                    rows.push(run(root, &["rev-parse", &format!("refs/heads/{name}")]));
                    rows.push(run(root, &["reflog", "show", name]));
                    rows.push(run(root, &["metadata", "get", "owner", "--branch", name]));
                    rows.push(run(
                        root,
                        &["config", "get", &format!("branch.{name}.marker")],
                    ));
                }
                rows
            };
            let before = state();
            let result = run_libra_command_with_env(
                args,
                root,
                &[("LIBRA_TEST_BRANCH_LATE_POLICY", policy)],
            );
            assert!(
                !result.status.success(),
                "{args:?} replaced a {description} target"
            );
            assert!(
                String::from_utf8_lossy(&result.stderr).contains(description),
                "{result:?}"
            );
            assert_eq!(state(), before);
            assert_eq!(
                run(root, &["metadata", "get", policy, "--branch", "target"]),
                b"true\n"
            );
        }
    }

    #[test]
    fn redb_forced_copy_rechecks_late_policy_1257() {
        check_replacement(&["branch", "-C", "main", "target"]);
    }

    #[test]
    fn redb_forced_rename_rechecks_late_policy_1257() {
        check_replacement(&["branch", "-M", "main", "target"]);
    }

    #[test]
    fn redb_switch_reset_rechecks_late_policy_1257() {
        check_replacement(&["switch", "-C", "target", "main"]);
    }

    #[test]
    fn redb_rename_moves_source_policy_1257() {
        let repo = create_committed_repo_via_cli();
        let root = repo.path();
        let tip = branch_tip(root, "main");
        run(
            root,
            &["metadata", "set", "protect", "true", "--branch", "main"],
        );
        run(
            root,
            &["metadata", "set", "owner", "source", "--branch", "main"],
        );
        run(root, &["config", "branch.main.marker", "value"]);
        run(root, &["branch", "-M", "main", "renamed"]);
        assert_eq!(
            run(root, &["symbolic-ref", "HEAD"]),
            b"refs/heads/renamed\n"
        );
        assert_eq!(branch_tip(root, "renamed"), tip);
        assert_eq!(
            run(root, &["metadata", "get", "protect", "--branch", "renamed"]),
            b"true\n"
        );
        assert_eq!(
            run(root, &["metadata", "get", "owner", "--branch", "renamed"]),
            b"source\n"
        );
        assert_eq!(
            run(root, &["config", "get", "branch.renamed.marker"]),
            b"value\n"
        );
        assert!(
            !run_libra_command(&["rev-parse", "--verify", "refs/heads/main"], root)
                .status
                .success()
        );
    }
}
