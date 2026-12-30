//! Integration tests for `show-ref` command.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, io::Write, process::Command};

use libra::internal::{branch::Branch, config::ConfigKv};
#[cfg(feature = "storage-sqlite")]
use libra::internal::{db::get_db_conn_instance, model::reference};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ActiveModelTrait, Set};
use serial_test::serial;
use tempfile::tempdir;

use super::*;

/// Create a repo, add a file and commit with the given message.
async fn setup_repo_with_commit(temp: &tempfile::TempDir) -> ChangeDirGuard {
    test::setup_with_new_libra_in(temp.path()).await;
    let guard = ChangeDirGuard::new(temp.path());

    let mut f = fs::File::create("a.txt").unwrap();
    writeln!(f, "hello").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["a.txt".into()],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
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
        message: Some("initial".into()),
        ..Default::default()
    })
    .await;

    guard
}

/// show-ref on an "empty" repo (initialized but no user commits) should list the AI branch.
#[tokio::test]
#[serial(env, cwd)]
async fn test_show_ref_empty_repo() {
    let temp = tempdir().unwrap();
    test::setup_with_new_libra_in(temp.path()).await;

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .output()
        .expect("failed to execute `libra show-ref`");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("refs/heads/libra/intent"),
        "expected NO refs/heads/libra/intent in output, got: {stdout}"
    );
    // If no refs exist, show-ref might return non-zero exit code, so we don't assert success here for empty repo
}

/// show-ref should list refs/heads/<branch> after a commit.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_lists_branch() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let head_commit = Head::current_commit().await.unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--heads")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("refs/heads/main"),
        "expected refs/heads/main in output, got: {stdout}"
    );
    assert!(
        {
            let needle = head_commit.to_string();
            stdout.contains(&needle)
        },
        "expected commit hash in output, got: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_json_lists_refs() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = run_libra_command(&["show-ref", "--json", "--head", "--heads"], temp.path());
    assert_cli_success(&output, "show-ref --json should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show-ref");
    assert_eq!(json["data"]["hash_only"], false);
    let entries = json["data"]["entries"]
        .as_array()
        .expect("entries should be an array");
    assert!(
        entries.iter().any(|entry| entry["refname"] == "HEAD"),
        "expected HEAD entry in JSON output"
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry["refname"] == "refs/heads/main"),
        "expected branch entry in JSON output"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_verify_exact_ref_outputs_matching_ref() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let head_hash = Head::current_commit().await.unwrap().to_string();

    let output = run_libra_command(&["show-ref", "--verify", "refs/heads/main"], temp.path());
    assert_cli_success(&output, "show-ref --verify refs/heads/main");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("{head_hash} refs/heads/main")),
        "verify should print the exact ref entry: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_verify_head_accepts_head_refname() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let head_hash = Head::current_commit().await.unwrap().to_string();

    let output = run_libra_command(&["show-ref", "--verify", "HEAD"], temp.path());
    assert_cli_success(&output, "show-ref --verify HEAD");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("{head_hash} HEAD")),
        "verify should print the HEAD entry: {stdout}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_verify_short_name_is_not_exact_ref() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = run_libra_command(&["show-ref", "--verify", "main"], temp.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 128);
    assert!(
        stderr.contains("'main' - not a valid ref"),
        "verify should reject non-exact refnames: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_exists_success_is_silent_in_human_mode() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = run_libra_command(&["show-ref", "--exists", "refs/heads/main"], temp.path());
    assert_cli_success(&output, "show-ref --exists refs/heads/main");
    assert!(
        output.stdout.is_empty(),
        "exists should not print success output"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_exists_missing_ref_uses_git_exit_code_two() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = run_libra_command(&["show-ref", "--exists", "refs/heads/missing"], temp.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 2);
    assert!(
        stderr.contains("reference does not exist: refs/heads/missing"),
        "exists should report missing ref: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_exists_json_reports_checked_ref() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = run_libra_command(
        &["--json", "show-ref", "--exists", "refs/heads/main"],
        temp.path(),
    );
    assert_cli_success(&output, "show-ref --exists --json");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "show-ref");
    assert_eq!(json["data"]["exists"], true);
    assert_eq!(json["data"]["refname"], "refs/heads/main");
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_lists_remote_tracking_refs() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let head_hash = Head::current_commit().await.unwrap().to_string();
    ConfigKv::set("remote.origin.url", "https://example.com/repo.git", false)
        .await
        .unwrap();
    Branch::update_branch("refs/remotes/origin/main", &head_hash, Some("origin"))
        .await
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("refs/remotes/origin/main"),
        "expected remote-tracking ref in output, got: {stdout}"
    );
    assert!(
        stdout.contains(&head_hash),
        "expected remote-tracking commit hash in output, got: {stdout}"
    );

    // Git parity: `--heads` restricts output strictly to `refs/heads/*`.
    let heads_only = run_libra_command(&["show-ref", "--heads"], temp.path());
    assert_cli_success(&heads_only, "show-ref --heads should succeed");
    let heads_stdout = String::from_utf8_lossy(&heads_only.stdout);
    assert!(
        heads_stdout.contains("refs/heads/main"),
        "expected local branch in --heads output, got: {heads_stdout}"
    );
    assert!(
        !heads_stdout.contains("refs/remotes/"),
        "--heads must not include remote-tracking refs, got: {heads_stdout}"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_json_lists_remote_tracking_refs() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let head_hash = Head::current_commit().await.unwrap().to_string();
    ConfigKv::set("remote.origin.url", "https://example.com/repo.git", false)
        .await
        .unwrap();
    Branch::update_branch("refs/remotes/origin/main", &head_hash, Some("origin"))
        .await
        .unwrap();

    let output = run_libra_command(&["show-ref", "--json"], temp.path());
    assert_cli_success(&output, "show-ref --json should succeed");

    let json = parse_json_stdout(&output);
    let entries = json["data"]["entries"]
        .as_array()
        .expect("entries should be an array");
    assert!(
        entries.iter().any(|entry| {
            entry["refname"] == "refs/remotes/origin/main" && entry["hash"] == head_hash
        }),
        "expected remote-tracking entry in JSON output: {json}",
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_surfaces_corrupt_branch_storage() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let db = get_db_conn_instance().await;
    reference::ActiveModel {
        name: Set(Some("broken".to_string())),
        kind: Set(reference::ConfigKind::Branch),
        commit: Set(Some("not-a-valid-hash".to_string())),
        remote: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--heads")
        .output()
        .unwrap();

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("stored branch reference 'broken' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

/// show-ref --tags should list tags after creating one.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_lists_tag() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    // Create a lightweight tag via the internal API (same pattern as tag_test.rs)
    libra::internal::tag::create("v1.0", None, false, false)
        .await
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--tags")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("refs/tags/v1.0"),
        "expected refs/tags/v1.0 in output, got: {stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_surfaces_corrupt_tag_storage() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;
    let db = get_db_conn_instance().await;
    reference::ActiveModel {
        name: Set(Some("refs/tags/broken".to_string())),
        kind: Set(reference::ConfigKind::Tag),
        commit: Set(Some("not-a-valid-hash".to_string())),
        remote: Set(None),
        ..Default::default()
    }
    .insert(&db)
    .await
    .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--tags")
        .output()
        .unwrap();

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        stderr.contains("failed to list tags"),
        "unexpected stderr: {stderr}"
    );
}

/// show-ref --head should include HEAD.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_includes_head() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let head_commit = Head::current_commit().await.unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--head")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    // First line should be HEAD
    let first_line = stdout.lines().next().unwrap_or("");
    assert!(
        first_line.contains("HEAD"),
        "expected HEAD in first line, got: {first_line}"
    );
    assert!(
        {
            let needle = head_commit.to_string();
            first_line.contains(&needle)
        },
        "expected commit hash in HEAD line, got: {first_line}"
    );
}

/// show-ref --hash should output only hashes (no ref names).
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_hash_only() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let head_commit = Head::current_commit().await.unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--hash")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        {
            let needle = head_commit.to_string();
            stdout.contains(&needle)
        },
        "expected hash {}, got: {stdout}",
        head_commit
    );
    assert!(
        !stdout.contains("refs/"),
        "hash-only mode should not contain ref names"
    );
}

/// show-ref with a non-matching pattern should error.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_pattern_no_match() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("nonexistent-xyz")
        .output()
        .unwrap();

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("no matching refs found"),
        "expected error for non-matching pattern, got stderr: {stderr}"
    );
}

/// show-ref with a matching pattern should filter results.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_pattern_match() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    // Create a second branch to verify filtering
    let head_hash = Head::current_commit().await.unwrap().to_string();
    Branch::update_branch("feature", &head_hash, None)
        .await
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--heads")
        .arg("main")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("refs/heads/main"),
        "pattern should match main"
    );
    assert!(
        !stdout.contains("refs/heads/feature"),
        "pattern should NOT match feature"
    );
}

/// show-ref default (no flags) should show both branches and tags.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_default_shows_both() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    libra::internal::tag::create("v2.0", None, false, false)
        .await
        .unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("refs/heads/"),
        "default should show branches"
    );
    assert!(stdout.contains("refs/tags/"), "default should show tags");
}

/// show-ref --head with a non-HEAD pattern should still include HEAD.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_show_ref_head_exempt_from_pattern_filter() {
    let temp = tempdir().unwrap();
    let _guard = setup_repo_with_commit(&temp).await;

    let output = Command::new(env!("CARGO_BIN_EXE_libra"))
        .env("HOME", crate::command::test_home_dir(temp.path()))
        .current_dir(temp.path())
        .arg("show-ref")
        .arg("--head")
        .arg("main")
        .output()
        .unwrap();

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("HEAD"),
        "HEAD should appear even when pattern is 'master': {stdout}"
    );
    assert!(
        stdout.contains("refs/heads/main"),
        "main should also match: {stdout}"
    );
}

#[test]
fn test_show_ref_help_lists_examples_banner() {
    let repo = tempdir().expect("tempdir for show-ref --help");
    let output = run_libra_command(&["show-ref", "--help"], repo.path());
    assert!(
        output.status.success(),
        "show-ref --help should succeed, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("EXAMPLES:"),
        "show-ref --help should include EXAMPLES banner, stdout: {stdout}"
    );
    for invocation in [
        "List all local refs with their object hashes",
        "libra show-ref --heads",
        "libra show-ref --tags",
        "libra show-ref --head",
        "libra show-ref -s",
        "libra show-ref -d",
        "libra show-ref main",
        "libra show-ref --json",
    ] {
        assert!(
            stdout.contains(invocation),
            "show-ref --help should include `{invocation}`, stdout: {stdout}"
        );
    }
}

// issues/541 URM-03: a corrupt cached remote HEAD is a contextual error, not a panic.
#[cfg(feature = "storage-sqlite")]
#[test]
fn urm03_corrupt_remote_head_error() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let repo = tempdir().unwrap();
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

    let run_sql = |sql: &str| {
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
                sql.to_string(),
            ))
            .await
            .expect("sql");
            db.close().await.ok();
        });
    };
    run_sql(&format!(
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('main', 'Branch', '{oid}', 'origin')"
    ));
    run_sql(
        "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES ('main', 'Head', NULL, 'origin')",
    );

    let normal = run_libra_command_with_env(&["show-ref"], p, &env);
    assert_cli_success(&normal, "normal symbolic remote HEAD");
    assert!(String::from_utf8_lossy(&normal.stdout).contains("refs/remotes/origin/HEAD"));

    run_sql(
        "UPDATE reference SET `name` = NULL, `commit` = 'not-an-oid' WHERE `kind` = 'Head' AND `remote` = 'origin'",
    );
    let corrupt = run_libra_command_with_env(&["show-ref"], p, &env);
    assert!(!corrupt.status.success(), "corrupt remote HEAD must fail");
    let stderr = String::from_utf8_lossy(&corrupt.stderr);
    assert!(!stderr.contains("panicked"), "{stderr}");
    assert!(stderr.contains("remote HEAD"), "{stderr}");

    run_sql("DELETE FROM reference WHERE `kind` = 'Head' AND `remote` = 'origin'");
    let missing = run_libra_command_with_env(&["show-ref"], p, &env);
    assert_cli_success(&missing, "missing remote HEAD");
    assert!(!String::from_utf8_lossy(&missing.stdout).contains("refs/remotes/origin/HEAD"));
}

fn setup_issue1047_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir for issue1047");
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init", "--vault=false"], p), "init");
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Issue 1047 Tester"], p),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "issue1047@example.com"], p),
        "config user.email",
    );
    fs::write(p.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial"], p),
        "commit",
    );
    repo
}

fn show_ref_stdout_refnames(output: &std::process::Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            line.split_once(' ')
                .map(|(_, refname)| refname.to_string())
                .unwrap_or_else(|| panic!("expected '<hash> <refname>' line, got: {line}"))
        })
        .collect()
}

#[test]
fn show_ref_issue1047_branches_byte_order() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");
    assert_cli_success(&run_libra_command(&["branch", "alpha"], p), "branch alpha");

    let output = run_libra_command(&["show-ref", "--branches"], p);
    assert_cli_success(&output, "show-ref --branches");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec![
            "refs/heads/B",
            "refs/heads/alpha",
            "refs/heads/main",
            "refs/heads/side",
        ]
    );
}

#[test]
fn show_ref_issue1047_tags_byte_order() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["tag", "z-tag"], p), "tag z-tag");
    assert_cli_success(&run_libra_command(&["tag", "B-tag"], p), "tag B-tag");
    assert_cli_success(&run_libra_command(&["tag", "a-tag"], p), "tag a-tag");

    let output = run_libra_command(&["show-ref", "--tags"], p);
    assert_cli_success(&output, "show-ref --tags");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec!["refs/tags/B-tag", "refs/tags/a-tag", "refs/tags/z-tag"]
    );
}

#[test]
fn show_ref_issue1047_peeled_before_sibling() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["tag", "v1.0-rc"], p), "tag v1.0-rc");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1.0", "-m", "annotated v1.0"], p),
        "tag -a v1.0",
    );

    let output = run_libra_command(&["show-ref", "--tags", "-d"], p);
    assert_cli_success(&output, "show-ref --tags -d");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec!["refs/tags/v1.0", "refs/tags/v1.0^{}", "refs/tags/v1.0-rc",]
    );
}

#[test]
fn show_ref_issue1047_head_first() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "A"], p), "branch A");
    assert_cli_success(&run_libra_command(&["tag", "A-tag"], p), "tag A-tag");

    let output = run_libra_command(&["show-ref", "--head"], p);
    assert_cli_success(&output, "show-ref --head");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec!["HEAD", "refs/heads/A", "refs/heads/main", "refs/tags/A-tag",]
    );
}

#[test]
fn show_ref_issue1047_verify_keeps_argv_order() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");

    let output = run_libra_command(
        &[
            "show-ref",
            "--verify",
            "refs/heads/side",
            "refs/heads/main",
            "refs/heads/B",
        ],
        p,
    );
    assert_cli_success(&output, "show-ref --verify argv order");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec!["refs/heads/side", "refs/heads/main", "refs/heads/B"]
    );
}

#[test]
fn show_ref_issue1047_empty_still_errors() {
    let repo = setup_issue1047_repo();
    let p = repo.path();

    let output = run_libra_command(&["show-ref", "--tags"], p);
    assert!(
        !output.status.success(),
        "show-ref --tags with no tags must fail"
    );
    assert!(
        output.stdout.is_empty(),
        "empty show-ref error must not print stdout"
    );
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("no matching refs found"),
        "expected no matching refs error, got: {stderr}"
    );
}

#[test]
fn show_ref_issue1047_structured_order() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "B"], p), "branch B");
    assert_cli_success(&run_libra_command(&["tag", "v1.0-rc"], p), "tag v1.0-rc");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1.0", "-m", "annotated v1.0"], p),
        "tag -a v1.0",
    );

    let json_output = run_libra_command(&["--json", "show-ref", "--branches"], p);
    assert_cli_success(&json_output, "--json show-ref --branches");
    let json = parse_json_stdout(&json_output);
    let branch_names: Vec<&str> = json["data"]["entries"]
        .as_array()
        .expect("json entries array")
        .iter()
        .map(|entry| entry["refname"].as_str().expect("refname str"))
        .collect();
    assert_eq!(branch_names, vec!["refs/heads/B", "refs/heads/main"]);

    let machine_output = run_libra_command(&["--machine", "show-ref", "--tags", "-d"], p);
    assert_cli_success(&machine_output, "--machine show-ref --tags -d");
    let machine_stdout = String::from_utf8_lossy(&machine_output.stdout);
    let machine_lines: Vec<&str> = machine_stdout.lines().collect();
    assert_eq!(machine_lines.len(), 1, "machine output must be single line");
    let machine_json: serde_json::Value =
        serde_json::from_str(machine_lines[0]).expect("valid machine JSON");
    let tag_names: Vec<&str> = machine_json["data"]["entries"]
        .as_array()
        .expect("machine entries array")
        .iter()
        .map(|entry| entry["refname"].as_str().expect("refname str"))
        .collect();
    assert_eq!(
        tag_names,
        vec!["refs/tags/v1.0", "refs/tags/v1.0^{}", "refs/tags/v1.0-rc",]
    );
}

#[test]
fn show_ref_issue1047_verify_deref_annotated() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    let head_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );

    let output = run_libra_command(&["show-ref", "--verify", "-d", "refs/tags/A"], p);
    assert_cli_success(&output, "show-ref --verify -d refs/tags/A");
    let lines: Vec<(String, String)> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            let (hash, refname) = line.split_once(' ').expect("hash and refname");
            (hash.to_string(), refname.to_string())
        })
        .collect();
    assert_eq!(lines.len(), 2, "expected tag and peeled lines: {lines:?}");
    assert_eq!(lines[0].1, "refs/tags/A");
    assert_ne!(
        lines[0].0, head_oid,
        "tag object hash should differ from commit"
    );
    assert_eq!(lines[1].0, head_oid);
    assert_eq!(lines[1].1, "refs/tags/A^{}");
}

#[test]
fn show_ref_issue1047_verify_deref_lightweight() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["tag", "L"], p), "tag L");

    let output = run_libra_command(&["show-ref", "--verify", "-d", "refs/tags/L"], p);
    assert_cli_success(&output, "show-ref --verify -d refs/tags/L");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(refnames, vec!["refs/tags/L"]);
}

#[test]
fn show_ref_issue1047_verify_without_deref() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );

    let output = run_libra_command(&["show-ref", "--verify", "refs/tags/A"], p);
    assert_cli_success(&output, "show-ref --verify refs/tags/A");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(refnames, vec!["refs/tags/A"]);
}

#[test]
fn show_ref_issue1047_verify_deref_keeps_order() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "Z", "-m", "annotated Z"], p),
        "tag -a Z",
    );

    let output = run_libra_command(
        &["show-ref", "--verify", "-d", "refs/tags/Z", "refs/tags/A"],
        p,
    );
    assert_cli_success(&output, "show-ref --verify -d keeps argv order");
    let refnames = show_ref_stdout_refnames(&output);
    assert_eq!(
        refnames,
        vec![
            "refs/tags/Z",
            "refs/tags/Z^{}",
            "refs/tags/A",
            "refs/tags/A^{}",
        ]
    );
}

#[test]
fn show_ref_issue1047_verify_deref_json_peeled() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );

    let output = run_libra_command(&["--json", "show-ref", "--verify", "-d", "refs/tags/A"], p);
    assert_cli_success(&output, "--json show-ref --verify -d refs/tags/A");
    let json = parse_json_stdout(&output);
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["refname"], "refs/tags/A");
    assert_eq!(entries[1]["refname"], "refs/tags/A^{}");
}

#[test]
fn show_ref_issue1047_verify_deref_machine_peeled() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );

    let output = run_libra_command(
        &["--machine", "show-ref", "--verify", "-d", "refs/tags/A"],
        p,
    );
    assert_cli_success(&output, "--machine show-ref --verify -d refs/tags/A");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1);
    let json: serde_json::Value = serde_json::from_str(lines[0]).expect("valid machine json");
    let entries = json["data"]["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["refname"], "refs/tags/A");
    assert_eq!(entries[1]["refname"], "refs/tags/A^{}");
}

#[test]
fn show_ref_issue1047_verify_deref_all_invalid() {
    let repo = setup_issue1047_repo();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "A", "-m", "annotated A"], p),
        "tag -a A",
    );

    let output = run_libra_command(&["show-ref", "--verify", "-d", "A", "C"], p);
    assert_eq!(
        output.status.code(),
        Some(128),
        "invalid verify refs must exit 128, stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        output.stdout.is_empty(),
        "invalid verify refs must produce empty stdout, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
}

// issues/541 URM-01: remote HEAD SELECT failure fails closed (never degrades to None or panics).
#[cfg(feature = "storage-sqlite")]
#[test]
fn urm01_remote_head_select_failure() {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let repo = tempdir().expect("tempdir");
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
    let (refs_before, reflogs_before) = rt.block_on(async {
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
        let refs: i64 = db
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM reference_backing".to_string(),
            ))
            .await
            .expect("count refs")
            .expect("row")
            .try_get_by_index(0)
            .expect("i64");
        let logs: i64 = db
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM reflog".to_string(),
            ))
            .await
            .expect("count reflog")
            .expect("row")
            .try_get_by_index(0)
            .expect("i64");
        db.close().await.ok();
        (refs, logs)
    });

    let out = run_libra_command_with_env(&["show-ref"], p, &env);
    assert!(
        !out.status.success(),
        "show-ref must fail on remote HEAD SELECT error; stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stderr.contains("panicked"), "must not panic: {stderr}");
    assert!(
        stderr.contains("remote HEAD"),
        "expected remote HEAD diagnostic: {stderr}"
    );

    let (refs_after, reflogs_after) = rt.block_on(async {
        let mut opts = sea_orm::ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let db = Database::connect(opts).await.expect("connect");
        let refs: i64 = db
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM reference_backing".to_string(),
            ))
            .await
            .expect("count refs")
            .expect("row")
            .try_get_by_index(0)
            .expect("i64");
        let logs: i64 = db
            .query_one_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                "SELECT COUNT(*) FROM reflog".to_string(),
            ))
            .await
            .expect("count reflog")
            .expect("row")
            .try_get_by_index(0)
            .expect("i64");
        db.close().await.ok();
        (refs, logs)
    });
    assert_eq!(refs_after, refs_before, "refs unchanged");
    assert_eq!(reflogs_after, reflogs_before, "reflog unchanged");
}

#[test]
fn show_ref_scoped_symbolic_refs_and_cross_namespace_resolution() {
    let origin = setup_issue1047_repo();
    let op = origin.path();
    fs::write(op.join("remote.txt"), "remote\n").expect("write remote.txt");
    assert_cli_success(&run_libra_command(&["add", "remote.txt"], op), "add remote");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "remote commit", "--no-verify"], op),
        "commit remote",
    );
    let remote_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], op).stdout)
        .trim()
        .to_string();

    let repo = setup_issue1047_repo();
    let p = repo.path();
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], p).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", op.to_str().unwrap()], p),
        "remote add origin",
    );
    assert_cli_success(&run_libra_command(&["fetch", "origin"], p), "fetch origin");
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "annotated v1"], p),
        "tag -a v1",
    );
    let tag_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "refs/tags/v1"], p).stdout)
            .trim()
            .to_string();

    // Chained, cross-namespace, dangling, cyclic, tag, and remote symrefs.
    for (name, target) in [
        ("refs/heads/b", "refs/heads/main"),
        ("refs/heads/a", "refs/heads/b"),
        ("refs/heads/to-remote", "refs/remotes/origin/main"),
        ("refs/heads/dangling", "refs/heads/missing"),
        ("refs/heads/cyc1", "refs/heads/cyc2"),
        ("refs/heads/cyc2", "refs/heads/cyc1"),
        ("refs/tags/tlink", "refs/tags/v1"),
        ("refs/remotes/origin/rlink", "refs/remotes/origin/main"),
    ] {
        assert_cli_success(
            &run_libra_command(&["symbolic-ref", name, target], p),
            &format!("symbolic-ref {name} -> {target}"),
        );
    }

    // `show-ref --heads` includes chained & cross-namespace branch symrefs,
    // omits dangling/cyclic symrefs, and NEVER outputs `refs/remotes/*`.
    let heads = run_libra_command(&["show-ref", "--heads"], p);
    assert_cli_success(&heads, "show-ref --heads");
    let heads_lines: Vec<String> = String::from_utf8_lossy(&heads.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        heads_lines,
        vec![
            format!("{main_oid} refs/heads/a"),
            format!("{main_oid} refs/heads/b"),
            format!("{main_oid} refs/heads/main"),
            format!("{remote_oid} refs/heads/to-remote"),
        ]
    );

    // `show-ref --tags` includes tag symrefs.
    let tags = run_libra_command(&["show-ref", "--tags"], p);
    assert_cli_success(&tags, "show-ref --tags");
    assert_eq!(
        show_ref_stdout_refnames(&tags),
        vec!["refs/tags/tlink", "refs/tags/v1"]
    );

    // `show-ref --tags -d` also dereferences symbolic refs targeting annotated tags.
    let tags_d = run_libra_command(&["show-ref", "--tags", "-d"], p);
    assert_cli_success(&tags_d, "show-ref --tags -d");
    let tags_d_lines: Vec<String> = String::from_utf8_lossy(&tags_d.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        tags_d_lines,
        vec![
            format!("{tag_oid} refs/tags/tlink"),
            format!("{main_oid} refs/tags/tlink^{{}}"),
            format!("{tag_oid} refs/tags/v1"),
            format!("{main_oid} refs/tags/v1^{{}}"),
        ]
    );

    // Unscoped `show-ref` includes all resolved refs across namespaces and omits dangling/cyclic.
    let all = run_libra_command(&["show-ref"], p);
    assert_cli_success(&all, "show-ref");
    assert_eq!(
        show_ref_stdout_refnames(&all),
        vec![
            "refs/heads/a",
            "refs/heads/b",
            "refs/heads/main",
            "refs/heads/to-remote",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
            "refs/remotes/origin/rlink",
            "refs/tags/tlink",
            "refs/tags/v1",
        ]
    );
}
