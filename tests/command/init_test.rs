//! Integration tests for the `init` command core behavior.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{
    fs,
    path::Path,
    process::{Command, Output},
    sync::Arc,
};

use libra::storage::{
    config_store::ConfigStore,
    runtime::{open_repo_config_store_read_only, open_repo_config_store_read_write},
};
use pgp::composed::{Deserializable, SignedPublicKey};
use serial_test::serial;
use tempfile::tempdir;

use super::{assert_cli_success, repo_storage_db_path, run_libra_command};

#[path = "init_home_test.rs"]
mod home;

async fn open_repo_conn(repo: &std::path::Path, bare: bool) -> Arc<dyn ConfigStore> {
    let storage_dir = if bare {
        repo.to_path_buf()
    } else {
        repo.join(".libra")
    };
    open_repo_config_store_read_only(&storage_dir)
        .await
        .expect("failed to open repository config store")
}

async fn config_value(store: &Arc<dyn ConfigStore>, key: &str) -> Option<String> {
    store
        .get(key)
        .await
        .expect("failed to query config_kv")
        .map(|entry| entry.value)
}

fn public_key_user_ids(public_key: &str) -> Vec<String> {
    let (signed_key, _headers) =
        SignedPublicKey::from_string(public_key).expect("failed to parse armored public key");
    signed_key
        .details
        .users
        .into_iter()
        .map(|user| {
            user.id
                .as_str()
                .expect("public key user id should be valid UTF-8")
                .to_string()
        })
        .collect()
}

fn run_libra_command_with_home_and_env(
    args: &[&str],
    cwd: &Path,
    home: &Path,
    envs: &[(&str, &str)],
) -> Output {
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated config directory");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");

    for (key, value) in envs {
        command.env(key, value);
    }
    // Re-assert the private home after the dynamic keys so no caller can
    // leak the ambient HOME into the isolated launcher.
    command.env("HOME", home).env("USERPROFILE", home);

    command
        .output()
        .expect("failed to execute libra command with extra env")
}

fn run_libra_command_with_env(args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Output {
    run_libra_command_with_home_and_env(args, cwd, &cwd.join(".libra-test-home"), envs)
}

#[tokio::test]
async fn init_vault_false_writes_seed_keys_and_human_summary() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&output, "init --vault false");
    assert!(
        !repo.join(".libraignore").exists(),
        "WT-03: non-bare init must not create a default .libraignore"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stdout.contains("Initialized empty Libra repository in"),
        "expected past-tense success summary, got: {stdout}"
    );
    assert!(
        stderr.contains("Creating repository layout ..."),
        "expected human progress on stderr, got: {stderr}"
    );
    assert!(
        stderr.contains("Initializing database ..."),
        "expected database progress on stderr, got: {stderr}"
    );

    let conn = open_repo_conn(&repo, false).await;
    assert_eq!(
        config_value(&conn, "core.repositoryformatversion")
            .await
            .as_deref(),
        Some("0")
    );
    assert_eq!(
        config_value(&conn, "core.filemode").await.as_deref(),
        Some(if cfg!(windows) { "false" } else { "true" })
    );
    assert_eq!(
        config_value(&conn, "core.bare").await.as_deref(),
        Some("false")
    );
    assert_eq!(
        config_value(&conn, "core.logallrefupdates")
            .await
            .as_deref(),
        Some("true")
    );
    assert_eq!(
        config_value(&conn, "core.objectformat").await.as_deref(),
        Some("sha1")
    );
    assert_eq!(
        config_value(&conn, "core.initrefformat").await.as_deref(),
        Some("strict")
    );
    assert_eq!(
        config_value(&conn, "vault.signing").await.as_deref(),
        Some("false")
    );

    let repo_id = config_value(&conn, "libra.repoid")
        .await
        .expect("libra.repoid should exist");
    uuid::Uuid::parse_str(&repo_id).expect("libra.repoid should be a valid UUID");

    let legacy_rows = conn
        .list_legacy_entries()
        .await
        .expect("failed to inspect legacy config table");
    assert!(
        legacy_rows.is_empty(),
        "init should not seed the legacy config table"
    );
}

#[test]
fn init_leaves_status_clean_without_default_libraignore() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&output, "init --vault false");

    assert!(
        !repo.join(".libraignore").exists(),
        "WT-03: init must not create a default .libraignore"
    );
    let status = run_libra_command(&["status", "--porcelain"], &repo);
    assert_cli_success(&status, "status --porcelain");
    assert!(
        status.stdout.is_empty(),
        "WT-03: a fresh repository must be clean, got: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn init_preserves_existing_root_libraignore() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join(".libraignore"), "custom-cache/\n").unwrap();

    let output = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&output, "init --vault false");

    let content = fs::read_to_string(repo.join(".libraignore")).unwrap();
    assert_eq!(
        content, "custom-cache/\n",
        "init must not overwrite a user-provided .libraignore"
    );
}

#[test]
fn init_bare_does_not_create_root_libraignore() {
    let temp = tempdir().unwrap();
    let bare_repo = temp.path().join("repo.git");

    let output = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            bare_repo.to_str().unwrap(),
        ],
        temp.path(),
    );
    assert_cli_success(&output, "bare init");

    assert!(
        !bare_repo.join(".libraignore").exists(),
        "bare init should not create a worktree .libraignore"
    );
}

#[tokio::test]
async fn init_vault_true_records_signing_state_and_uses_global_identity_fallback() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let set_name = run_libra_command(&["config", "--global", "user.name", "Global Name"], &repo);
    assert_cli_success(&set_name, "set global user.name");
    let set_email = run_libra_command(
        &["config", "--global", "user.email", "global@example.com"],
        &repo,
    );
    assert_cli_success(&set_email, "set global user.email");

    let output = run_libra_command(&["init"], &repo);
    assert_cli_success(&output, "init with global identity fallback");

    let conn = open_repo_conn(&repo, false).await;
    assert_eq!(
        config_value(&conn, "vault.signing").await.as_deref(),
        None,
        "CS-02: fresh `libra init` must leave `vault.signing` unset"
    );

    let pubkey = config_value(&conn, "vault.gpg.pubkey")
        .await
        .expect("vault.gpg.pubkey should exist after init");
    let user_ids = public_key_user_ids(&pubkey);
    assert!(
        user_ids
            .iter()
            .any(|user_id| user_id == "Global Name <global@example.com>"),
        "expected PGP public key to use global identity, got user IDs: {user_ids:?}"
    );
}

#[test]
fn init_does_not_enable_vault_signing() {
    // AC1 & AC3: plain `libra init` leaves `vault.signing` unset and reports `signing: disabled`.
    let human_tmp = tempdir().expect("tempdir for human init");
    let human_repo = human_tmp.path().join("repo");
    fs::create_dir_all(&human_repo).expect("create human repo dir");

    let human_out = run_libra_command(&["init"], &human_repo);
    assert_cli_success(&human_out, "libra init");
    let human_stdout = String::from_utf8_lossy(&human_out.stdout);
    assert!(
        human_stdout
            .lines()
            .any(|line| line.trim() == "signing: disabled"),
        "AC3: expected `signing: disabled` in human init output, got:\n{human_stdout}"
    );
    assert!(
        !human_stdout.contains("signing: enabled"),
        "AC3: init output must not claim signing is enabled:\n{human_stdout}"
    );

    let cfg_list = run_libra_command(&["config", "--list"], &human_repo);
    assert_cli_success(&cfg_list, "config --list after init");
    let cfg_stdout = String::from_utf8_lossy(&cfg_list.stdout);
    assert!(
        !cfg_stdout
            .lines()
            .any(|line| line.starts_with("vault.signing=")),
        "AC1: `vault.signing` must not be set after `libra init`, got:\n{cfg_stdout}"
    );
    // Confirm the vault PGP key itself was still generated (signing is off by policy, not missing key).
    let pubkey_out = run_libra_command(&["config", "get", "vault.gpg.pubkey"], &human_repo);
    assert_cli_success(
        &pubkey_out,
        "vault.gpg.pubkey should be generated by default init",
    );

    // AC2: `libra init --json` reports `data.vault_signing == false`.
    let json_tmp = tempdir().expect("tempdir for json init");
    let json_repo = json_tmp.path().join("repo");
    fs::create_dir_all(&json_repo).expect("create json repo dir");

    let json_out = run_libra_command(&["--json", "init"], &json_repo);
    assert_cli_success(&json_out, "libra --json init");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse init --json output");
    assert_eq!(
        parsed["data"]["vault_signing"],
        serde_json::json!(false),
        "AC2: init --json must report vault_signing=false, got: {parsed}"
    );
}

#[tokio::test]
async fn init_vault_true_uses_env_identity_fallback_when_config_is_missing() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command_with_env(
        &["init"],
        &repo,
        &[
            ("GIT_COMMITTER_NAME", "Env Committer"),
            ("EMAIL", "env@example.com"),
        ],
    );
    assert_cli_success(&output, "init with env identity fallback");

    let conn = open_repo_conn(&repo, false).await;
    let pubkey = config_value(&conn, "vault.gpg.pubkey")
        .await
        .expect("vault.gpg.pubkey should exist after init");
    let user_ids = public_key_user_ids(&pubkey);
    assert!(
        user_ids
            .iter()
            .any(|user_id| user_id == "Env Committer <env@example.com>"),
        "expected PGP public key to use env fallback identity, got user IDs: {user_ids:?}"
    );
}

#[tokio::test]
async fn init_target_repo_does_not_inherit_local_identity_from_current_repo() {
    let temp = tempdir().unwrap();
    let repo_a = temp.path().join("repo-a");
    let repo_b = temp.path().join("repo-b");
    fs::create_dir_all(&repo_a).unwrap();

    let init_a = run_libra_command(&["init", "--vault", "false"], &repo_a);
    assert_cli_success(&init_a, "init repo-a");

    let set_name = run_libra_command(&["config", "user.name", "Repo A Name"], &repo_a);
    assert_cli_success(&set_name, "set repo-a local user.name");
    let set_email = run_libra_command(&["config", "user.email", "repo-a@example.com"], &repo_a);
    assert_cli_success(&set_email, "set repo-a local user.email");

    let init_b = run_libra_command_with_env(
        &["init", "../repo-b"],
        &repo_a,
        &[
            ("GIT_COMMITTER_NAME", "Repo B Env"),
            ("EMAIL", "repo-b@example.com"),
        ],
    );
    assert_cli_success(&init_b, "init repo-b from inside repo-a");

    let conn_b = open_repo_conn(&repo_b, false).await;
    let pubkey_b = config_value(&conn_b, "vault.gpg.pubkey")
        .await
        .expect("vault.gpg.pubkey should exist in repo-b");
    let user_ids = public_key_user_ids(&pubkey_b);
    assert!(
        user_ids
            .iter()
            .any(|user_id| user_id == "Repo B Env <repo-b@example.com>"),
        "repo-b should use env/global/default fallback for its own target, got user IDs: {user_ids:?}"
    );
    assert!(
        user_ids
            .iter()
            .all(|user_id| user_id != "Repo A Name <repo-a@example.com>"),
        "repo-b should not inherit repo-a local identity, got user IDs: {user_ids:?}"
    );
}

fn snapshot_json_object(repo: &Path, oid: &str) -> serde_json::Value {
    let output = run_libra_command(&["cat-file", "-p", oid], repo);
    assert_cli_success(&output, "read operation snapshot object");
    serde_json::from_slice(&output.stdout).expect("operation snapshot JSON")
}

fn snapshot_oid(value: &serde_json::Value) -> String {
    serde_json::from_value::<git_internal::hash::ObjectHash>(value.clone())
        .expect("snapshot object hash")
        .to_string()
}

fn latest_snapshot(repo: &Path, bare: bool) -> serde_json::Value {
    let gitdir = if bare {
        repo.to_path_buf()
    } else {
        repo.join(".libra")
    };
    let pointer: serde_json::Value = serde_json::from_slice(
        &fs::read(gitdir.join("info/operation-pointer.json")).expect("operation pointer"),
    )
    .expect("pointer JSON");
    snapshot_json_object(
        repo,
        &snapshot_oid(&pointer["pointer"]["last_snapshot_oid"]),
    )
}

#[test]
fn bare_reinit_snapshot_excludes_repository_metadata() {
    for (format, name) in [
        ("sha1", "repo.git"),
        ("sha256", "repo.git"),
        ("sha1", ".libra"),
        ("sha256", ".libra"),
    ] {
        let temp = tempdir().expect("tempdir");
        let init = run_libra_command(
            &[
                "init",
                "--bare",
                name,
                "--object-format",
                format,
                "--vault",
                "false",
            ],
            temp.path(),
        );
        assert_cli_success(&init, "initial bare init");
        let repo = temp.path().join(name);
        let reinit = run_libra_command(&["init", "--bare", "--vault", "false"], &repo);
        assert_cli_success(&reinit, "bare reinit");
        let snapshot = latest_snapshot(&repo, true);
        let untracked =
            snapshot_json_object(&repo, &snapshot_oid(&snapshot["untracked_manifest_oid"]));
        let files = untracked["files"].as_object().expect("untracked files");
        assert!(
            files.is_empty(),
            "BARE_SNAPSHOT_METADATA: {format} has no working tree, but snapshot retained {:?}",
            files.keys().collect::<Vec<_>>()
        );
        let tree = run_libra_command(
            &[
                "cat-file",
                "-p",
                &snapshot_oid(&snapshot["working_copy_tree_oid"]),
            ],
            &repo,
        );
        assert_cli_success(&tree, "read bare working-copy tree");
        assert!(
            tree.stdout.is_empty(),
            "bare working-copy tree must be empty"
        );
        assert!(
            repo_storage_db_path(&repo).is_file(),
            "metadata must remain on disk"
        );
    }
}

#[test]
fn worktree_reinit_snapshot_keeps_visible_files() {
    for format in ["sha1", "sha256"] {
        let repo = tempdir().expect("tempdir");
        let init = run_libra_command(
            &["init", "--object-format", format, "--vault", "false"],
            repo.path(),
        );
        assert_cli_success(&init, "initial worktree init");
        fs::write(repo.path().join("visible.txt"), b"working-copy payload\n")
            .expect("visible file");
        let reinit = run_libra_command(&["init", "--vault", "false"], repo.path());
        assert_cli_success(&reinit, "worktree reinit");
        let snapshot = latest_snapshot(repo.path(), false);
        let untracked = snapshot_json_object(
            repo.path(),
            &snapshot_oid(&snapshot["untracked_manifest_oid"]),
        );
        let files = untracked["files"].as_object().expect("untracked files");
        assert_eq!(
            files.keys().map(String::as_str).collect::<Vec<_>>(),
            ["visible.txt"]
        );
        let payload = run_libra_command(
            &["cat-file", "-p", &snapshot_oid(&files["visible.txt"])],
            repo.path(),
        );
        assert_cli_success(&payload, "read captured working-copy payload");
        assert_eq!(payload.stdout, b"working-copy payload\n");
    }
}

#[test]
fn init_bare_reinit_tops_up_and_preserves_state() {
    let temp = tempdir().unwrap();

    let first = run_libra_command(
        &["init", "--bare", "repo.git", "--vault", "false"],
        temp.path(),
    );
    assert_cli_success(&first, "initial bare init");

    let bare_repo = temp.path().join("repo.git");
    let repo_id = |dir: &std::path::Path| {
        String::from_utf8_lossy(&run_libra_command(&["config", "get", "libra.repoid"], dir).stdout)
            .trim()
            .to_string()
    };
    let id_before = repo_id(&bare_repo);
    assert!(!id_before.is_empty(), "bare repo id should be set");

    // Git-style re-initialization succeeds, prints the "Reinitialized existing"
    // banner, and preserves the existing repository identity.
    let second = run_libra_command(&["init", "--bare", "--vault", "false"], &bare_repo);
    assert_cli_success(&second, "bare reinit should succeed");
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout.contains("Reinitialized existing") && stdout.contains("bare"),
        "expected bare reinit banner, got: {stdout}"
    );
    assert_eq!(
        repo_id(&bare_repo),
        id_before,
        "bare repo id preserved across reinit"
    );
}

#[test]
fn init_worktree_reinit_tops_up_and_preserves_state() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let first = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&first, "initial worktree init");

    let config_value = |key: &str| {
        String::from_utf8_lossy(&run_libra_command(&["config", "get", key], &repo).stdout)
            .trim()
            .to_string()
    };
    let id_before = config_value("libra.repoid");
    assert!(!id_before.is_empty(), "repo id should be set");
    // A user config value must survive re-initialization.
    assert_cli_success(
        &run_libra_command(&["config", "set", "user.name", "Reinit Tester"], &repo),
        "set user.name",
    );
    // Customize a standard template file: re-init must NOT clobber it (Git-style
    // top-up only writes MISSING files).
    let exclude = repo.join(".libra/info/exclude");
    fs::write(&exclude, "# my custom excludes\ncustom-cache/\n").unwrap();
    // Remove a different standard template file to prove re-init tops it back up.
    let pre_commit = repo.join(".libra/hooks/pre-commit.sh");
    if pre_commit.exists() {
        fs::remove_file(&pre_commit).unwrap();
    }

    let second = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&second, "worktree reinit should succeed");
    let stdout = String::from_utf8_lossy(&second.stdout);
    assert!(
        stdout.contains("Reinitialized existing"),
        "expected worktree reinit banner, got: {stdout}"
    );

    // Database state (repo id + user config) is preserved.
    assert_eq!(config_value("libra.repoid"), id_before, "repo id preserved");
    assert_eq!(
        config_value("user.name"),
        "Reinit Tester",
        "user config preserved"
    );
    // The customized template is preserved verbatim; the missing one is re-created.
    assert_eq!(
        fs::read_to_string(&exclude).unwrap(),
        "# my custom excludes\ncustom-cache/\n",
        "reinit must not clobber a customized info/exclude"
    );
    assert!(
        pre_commit.exists(),
        "reinit re-created the missing pre-commit.sh template"
    );
}

#[test]
fn init_reinit_ignored_flag_warning_triggers_exit_code_on_warning() {
    // Re-initializing with a differing --initial-branch emits an "ignored" warning;
    // under --exit-code-on-warning that warning must change the exit code (the
    // warning is recorded in every output mode).
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "-b", "main"], &repo),
        "initial init",
    );

    let warned = run_libra_command(
        &[
            "--exit-code-on-warning",
            "init",
            "--vault",
            "false",
            "-b",
            "different",
        ],
        &repo,
    );
    let stderr = String::from_utf8_lossy(&warned.stderr);
    assert!(
        stderr.contains("re-init: ignored --initial-branch"),
        "expected an ignored-flag warning, got: {stderr}"
    );
    assert_ne!(
        warned.status.code(),
        Some(0),
        "--exit-code-on-warning should make the ignored-flag warning non-zero"
    );
}

#[test]
fn init_reinit_rejects_invalid_flag_values() {
    // Re-init still VALIDATES supplied `--object-format`/`--initial-branch`: an
    // invalid value is rejected (non-zero) rather than silently warned/ignored.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial init",
    );

    // Remove a standard template so we can prove an INVALID reinit performs no
    // filesystem side effects before failing (validation precedes the top-up).
    let pre_commit = repo.join(".libra/hooks/pre-commit.sh");
    if pre_commit.exists() {
        fs::remove_file(&pre_commit).unwrap();
    }

    let bad_format = run_libra_command(
        &["init", "--vault", "false", "--object-format", "sha265"],
        &repo,
    );
    assert_ne!(
        bad_format.status.code(),
        Some(0),
        "reinit must reject an invalid --object-format"
    );
    assert!(
        !pre_commit.exists(),
        "an invalid reinit must not top up the layout before failing"
    );

    let bad_branch = run_libra_command(&["init", "--vault", "false", "-b", "bad..branch"], &repo);
    assert_ne!(
        bad_branch.status.code(),
        Some(0),
        "reinit must reject an invalid --initial-branch"
    );

    // A subsequent VALID reinit does top up the missing template.
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "valid reinit",
    );
    assert!(
        pre_commit.exists(),
        "a valid reinit re-creates the missing template"
    );
}

#[cfg(unix)]
#[test]
fn init_reinit_refuses_symlinked_layout_dir() {
    use std::os::unix::fs::symlink;

    // A re-init must not follow a symlinked layout directory and write templates
    // outside the repository.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial init",
    );

    // Replace .libra/hooks with a symlink pointing at an outside directory.
    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let hooks = repo.join(".libra/hooks");
    fs::remove_dir_all(&hooks).unwrap();
    symlink(&outside, &hooks).unwrap();

    let reinit = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_ne!(
        reinit.status.code(),
        Some(0),
        "reinit must refuse a symlinked layout directory"
    );
    assert!(
        !outside.join("pre-commit.sh").exists(),
        "reinit must not write a template through the symlink into the outside directory"
    );
}

#[cfg(unix)]
#[test]
fn init_reinit_template_refuses_symlinked_layout_dir() {
    use std::os::unix::fs::symlink;

    // The `--template` copy path must also refuse to follow a symlinked layout
    // directory out of the repository during re-init.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial init",
    );

    // A template directory with a hooks/ entry to copy.
    let template = temp.path().join("template");
    fs::create_dir_all(template.join("hooks")).unwrap();
    fs::write(template.join("hooks").join("post-checkout"), "echo hi\n").unwrap();

    // Symlink .libra/hooks to an outside directory.
    let outside = temp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let hooks = repo.join(".libra/hooks");
    fs::remove_dir_all(&hooks).unwrap();
    symlink(&outside, &hooks).unwrap();

    let reinit = run_libra_command(
        &[
            "init",
            "--vault",
            "false",
            "--template",
            template.to_str().unwrap(),
        ],
        &repo,
    );
    assert_ne!(
        reinit.status.code(),
        Some(0),
        "reinit --template must refuse a symlinked hooks directory"
    );
    assert!(
        !outside.join("post-checkout").exists(),
        "reinit --template must not copy a template file through the symlink"
    );
}

#[cfg(unix)]
#[test]
fn init_reinit_template_does_not_write_through_symlinked_file() {
    use std::os::unix::fs::symlink;

    // The `--template` copy must not follow a symlinked destination FILE (the case the
    // old `exists()` check would have followed): a broken symlink pointing outside the
    // repo must be left untouched, and its target must never be created.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial init",
    );

    let template = temp.path().join("template");
    fs::create_dir_all(template.join("hooks")).unwrap();
    fs::write(template.join("hooks").join("post-checkout"), "echo hi\n").unwrap();

    // `.libra/hooks` stays a REAL directory; only the destination FILE is a (broken)
    // symlink to an outside, not-yet-existing target.
    let outside_target = temp.path().join("outside-target");
    let dest_file = repo.join(".libra/hooks/post-checkout");
    symlink(&outside_target, &dest_file).unwrap();

    let reinit = run_libra_command(
        &[
            "init",
            "--vault",
            "false",
            "--template",
            template.to_str().unwrap(),
        ],
        &repo,
    );
    assert_cli_success(
        &reinit,
        "reinit --template with a symlinked destination file should succeed (file skipped)",
    );
    assert!(
        !outside_target.exists(),
        "reinit must not write through the symlinked file to create the outside target"
    );
    assert!(
        fs::symlink_metadata(&dest_file)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlinked destination file is left untouched"
    );
}

#[cfg(unix)]
#[test]
fn init_reinit_shared_preserves_vault_permissions() {
    use std::os::unix::fs::PermissionsExt;

    // `--shared` chmods the whole tree on re-init; the existing vault database must
    // stay owner-only (0o600) so private signing material is never exposed.
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    // A vaulted repo (default) so vault.db exists.
    assert_cli_success(&run_libra_command(&["init"], &repo), "vaulted init");
    let vault_db = repo.join(".libra/vault.db");
    assert!(vault_db.exists(), "vaulted init should create vault.db");
    let mode_before = fs::metadata(&vault_db).unwrap().permissions().mode() & 0o777;

    let second = run_libra_command(&["init", "--shared=all"], &repo);
    assert_cli_success(&second, "shared reinit should succeed");

    // `--shared all` must NOT widen the private vault database (it is skipped by the
    // chmod sweep), so its mode is unchanged — in particular it does not gain the
    // group/world WRITE+EXEC bits the sweep applies elsewhere.
    let mode_after = fs::metadata(&vault_db).unwrap().permissions().mode() & 0o777;
    assert_eq!(
        mode_after, mode_before,
        "vault.db mode must be unchanged by --shared reinit (not widened), got {mode_after:o}"
    );
    // ...while a non-vault file IS widened, proving the --shared sweep actually ran.
    let exclude_mode = fs::metadata(repo.join(".libra/info/exclude"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        exclude_mode, 0o664,
        "a non-vault file should be widened by --shared all, got {exclude_mode:o}"
    );
}

#[test]
fn init_invalid_object_format_suggests_sha256() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(&["init", "--object-format", "sha265"], &repo);
    assert_eq!(output.status.code(), Some(129));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unsupported object format 'sha265'"),
        "expected object-format error, got: {stderr}"
    );
    assert!(
        stderr.contains("did you mean 'sha256'?"),
        "expected fuzzy-match hint, got: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected CLI invalid-arguments code, got: {stderr}"
    );
}

#[test]
fn init_vault_true_ignores_commit_use_config_only_strictness() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let set = run_libra_command(&["config", "--global", "user.useConfigOnly", "true"], &repo);
    assert_cli_success(&set, "set user.useConfigOnly");

    let output = run_libra_command(&["init"], &repo);
    assert_cli_success(
        &output,
        "init should still succeed even when user.useConfigOnly=true and identity is missing",
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Generating PGP signing key ..."),
        "expected vault key generation progress, got: {stderr}"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// #472: the Libra home (`$LIBRA_HOME`, default `~/.libra`) is per-user state,
// never repository storage. Global config lives in `~/.libra/config.db`; repo
// data lives in a project's `.libra/libra.db`.
// ─────────────────────────────────────────────────────────────────────────────

/// Seed the "stray artifact" database shape found in a real user's `~/.libra`
/// (#472): schema bookkeeping at the current registry tip, `config_kv` and
/// `object_index` present, legacy `config` table missing. Opening it must not
/// be necessary for any command — repository discovery skips the home.
async fn seed_libra_home_artifact_db(db_path: &std::path::Path) {
    use sea_orm::{ConnectionTrait, Database, Statement};

    assert!(!db_path.exists(), "artifact db must not pre-exist");
    // sqlx refuses to CREATE a missing SQLite file (create_if_missing=false);
    // an empty file is a valid empty database, so seed it before connecting.
    std::fs::File::create(db_path).expect("create empty artifact db file");
    let conn = Database::connect(format!("sqlite://{}", db_path.display()))
        .await
        .expect("connect artifact db");
    for ddl in [
        "CREATE TABLE `config_kv` (\
             `id` INTEGER PRIMARY KEY AUTOINCREMENT, \
             `key` TEXT NOT NULL, \
             `value` TEXT NOT NULL, \
             `encrypted` INTEGER NOT NULL DEFAULT 0)",
        "CREATE TABLE `object_index` (\
             `id` INTEGER PRIMARY KEY AUTOINCREMENT, \
             `o_id` TEXT NOT NULL, \
             `o_type` TEXT NOT NULL, \
             `o_size` INTEGER NOT NULL, \
             `repo_id` TEXT NOT NULL, \
             `created_at` INTEGER NOT NULL, \
             `is_synced` INTEGER DEFAULT 0)",
        "CREATE TABLE `schema_versions` (\
             `version` INTEGER PRIMARY KEY, \
             `name` TEXT NOT NULL, \
             `applied_at` TEXT NOT NULL)",
    ] {
        conn.execute_unprepared(ddl)
            .await
            .expect("seed artifact table");
    }
    let latest = libra::internal::db::migration::latest_builtin_schema_version()
        .expect("read latest schema version")
        .expect("built-in migrations have a latest version");
    conn.execute_raw(Statement::from_sql_and_values(
        sea_orm::DatabaseBackend::Sqlite,
        "INSERT INTO `schema_versions` (`version`, `name`, `applied_at`) VALUES (?, ?, ?)",
        [
            latest.into(),
            "artifact-seed".into(),
            "2026-09-06T00:00:00Z".into(),
        ],
    ))
    .await
    .expect("seed artifact schema version");
    conn.close().await.expect("close artifact db");
}

/// `libra init <dir>` run from `$HOME` must NOT read the stray
/// `~/.libra/libra.db` artifact as repo-local config — the failure mode was
/// `fatal: ... no such table: config`. Discovery skips the Libra home, the
/// config cascade falls through to the global scope (`~/.libra/config.db`),
/// and the initial branch comes from the GLOBAL `init.defaultBranch`.
#[tokio::test]
async fn init_from_home_ignores_libra_home_artifact_and_honors_global_config() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    fs::create_dir_all(&home).unwrap();
    let libra_home = home.join(".libra");
    fs::create_dir_all(&libra_home).unwrap();
    seed_libra_home_artifact_db(&libra_home.join("libra.db")).await;

    let artifact_before = fs::read(libra_home.join("libra.db")).unwrap();

    // A distinct branch name proves the value came from the global scope (the
    // built-in default is `main`).
    let set = run_libra_command_with_home_and_env(
        &["config", "--global", "init.defaultBranch", "trunk"],
        &home,
        &home,
        &[],
    );
    assert_cli_success(&set, "seed global init.defaultBranch");

    let output = run_libra_command_with_home_and_env(&["init", "linked"], &home, &home, &[]);
    assert_cli_success(
        &output,
        "init must succeed from a directory whose .libra is the Libra home",
    );
    assert!(
        repo_storage_db_path(&home.join("linked").join(".libra")).exists(),
        "the repository must be created at the requested target"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("branch: trunk"),
        "the initial branch must come from the global scope: {stdout}"
    );
    assert_eq!(
        fs::read(libra_home.join("libra.db")).unwrap(),
        artifact_before
    );
}

/// `libra init` whose storage root IS the Libra home is refused: repo data
/// must live in a project's `.libra/`, never mixed into the per-user state
/// directory (global config, vault keys, binaries).
#[tokio::test]
async fn init_refuses_to_initialize_inside_the_libra_home() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    fs::create_dir_all(&home).unwrap();
    let libra_home = home.join(".libra");
    fs::create_dir_all(&libra_home).unwrap();
    seed_libra_home_artifact_db(&libra_home.join("libra.db")).await;

    let envs = [("LIBRA_HOME", libra_home.to_str().unwrap())];
    let output = run_libra_command_with_env(&["init"], &home, &envs);
    assert!(
        !output.status.success(),
        "initializing with the Libra home as storage root must be refused"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Libra home"),
        "the refusal must name the Libra home: {stderr}"
    );
    assert!(
        !libra_home.join("objects").exists(),
        "no repository layout may be written into the Libra home"
    );
}

/// ADR-GCX-01: the XDG global configuration directory is reserved per-user
/// state; `libra init` must refuse it just like the Libra home.
#[tokio::test]
async fn init_refuses_to_initialize_inside_the_global_config_dir() {
    let temp = tempdir().unwrap();
    let home = temp.path().join("fake-home");
    let config_dir = home.join(".config").join("libra");
    fs::create_dir_all(&config_dir).unwrap();

    let xdg_config = home.join(".config");
    let envs = [("XDG_CONFIG_HOME", xdg_config.to_str().unwrap())];
    let output = run_libra_command_with_home_and_env(&["init"], &config_dir, &home, &envs);
    assert!(
        !output.status.success(),
        "initializing inside the global config directory must be refused"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Libra home") && stderr.contains("global configuration"),
        "the refusal must name the per-user state directory: {stderr}"
    );
    assert!(
        !config_dir.join("objects").exists(),
        "no repository layout may be written into the global config directory"
    );
}

#[test]
fn init_object_format_blake3_succeeds() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(
        &["init", "--vault", "false", "--object-format", "blake3"],
        &repo,
    );
    assert_cli_success(&output, "init --object-format blake3");
    let got = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &repo);
    assert_cli_success(&got, "get core.objectformat");
    assert_eq!(
        String::from_utf8_lossy(&got.stdout).trim(),
        "blake3",
        "blake3 init must persist core.objectformat=blake3"
    );
}

#[test]
fn init_object_format_sha256_succeeds() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(
        &["init", "--vault", "false", "--object-format", "sha256"],
        &repo,
    );
    assert_cli_success(&output, "init --object-format sha256");
    let got = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &repo);
    assert_cli_success(&got, "get core.objectformat");
    assert_eq!(String::from_utf8_lossy(&got.stdout).trim(), "sha256");
}

#[test]
fn reinit_rejects_object_format_change() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial sha1 init",
    );
    let pre_commit = repo.join(".libra/hooks/pre-commit.sh");
    if pre_commit.exists() {
        fs::remove_file(&pre_commit).unwrap();
    }

    let output = run_libra_command(
        &["init", "--vault", "false", "--object-format", "sha256"],
        &repo,
    );
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-REPO-003")
            && stderr.contains("attempt to reinitialize repository with different hash"),
        "reinit format change must be LBR-REPO-003: {stderr}"
    );
    assert!(
        !pre_commit.exists(),
        "reinit format change must not top up layout"
    );
    let got = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &repo);
    assert_eq!(String::from_utf8_lossy(&got.stdout).trim(), "sha1");
}

#[test]
fn reinit_same_object_format_tops_up() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault", "false", "--object-format", "sha256"],
            &repo,
        ),
        "initial sha256 init",
    );
    let pre_commit = repo.join(".libra/hooks/pre-commit.sh");
    if pre_commit.exists() {
        fs::remove_file(&pre_commit).unwrap();
    }
    let output = run_libra_command(
        &["init", "--vault", "false", "--object-format", "sha256"],
        &repo,
    );
    assert_cli_success(&output, "same-format reinit");
    assert!(
        pre_commit.exists(),
        "same-format reinit must top up missing templates"
    );
}

#[test]
fn reinit_unknown_stored_format_errors() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "initial init",
    );

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let store = open_repo_config_store_read_write(&repo.join(".libra"))
            .await
            .expect("open repo config store");
        store
            .set("core.objectformat", "not-a-real-format", false)
            .await
            .expect("poison objectformat");
    });

    let pre_commit = repo.join(".libra/hooks/pre-commit.sh");
    if pre_commit.exists() {
        fs::remove_file(&pre_commit).unwrap();
    }
    // Invoke from the parent so CLI preflight does not open the poisoned
    // repository before `init`'s reinit inspect path can return LBR-REPO-002.
    let output = run_libra_command(&["init", "--vault", "false", "repo"], temp.path());
    assert_eq!(output.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("LBR-REPO-002") && stderr.contains("unknown core.objectformat"),
        "unknown stored format must be LBR-REPO-002: {stderr}"
    );
    assert!(
        !pre_commit.exists(),
        "unknown format must not top up layout"
    );
}

#[test]
fn init_machine_blake3_object_format() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let output = run_libra_command(
        &[
            "--machine",
            "init",
            "--vault",
            "false",
            "--object-format",
            "blake3",
        ],
        &repo,
    );
    assert_cli_success(&output, "machine init blake3");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let line = stdout
        .lines()
        .find(|l| !l.trim().is_empty())
        .expect("machine output line");
    let parsed: serde_json::Value = serde_json::from_str(line).expect("machine JSON");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["data"]["object_format"].as_str(), Some("blake3"));
}

// ---------------------------------------------------------------------------
// Issue #473 IN-01/IN-02/IN-03/IN-08/IN-09
// ---------------------------------------------------------------------------

/// IN-01 (M-TPL T1/T5): an empty `--template=` creates only the required
/// structure (no built-in hooks/exclude, no current-dir recursion) and a
/// reinit with it changes nothing existing.
#[test]
fn test_init_blank_template_matrix() {
    let root = tempdir().unwrap();
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    // A stray file in the target: with empty template it must not be copied
    // into the storage dir.
    fs::write(repo.join("stray.txt"), "x").unwrap();

    let out = run_libra_command(&["init", "--template="], &repo);
    assert_cli_success(&out, "blank template init");
    assert!(
        !repo.join(".libra/info/exclude").exists(),
        "no builtin exclude"
    );
    assert!(
        !repo.join(".libra/hooks/pre-commit.sh").exists(),
        "no builtin hook"
    );
    assert!(!repo.join(".libra/stray.txt").exists(), "no self-recursion");
    assert!(
        repo.join(".libra/objects/pack").exists(),
        "required objects/pack"
    );
    assert!(
        repo.join(".libra/objects/info").exists(),
        "required objects/info"
    );

    let out = run_libra_command(&["init", "--template="], &repo);
    assert_cli_success(&out, "blank template reinit");
    assert!(
        repo_storage_db_path(&repo.join(".libra")).exists(),
        "db preserved"
    );
    assert!(
        !repo.join(".libra/stray.txt").exists(),
        "still no recursion"
    );
    assert!(
        !repo.join(".libra/info/exclude").exists(),
        "no builtin exclude after reinit"
    );
}

/// IN-01 (M-TPL T2): a template equal to the storage dir is refused, zero write.
#[test]
fn test_init_template_self_reference_guard() {
    let root = tempdir().unwrap();
    let repo = root.path().join("repo");
    super::init_repo_via_cli(&repo);

    let out = run_libra_command(&["init", "--template=.libra"], &repo);
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        repo_storage_db_path(&repo.join(".libra")).exists(),
        "db untouched"
    );
}

/// IN-02 (M-REINIT R1/R2/R3/R6/R7): a different `--object-format` on reinit is
/// a 128 repo-state failure (`LBR-REPO-003`) with the Git wording and zero side
/// effects; invalid `--object-format` exits 129; same format and bare reinit
/// stay a top-up.
#[test]
fn test_init_reinit_object_format_mismatch_matrix() {
    fn snapshot_dir_entries(root: &Path) -> Vec<String> {
        let mut entries = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let rel = path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                entries.push(rel);
                if entry.file_type().unwrap().is_dir() {
                    stack.push(path);
                }
            }
        }
        entries.sort();
        entries
    }

    let root = tempdir().unwrap();
    let sha1 = root.path().join("sha1");
    super::init_repo_via_cli(&sha1);
    let before_entries = snapshot_dir_entries(&sha1);

    // R1: sha1 repo + --object-format=sha256 -> 128 LBR-REPO-003, dir listing unchanged.
    // Invoke from parent directory so the CLI's repo-wide operation-v2 pre-command
    // snapshotter does not snapshot the target repo before `init` runs.
    let out = run_libra_command(&["init", "--object-format=sha256", "sha1"], root.path());
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        report
            .message
            .contains("attempt to reinitialize repository with different hash")
    );
    assert_eq!(
        snapshot_dir_entries(&sha1),
        before_entries,
        "format-mismatch reinit must not mutate target directory layout"
    );
    let stored = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &sha1);
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");

    // R2: sha256 repo + --object-format=sha1 -> 128 LBR-REPO-003, dir listing unchanged.
    let sha256 = root.path().join("sha256");
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha256"], &sha256),
        "sha256 init",
    );
    let sha256_before = snapshot_dir_entries(&sha256);
    let out = run_libra_command(&["init", "--object-format=sha1", "sha256"], root.path());
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        report
            .message
            .contains("attempt to reinitialize repository with different hash")
    );
    assert_eq!(snapshot_dir_entries(&sha256), sha256_before);

    // R3: same format and no-arg reinit succeed.
    assert_cli_success(
        &run_libra_command(&["init", "--object-format=sha1"], &sha1),
        "same format reinit",
    );
    assert_cli_success(&run_libra_command(&["init"], &sha1), "no-arg reinit");

    // R6: invalid --object-format=sha999 on reinit exits 129.
    let out = run_libra_command(&["init", "--object-format=sha999"], &sha1);
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");

    // R7: JSON envelope carries the stable code.
    let out = run_libra_command(&["--json", "init", "--object-format=sha256"], &sha1);
    assert_eq!(out.status.code(), Some(128));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-003");
}

/// IN-02 (M-REINIT R5): the reinit format-comparison SQLite connection uses
/// `mode=ro` and cannot mutate the database; on SQLite repositories a read-only
/// `libra.db` still fails closed with `LBR-REPO-003` on format mismatch without
/// touching the database bytes.
#[tokio::test]
async fn test_init_reinit_compare_uses_sqlite_mode_ro() {
    use sea_orm::{ConnectionTrait, Statement};

    let root = tempdir().unwrap();
    let probe_db = root.path().join("probe.db");
    let url = libra::internal::db::sqlite_readonly_url(probe_db.to_str().unwrap());
    assert!(
        url.starts_with("sqlite://") && url.contains("mode=ro"),
        "expected SQLite URL with mode=ro, got: {url}"
    );

    // Create a real SQLite repository database and open it via the read-only
    // reinit comparison helper.
    let created = libra::internal::db::create_database(probe_db.to_str().unwrap())
        .await
        .expect("create SQLite probe db");
    let _ = created.close().await;

    let ro_conn = libra::internal::db::open_database_readonly_without_migrations(&probe_db)
        .await
        .expect("open SQLite probe db with mode=ro");
    let backend = ro_conn.get_database_backend();
    let query_res = ro_conn
        .query_one_raw(Statement::from_string(
            backend,
            "SELECT count(*) FROM sqlite_master".to_string(),
        ))
        .await;
    assert!(
        query_res.is_ok(),
        "mode=ro connection should allow read queries: {query_res:?}"
    );
    let write_res = ro_conn
        .execute_raw(Statement::from_string(
            backend,
            "CREATE TABLE should_fail_ro (id INTEGER PRIMARY KEY)".to_string(),
        ))
        .await;
    assert!(
        write_res.is_err(),
        "mode=ro connection must reject DDL/write statements"
    );
    let _ = ro_conn.close().await;

    // End-to-end check on a SQLite repository: even with `libra.db` read-only
    // (0444 on Unix), reinit format comparison succeeds in reading stored
    // `core.objectformat` via `mode=ro` and fails closed with `LBR-REPO-003`.
    let repo = root.path().join("repo");
    super::init_repo_via_cli(&repo);
    let db_path = repo.join(".libra").join("libra.db");
    if db_path.exists() {
        let before_bytes = fs::read(&db_path).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_mode = fs::metadata(&db_path).unwrap().permissions().mode();
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444)).unwrap();
            let out = run_libra_command(&["init", "--object-format=sha256", "repo"], root.path());
            fs::set_permissions(&db_path, fs::Permissions::from_mode(orig_mode)).unwrap();
            assert_eq!(out.status.code(), Some(128));
            let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
            assert_eq!(report.error_code, "LBR-REPO-003");
        }
        #[cfg(not(unix))]
        {
            let out = run_libra_command(&["init", "--object-format=sha256", "repo"], root.path());
            assert_eq!(out.status.code(), Some(128));
            let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
            assert_eq!(report.error_code, "LBR-REPO-003");
        }
        assert_eq!(
            fs::read(&db_path).unwrap(),
            before_bytes,
            "SQLite libra.db bytes must be unchanged after rejected reinit"
        );
    }
}

/// IN-02 / IN-13 (M-REINIT R4): an unknown stored `core.objectformat` is a 128
/// repo-corrupt (`LBR-REPO-002`) failure before any layout top-up or schema
/// migration, never silently treated as sha1.
#[tokio::test]
async fn test_init_reinit_unknown_stored_format() {
    fn snapshot_tree(root: &Path) -> Vec<std::path::PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let mut entries: Vec<_> = fs::read_dir(&dir)
                .unwrap()
                .map(|e| e.unwrap().path())
                .collect();
            entries.sort();
            for path in entries {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                let is_dir = fs::symlink_metadata(&path).unwrap().is_dir();
                out.push(rel);
                if is_dir {
                    stack.push(path);
                }
            }
        }
        out.sort();
        out
    }

    let root = tempdir().unwrap();
    let repo = root.path().join("repo");
    super::init_repo_via_cli(&repo);
    // Remove a top-up target (`info/exclude`) so we can prove reinit does not
    // silently fall back to sha1 and top up layout files.
    let exclude_path = repo.join(".libra").join("info").join("exclude");
    if exclude_path.exists() {
        fs::remove_file(&exclude_path).unwrap();
    }
    // Overwrite the stored format with an unknown value.
    let store = open_repo_config_store_read_write(&repo.join(".libra"))
        .await
        .expect("open repo config store");
    store
        .set("core.objectformat", "sha999", false)
        .await
        .unwrap();
    drop(store);

    let before_tree = snapshot_tree(&repo);
    let db_path = repo.join(".libra").join("libra.db");
    let before_db_bytes = db_path.exists().then(|| fs::read(&db_path).unwrap());

    // On SQLite/Unix, make libra.db read-only (0444) to prove no schema
    // migrations or write opens happen during inspection.
    #[cfg(unix)]
    let orig_db_mode = if db_path.exists() {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&db_path).unwrap().permissions().mode();
        fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444)).unwrap();
        Some(mode)
    } else {
        None
    };

    let out_plain = run_libra_command(&["init", "repo"], root.path());
    let out_sha256 = run_libra_command(&["init", "--object-format=sha256", "repo"], root.path());

    #[cfg(unix)]
    if let Some(mode) = orig_db_mode {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&db_path, fs::Permissions::from_mode(mode)).unwrap();
    }

    for (label, out) in [("plain reinit", out_plain), ("sha256 reinit", out_sha256)] {
        assert_eq!(out.status.code(), Some(128), "{label}: {out:?}");
        let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002", "{label}: {report:?}");
    }

    assert!(
        !exclude_path.exists(),
        "reinit with unknown stored core.objectformat must not perform sha1 top-up"
    );
    assert_eq!(
        snapshot_tree(&repo),
        before_tree,
        "target directory snapshot must be identical before and after failed reinit"
    );
    if let Some(before_bytes) = before_db_bytes {
        assert_eq!(
            fs::read(&db_path).unwrap(),
            before_bytes,
            "SQLite libra.db bytes must be unchanged (no schema migrations)"
        );
    }
}

/// IN-03 (M-EXIST E1/E2/E6): a pre-existing FILE where storage is required
/// IN-03 (M-EXIST E1..E6): pre-existing non-directory storage path fails with
/// 128 LBR-REPO-002 before the reinit banner, target file fails with 129,
/// non-directory parent component fails with zero writes, symlinked `.libra` is
/// refused, and bare `libra.db` file does not trigger StoragePathNotDirectory.
#[test]
fn test_init_storage_path_not_directory_matrix() {
    let root = tempdir().unwrap();

    // E1: `.libra` is a regular file -> exit 128, no Reinitializing banner, LBR-REPO-002.
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join(".libra"), "x").unwrap();

    let out = run_libra_command(&["init"], &repo);
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("Reinitializing"),
        "no reinit banner: {stderr}"
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert_eq!(fs::read(repo.join(".libra")).unwrap(), b"x");

    // E2a: bare `objects`, `info`, `hooks` as regular files -> exit 128 LBR-REPO-002, no banner.
    for storage_dir in ["objects", "info", "hooks"] {
        let bare = root.path().join(format!("bare-{storage_dir}"));
        fs::create_dir_all(&bare).unwrap();
        fs::write(bare.join(storage_dir), "x").unwrap();
        let out = run_libra_command(&["init", "--bare", "--vault", "false"], &bare);
        assert_eq!(out.status.code(), Some(128), "bare {storage_dir}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("Reinitializing"),
            "no reinit banner for bare {storage_dir}: {stderr}"
        );
        let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002");
        assert_eq!(fs::read(bare.join(storage_dir)).unwrap(), b"x");
    }

    // E2b: bare repository with pre-existing regular file `libra.db` does NOT return
    // StoragePathNotDirectory (`exists but is not a directory`).
    let bare_reinit = root.path().join("bare-reinit");
    fs::create_dir_all(&bare_reinit).unwrap();
    let first_bare = run_libra_command(&["init", "--bare", "--vault", "false"], &bare_reinit);
    assert_cli_success(&first_bare, "initial bare repo");
    let second_bare = run_libra_command(&["init", "--bare", "--vault", "false"], &bare_reinit);
    assert_cli_success(&second_bare, "reinit bare repo with db file");

    let bare_with_db_file = root.path().join("bare-with-db-file");
    fs::create_dir_all(&bare_with_db_file).unwrap();
    fs::write(bare_with_db_file.join("libra.db"), b"not-a-dir").unwrap();
    let out = run_libra_command(&["init", "--bare", "--vault", "false"], &bare_with_db_file);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("exists but is not a directory"),
        "bare libra.db must never trigger StoragePathNotDirectory: {stderr}"
    );

    // E3: target directory itself is a regular file -> exit 129.
    let target_file = root.path().join("newdir");
    fs::write(&target_file, "regular-file").unwrap();
    let out = run_libra_command(&["init", "--vault", "false", "newdir"], root.path());
    assert_eq!(out.status.code(), Some(129));
    assert_eq!(fs::read(&target_file).unwrap(), b"regular-file");

    // E4: parent path component is a regular file -> fails with zero writes.
    let parent_dir = root.path().join("nested-parent");
    fs::create_dir_all(&parent_dir).unwrap();
    fs::write(parent_dir.join("a"), "file-a").unwrap();
    let out = run_libra_command(
        &["init", "--vault", "false", "nested-parent/a/b"],
        root.path(),
    );
    assert!(
        !out.status.success(),
        "init under regular file parent must fail"
    );
    let entries: Vec<String> = fs::read_dir(&parent_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        entries,
        vec!["a".to_string()],
        "zero writes under nested-parent"
    );
    assert_eq!(fs::read(parent_dir.join("a")).unwrap(), b"file-a");

    // E5: `.libra` symlink pointing outside repo is refused (LBR-REPO-002, exit 128).
    #[cfg(unix)]
    {
        let outside = root.path().join("outside-store");
        fs::create_dir_all(&outside).unwrap();
        let sym_repo = root.path().join("sym-repo");
        fs::create_dir_all(&sym_repo).unwrap();
        std::os::unix::fs::symlink(&outside, sym_repo.join(".libra")).unwrap();
        let out = run_libra_command(&["init", "--vault", "false"], &sym_repo);
        assert_eq!(out.status.code(), Some(128));
        let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002");
        assert!(
            fs::read_dir(&outside).unwrap().next().is_none(),
            "outside symlink target must remain untouched"
        );
    }

    // E6: JSON envelope error_code is LBR-REPO-002.
    let out = run_libra_command(&["--json", "init"], &repo);
    assert_eq!(out.status.code(), Some(128));
    let (_human, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
}

/// IN-08 (M-TPLSRC S1/S2/S4): template sources cascade env > config, and
/// `--template` wins. The test harness isolates the global config DB per cwd,
/// so the config source is set from the same directory the init runs in.
#[test]
fn test_init_template_sources_matrix() {
    let root = tempdir().unwrap();
    let env_tpl = root.path().join("envtpl");
    fs::create_dir_all(env_tpl.join("hooks")).unwrap();
    fs::write(env_tpl.join("hooks/env.sh"), "x").unwrap();
    let cfg_tpl = root.path().join("cfgtpl");
    fs::create_dir_all(cfg_tpl.join("hooks")).unwrap();
    fs::write(cfg_tpl.join("hooks/cfg.sh"), "x").unwrap();

    // S1: environment source.
    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let env = env_tpl.to_str().unwrap();
    let out = super::run_libra_command_with_env(&["init"], &repo, &[("GIT_TEMPLATE_DIR", env)]);
    assert_cli_success(&out, "env template");
    assert!(repo.join(".libra/hooks/env.sh").exists());

    // S2: config source (same cwd so the isolated global DB matches).
    let repo2 = root.path().join("repo2");
    fs::create_dir_all(&repo2).unwrap();
    let out = run_libra_command(
        &[
            "config",
            "--global",
            "init.templateDir",
            cfg_tpl.to_str().unwrap(),
        ],
        &repo2,
    );
    assert_cli_success(&out, "set init.templateDir");
    let out = run_libra_command(&["init"], &repo2);
    assert_cli_success(&out, "config template");
    assert!(repo2.join(".libra/hooks/cfg.sh").exists());

    // S4: `--template` beats the environment source.
    let cli_tpl = root.path().join("clitpl");
    fs::create_dir_all(cli_tpl.join("hooks")).unwrap();
    fs::write(cli_tpl.join("hooks/cli.sh"), "x").unwrap();
    let repo3 = root.path().join("repo3");
    fs::create_dir_all(&repo3).unwrap();
    let out = super::run_libra_command_with_env(
        &["init", "--template", cli_tpl.to_str().unwrap()],
        &repo3,
        &[("GIT_TEMPLATE_DIR", env)],
    );
    assert_cli_success(&out, "cli template");
    assert!(repo3.join(".libra/hooks/cli.sh").exists());
    assert!(!repo3.join(".libra/hooks/env.sh").exists());
}

/// IN-09 & IN-18 (M-DEFHASH H1..H5): object-format sources cascade cli > env > config;
/// invalid env is 129 with zero writes, invalid config warns and falls back to sha1.
#[test]
fn test_init_default_object_format_sources_matrix() {
    let root = tempdir().unwrap();

    // H2: environment source (`GIT_DEFAULT_HASH=sha256`).
    let env_repo = root.path().join("env");
    fs::create_dir_all(&env_repo).unwrap();
    let out =
        super::run_libra_command_with_env(&["init"], &env_repo, &[("GIT_DEFAULT_HASH", "sha256")]);
    assert_cli_success(&out, "env hash");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &env_repo,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha256");

    // H3 (cli wins): explicit `--object-format=sha1` overrides `GIT_DEFAULT_HASH=sha256`.
    let cli_repo = root.path().join("cli");
    fs::create_dir_all(&cli_repo).unwrap();
    let out = super::run_libra_command_with_env(
        &["init", "--object-format=sha1"],
        &cli_repo,
        &[("GIT_DEFAULT_HASH", "sha256")],
    );
    assert_cli_success(&out, "cli hash wins");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &cli_repo,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");

    // H1: config source (same cwd so the isolated global DB matches).
    let cfg_repo = root.path().join("cfg");
    fs::create_dir_all(&cfg_repo).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "init.defaultObjectFormat", "sha256"],
            &cfg_repo,
        ),
        "set init.defaultObjectFormat",
    );
    let out = run_libra_command(&["init"], &cfg_repo);
    assert_cli_success(&out, "config hash");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &cfg_repo,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha256");

    // H3 (env beats config): `GIT_DEFAULT_HASH=sha256` overrides global `sha1`.
    let env_over_cfg = root.path().join("env_over_cfg");
    fs::create_dir_all(&env_over_cfg).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "init.defaultObjectFormat", "sha1"],
            &env_over_cfg,
        ),
        "set global sha1",
    );
    let out = super::run_libra_command_with_env(
        &["init"],
        &env_over_cfg,
        &[("GIT_DEFAULT_HASH", "sha256")],
    );
    assert_cli_success(&out, "env beats global config");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &env_over_cfg,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha256");

    // H5: invalid env is a usage error (129, LBR-CLI-002) and does not create the target directory.
    let bad_target = root.path().join("bad_not_created");
    let out = super::run_libra_command_with_env(
        &["init", bad_target.to_str().unwrap()],
        root.path(),
        &[("GIT_DEFAULT_HASH", "sha999")],
    );
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        !bad_target.exists(),
        "invalid GIT_DEFAULT_HASH must not create target directory"
    );

    // H4: invalid config warns and falls back to sha1.
    let fallback = root.path().join("fallback");
    fs::create_dir_all(&fallback).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "init.defaultObjectFormat", "garbage"],
            &fallback,
        ),
        "set invalid",
    );
    let out = run_libra_command(&["init"], &fallback);
    assert_cli_success(&out, "fallback init");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unknown hash algorithm"),
        "warning: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &fallback,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");
}

/// IN-08 (M-TPLSRC S3): `init.templateDir=~/tpl` expands `~` to `HOME`.
#[test]
fn test_init_template_home_expansion() {
    let root = tempdir().unwrap();
    let fake_home = root.path().join("fake_home");
    let tpl_dir = fake_home.join("tpl");
    fs::create_dir_all(tpl_dir.join("hooks")).unwrap();
    fs::write(tpl_dir.join("hooks/home-hook.sh"), "#!/bin/sh\necho hi\n").unwrap();
    let xdg_config = fake_home.join(".config");
    fs::create_dir_all(&xdg_config).unwrap();
    let global_db = fake_home.join("global-config.db");

    let repo = root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let env = [
        ("HOME", fake_home.to_str().unwrap()),
        ("USERPROFILE", fake_home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg_config.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap()),
    ];
    let set_cfg = super::run_libra_command_with_env(
        &["config", "--global", "init.templateDir", "~/tpl"],
        &repo,
        &env,
    );
    assert_cli_success(&set_cfg, "set global init.templateDir=~/tpl");

    let init_out = super::run_libra_command_with_env(&["init", "--vault", "false"], &repo, &env);
    assert_cli_success(&init_out, "init with ~/tpl");
    assert!(
        repo.join(".libra/hooks/home-hook.sh").is_file(),
        "expected ~/tpl to expand to HOME and copy hooks/home-hook.sh"
    );
}

/// IN-08 (M-TPLSRC S5): `GIT_TEMPLATE_DIR` pointing to a nonexistent path fails with `TemplateNotFound` (`LBR-IO-001`).
#[test]
fn test_init_template_missing_env_is_not_found() {
    let root = tempdir().unwrap();
    let missing_tpl = root.path().join("does-not-exist-template");
    let repo = root.path().join("repo_missing_env_tpl");

    let out = super::run_libra_command_with_env(
        &["init", "--vault", "false", repo.to_str().unwrap()],
        root.path(),
        &[("GIT_TEMPLATE_DIR", missing_tpl.to_str().unwrap())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on missing GIT_TEMPLATE_DIR, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        report.message.contains("template directory") && report.message.contains("does not exist"),
        "expected TemplateNotFound message, got: {}",
        report.message
    );
    assert!(
        !repo.join(".libra").exists(),
        "missing GIT_TEMPLATE_DIR must not leave .libra behind"
    );
}

/// IN-08 (M-TPLSRC S6): config read failure while resolving `init.templateDir` surfaces `LBR-IO-001`.
#[test]
fn test_init_template_config_read_failure() {
    let root = tempdir().unwrap();
    let corrupt_global_db = root.path().join("corrupt-global.db");
    fs::write(&corrupt_global_db, b"not a valid sqlite database").unwrap();
    let repo = root.path().join("repo_cfg_read_fail");

    // Pass `-b main` so `init.defaultBranch` is bypassed and `init.templateDir` is the config key read.
    let out = super::run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "-b",
            "main",
            repo.to_str().unwrap(),
        ],
        root.path(),
        &[(
            "LIBRA_CONFIG_GLOBAL_DB",
            corrupt_global_db.to_str().unwrap(),
        )],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on corrupt global config db, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        report.message.contains("init.templateDir"),
        "expected init.templateDir config read context, got: {}",
        report.message
    );
    assert!(
        !repo.join(".libra").exists(),
        "config read failure must not create .libra"
    );
}

/// IN-08 (M-TPLSRC S7 / t1301:54, :202): a `config` file in a template directory is copied as a
/// regular file and never applied to Libra's repository config database.
#[test]
fn test_init_template_config_file_is_not_applied() {
    let root = tempdir().unwrap();
    let tpl = root.path().join("tpl_with_config");
    fs::create_dir_all(&tpl).unwrap();
    let template_config =
        "[core]\n\tbare = true\n\tsharedRepository = 2\n[user]\n\tname = TemplateInjected\n";
    fs::write(tpl.join("config"), template_config).unwrap();

    let repo = root.path().join("repo_tpl_cfg");
    let out = run_libra_command(
        &[
            "init",
            "--vault",
            "false",
            "--template",
            tpl.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&out, "init with template containing config file");

    // Copied verbatim as an ordinary file under `.libra/config`.
    let copied = repo.join(".libra/config");
    assert!(copied.is_file(), "template config file must be copied");
    assert_eq!(fs::read_to_string(&copied).unwrap(), template_config);

    // None of its keys are applied to Libra's repository config database.
    let bare = run_libra_command(&["config", "--local", "--get", "core.bare"], &repo);
    assert_eq!(String::from_utf8_lossy(&bare.stdout).trim(), "false");

    let shared = run_libra_command(
        &["config", "--local", "--get", "core.sharedRepository"],
        &repo,
    );
    assert_eq!(String::from_utf8_lossy(&shared.stdout).trim(), "");

    let user = run_libra_command(&["config", "--local", "--get", "user.name"], &repo);
    assert_eq!(String::from_utf8_lossy(&user.stdout).trim(), "");
}

/// IN-09 (M-DEFHASH H7): `GIT_DEFAULT_HASH=blake3` and `init.defaultObjectFormat=blake3`
/// initialize fresh repositories with `core.objectformat=blake3`.
#[test]
fn test_init_default_hash_blake3() {
    let root = tempdir().unwrap();

    let env_repo = root.path().join("env_blake3");
    fs::create_dir_all(&env_repo).unwrap();
    let out = super::run_libra_command_with_env(
        &["init", "--vault", "false"],
        &env_repo,
        &[("GIT_DEFAULT_HASH", "blake3")],
    );
    assert_cli_success(&out, "init with GIT_DEFAULT_HASH=blake3");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &env_repo,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "blake3");

    let cfg_repo = root.path().join("cfg_blake3");
    fs::create_dir_all(&cfg_repo).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "init.defaultObjectFormat", "blake3"],
            &cfg_repo,
        ),
        "set global init.defaultObjectFormat=blake3",
    );
    let out = run_libra_command(&["init", "--vault", "false"], &cfg_repo);
    assert_cli_success(&out, "init with init.defaultObjectFormat=blake3");
    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &cfg_repo,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "blake3");
}

/// IN-18 (M-DEFHASH H6 / t0001:595): re-initializing an existing repository ignores
/// `GIT_DEFAULT_HASH` and `init.defaultObjectFormat`, keeping the stored object format.
#[test]
fn test_init_reinit_ignores_default_hash() {
    let root = tempdir().unwrap();
    let repo = root.path().join("reinit_sha1");
    fs::create_dir_all(&repo).unwrap();

    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--object-format=sha1"], &repo),
        "initial sha1 init",
    );

    // Reinit under `GIT_DEFAULT_HASH=sha256` without `--object-format` must succeed and stay sha1.
    let reinit_env = super::run_libra_command_with_env(
        &["init", "--vault", "false"],
        &repo,
        &[("GIT_DEFAULT_HASH", "sha256")],
    );
    assert_cli_success(&reinit_env, "reinit ignores GIT_DEFAULT_HASH");
    let stored = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &repo);
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");

    // Reinit under global `init.defaultObjectFormat=sha256` must also succeed and stay sha1.
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "init.defaultObjectFormat", "sha256"],
            &repo,
        ),
        "set global sha256",
    );
    let reinit_cfg = run_libra_command(&["init", "--vault", "false"], &repo);
    assert_cli_success(&reinit_cfg, "reinit ignores init.defaultObjectFormat");
    let stored = run_libra_command(&["config", "--local", "--get", "core.objectformat"], &repo);
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");
}

/// Issue #501 AC 2/3: a template that CONTAINS the target must never copy the
/// target into itself. `--template=.` (the parent directory of the new
/// repository) used to nest `<dir>/.libra/<dir>/.libra/...` until
/// `ENAMETOOLONG`; the guard now skips the whole target worktree, so a single
/// invocation leaves no nested copy and repeated invocations stay constant.
#[test]
fn test_init_template_cwd_never_copies_the_target_into_itself() {
    let root = tempdir().unwrap();
    let workdir = root.path();
    fs::write(workdir.join("sibling.txt"), "sibling\n").unwrap();

    let first = run_libra_command(&["init", "--template=.", "repo"], workdir);
    assert_cli_success(&first, "init --template=. repo");
    let nested: Vec<_> = fs::read_dir(workdir.join("repo").join(".libra"))
        .expect("read storage root")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name == "repo")
        .collect();
    assert!(
        nested.is_empty(),
        "the target must not be copied into its own storage root: {nested:?}"
    );

    // AC 3: repeated invocations leave NO `<dir>/.libra/<dir>` residue. (The
    // harness keeps an isolated HOME inside the working directory, so a
    // template of `.` legitimately copies those config files once; the
    // regression this guards is the recursive copy of the TARGET itself, which
    // is what grew one level per invocation and ended in ENAMETOOLONG.)
    for _ in 0..4 {
        let again = run_libra_command(&["init", "--template=.", "repo"], workdir);
        assert_cli_success(&again, "repeated init --template=. repo");
    }
    assert_eq!(
        count_directories_named(&workdir.join("repo"), "repo"),
        0,
        "repeated --template=. inits must not nest copies of the target"
    );

    // A sibling file in the template is still copied (the skip is targeted).
    assert!(
        workdir.join("repo/.libra/sibling.txt").exists(),
        "non-target template content is still copied"
    );
}

/// Issue #501 AC 1/2: `--template=.` where the target IS the current directory
/// is refused up front with a CLI error instead of self-copying.
#[test]
fn test_init_template_equal_to_target_is_refused() {
    let root = tempdir().unwrap();
    let workdir = root.path();

    let out = run_libra_command(&["init", "--template=.", "."], workdir);
    assert_eq!(
        out.status.code(),
        Some(129),
        "self template must be refused"
    );
    let (_human, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report.message.contains("is the target repository itself"),
        "diagnostic must name the self reference: {}",
        report.message
    );
    assert!(
        !workdir.join(".libra").exists(),
        "a refused template must write nothing"
    );
}

#[cfg(unix)]
#[test]
fn test_init_template_symlinked_target_skips_self_copy_on_init_and_reinit() {
    let root = tempdir().unwrap();
    let template = root.path().join("source");
    fs::create_dir(&template).unwrap();
    fs::write(template.join("sibling.txt"), "sibling\n").unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(&template, &alias).unwrap();
    let target = alias.join("repo");
    let template_arg = format!("--template={}", template.display());
    let target_arg = target.to_string_lossy().into_owned();

    for attempt in 0..2 {
        let result = run_libra_command(
            &["init", "--vault", "false", &template_arg, &target_arg],
            root.path(),
        );
        assert_cli_success(&result, &format!("symlinked target attempt {attempt}"));
        assert!(template.join("repo/.libra/sibling.txt").exists());
        assert!(
            !template.join("repo/.libra/repo").exists(),
            "a target reached through a symlink must not copy itself into .libra"
        );
    }
}

#[test]
fn test_init_template_dotdot_target_skips_self_copy() {
    let root = tempdir().unwrap();
    let template = root.path().join("source");
    fs::create_dir(&template).unwrap();
    fs::create_dir(template.join("carrier")).unwrap();
    fs::write(template.join("sibling.txt"), "sibling\n").unwrap();
    let target = template.join("carrier/../repo");
    let template_arg = format!("--template={}", template.display());
    let target_arg = target.to_string_lossy().into_owned();

    let result = run_libra_command(
        &["init", "--vault", "false", &template_arg, &target_arg],
        root.path(),
    );
    assert_cli_success(&result, "target with parent traversal");
    assert!(template.join("repo/.libra/sibling.txt").exists());
    assert!(
        !template.join("repo/.libra/repo").exists(),
        "a target reached through .. must not copy itself into .libra"
    );
}

#[cfg(unix)]
#[test]
fn test_init_non_directory_parent_component_refuses_before_writing() {
    for bare in [false, true] {
        for target in ["regular-file/..", "regular-file/child", "link-to-file/.."] {
            let root = tempdir().unwrap();
            let file = root.path().join("regular-file");
            fs::write(&file, "user data\n").unwrap();
            std::os::unix::fs::symlink(&file, root.path().join("link-to-file")).unwrap();

            let mut args = vec!["--json", "init", "--vault", "false", "-q"];
            if bare {
                args.push("--bare");
            }
            args.push(target);
            let result = run_libra_command(&args, root.path());
            assert_eq!(result.status.code(), Some(128), "{target}: {result:?}");
            let (_human, report) = super::parse_cli_error_stderr(&result.stderr);
            assert_eq!(report.error_code, "LBR-REPO-002", "{target}: {result:?}");
            assert!(report.message.contains("not a directory"));
            for path in [".libra", "libra.db", "HEAD", "objects"] {
                assert!(
                    !root.path().join(path).exists(),
                    "{path} was created for invalid target {target}"
                );
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), "user data\n");
        }
    }
}

#[test]
fn test_init_missing_parent_alias_uses_actual_storage_for_postcheck() {
    let root = tempdir().unwrap();
    let result = run_libra_command(
        &[
            "init",
            "--vault",
            "false",
            "--object-format",
            "sha256",
            "-q",
            "missing/..",
        ],
        root.path(),
    );
    assert_cli_success(&result, "normalized init target");
    assert!(repo_storage_db_path(&root.path().join(".libra")).exists());
    assert!(!root.path().join("missing").exists());
    let status = run_libra_command(&["status", "--short"], root.path());
    assert_cli_success(&status, "status after normalized init target");
    let object_format = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        root.path(),
    );
    assert_cli_success(&object_format, "object format after normalized init target");
    assert_eq!(
        String::from_utf8_lossy(&object_format.stdout).trim(),
        "sha256"
    );
}

#[test]
fn test_init_template_inside_storage_is_refused_before_reinit_writes() {
    let root = tempdir().unwrap();
    let repo = root.path().join("repo");
    let target_arg = repo.to_string_lossy().into_owned();
    let first = run_libra_command(&["init", "--vault", "false", &target_arg], root.path());
    assert_cli_success(&first, "initial repository");

    let template = repo.join(".libra/template");
    fs::create_dir_all(template.join("template")).unwrap();
    fs::write(template.join("sibling.txt"), "sibling\n").unwrap();
    let template_arg = format!("--template={}", template.display());
    let result = run_libra_command(&["init", &template_arg, &target_arg], root.path());
    assert_eq!(result.status.code(), Some(129));
    let (_human, report) = super::parse_cli_error_stderr(&result.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report
            .message
            .contains("inside the target storage directory")
    );
    assert!(
        !template.join("template/template").exists(),
        "rejected template must not start a recursive copy"
    );
}

#[cfg(unix)]
#[test]
fn test_init_bare_template_alias_with_missing_parent_keeps_existing_data() {
    let root = tempdir().unwrap();
    let template = root.path().join("template");
    fs::create_dir(&template).unwrap();
    let sentinel = template.join("must-survive.txt");
    fs::write(&sentinel, "owned data\n").unwrap();
    let alias = root.path().join("alias");
    std::os::unix::fs::symlink(root.path(), &alias).unwrap();
    let target = alias.join("missing/../template");
    let template_arg = format!("--template={}", template.display());
    let target_arg = target.to_string_lossy().into_owned();

    let result = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            &template_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert_eq!(result.status.code(), Some(129));
    let (_human, report) = super::parse_cli_error_stderr(&result.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        sentinel.exists(),
        "the rejected target must remain untouched"
    );
    assert!(
        !root.path().join("missing").exists(),
        "the self-template refusal must happen before parent creation"
    );
}

#[cfg(unix)]
#[test]
fn test_init_template_rejects_symlinked_storage_before_copy() {
    let root = tempdir().unwrap();
    let template = root.path().join("source");
    fs::create_dir(&template).unwrap();
    fs::write(template.join("sibling.txt"), "sibling\n").unwrap();
    let repo = template.join("repo");
    let repo_arg = repo.to_string_lossy().into_owned();
    let first = run_libra_command(&["init", "--vault", "false", &repo_arg], root.path());
    assert_cli_success(&first, "initial repository");
    let store = template.join("store");
    fs::rename(repo.join(".libra"), &store).unwrap();
    std::os::unix::fs::symlink(&store, repo.join(".libra")).unwrap();
    let template_arg = format!("--template={}", template.display());

    let result = run_libra_command(&["init", &template_arg, &repo_arg], root.path());
    assert_eq!(result.status.code(), Some(128));
    let (_human, report) = super::parse_cli_error_stderr(&result.stderr);
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert!(
        repo_storage_db_path(&store).exists(),
        "existing storage is untouched"
    );
    assert!(
        !store.join("store").exists(),
        "storage must not copy itself"
    );
    assert!(!store.join("repo").exists(), "target must not be copied");
}

#[cfg(unix)]
#[test]
fn test_init_bare_layout_failure_does_not_delete_preexisting_target() {
    let root = tempdir().unwrap();
    let target = root.path().join("existing-bare");
    fs::create_dir(&target).unwrap();
    let sentinel = target.join("must-survive.txt");
    fs::write(&sentinel, "owned data\n").unwrap();
    let template = root.path().join("template");
    fs::create_dir(&template).unwrap();
    let directory = root.path().join("source-directory");
    fs::create_dir(&directory).unwrap();
    std::os::unix::fs::symlink(&directory, template.join("directory-link")).unwrap();
    let template_arg = format!("--template={}", template.display());
    let target_arg = target.to_string_lossy().into_owned();

    let result = run_libra_command(
        &[
            "init",
            "--bare",
            "--vault",
            "false",
            &template_arg,
            &target_arg,
        ],
        root.path(),
    );
    assert!(!result.status.success(), "directory symlink copy must fail");
    assert!(
        sentinel.exists(),
        "failed init must not delete an existing target"
    );
}

/// Count directories named `name` below `root` (not counting `root` itself) —
/// used to prove the target is never copied into its own storage root.
fn count_directories_named(root: &std::path::Path, name: &str) -> usize {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if entry.file_name().to_string_lossy() == name {
                total += 1;
            }
            stack.push(entry.path());
        }
    }
    total
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #473 IN-04: --shared parsing and persistence (M-SPARSE P1..P8)
// ─────────────────────────────────────────────────────────────────────────────

/// IN-04 (M-SPARSE P1..P8): comprehensive matrix for --shared parsing,
/// persistence, legacy value compatibility, and cascading config.
#[test]
fn test_init_shared_mode_parse_matrix() {
    let root = tempdir().unwrap();

    // P1: `init --shared repo` without value -> group mode, repo directory parameter, persists "1".
    let p1_dir = root.path().join("p1_dir");
    fs::create_dir_all(&p1_dir).unwrap();
    let out = run_libra_command(
        &["init", "--vault", "false", "--shared", "repo_p1"],
        &p1_dir,
    );
    assert_cli_success(&out, "init --shared repo_p1");
    let repo_p1 = p1_dir.join("repo_p1");
    assert!(repo_storage_db_path(&repo_p1.join(".libra")).exists());
    let cfg = run_libra_command(
        &["config", "--local", "--get", "core.sharedRepository"],
        &repo_p1,
    );
    assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "1");

    // P2: --shared=umask, --shared=false, --shared=0 -> no chmod, does not persist core.sharedRepository;
    // reinit removes existing value.
    for val in ["umask", "false", "0"] {
        let repo = root.path().join(format!("repo_p2_{val}"));
        fs::create_dir_all(&repo).unwrap();
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={val}")],
            &repo,
        );
        assert_cli_success(&out, &format!("init --shared={val}"));
        let cfg = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "");

        // Seed core.sharedRepository=1, then reinit with --shared={val} -> removes it.
        let set = run_libra_command(&["config", "--local", "core.sharedRepository", "1"], &repo);
        assert_cli_success(&set, "seed core.sharedRepository");
        let reinit = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={val}")],
            &repo,
        );
        assert_cli_success(&reinit, &format!("reinit --shared={val}"));
        let cfg2 = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg2.stdout).trim(), "");
    }

    // P3: group / true / 1 -> persists "1"; all / world / everybody / 2 -> persists "2"
    for val in ["group", "true", "1"] {
        let repo = root.path().join(format!("repo_p3_{val}"));
        fs::create_dir_all(&repo).unwrap();
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={val}")],
            &repo,
        );
        assert_cli_success(&out, &format!("init --shared={val}"));
        let cfg = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "1");
    }
    for val in ["all", "world", "everybody", "2"] {
        let repo = root.path().join(format!("repo_p3_{val}"));
        fs::create_dir_all(&repo).unwrap();
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={val}")],
            &repo,
        );
        assert_cli_success(&out, &format!("init --shared={val}"));
        let cfg = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "2");
    }

    // P4: 0660, 0640, 0600, 0664, 0775 -> saves masked 0660, 0640, 0600, 0664, 0664
    let octal_cases = [
        ("0660", "0660"),
        ("0640", "0640"),
        ("0600", "0600"),
        ("0664", "0664"),
        ("0775", "0664"),
    ];
    for (input, expected) in octal_cases {
        let repo = root.path().join(format!("repo_p4_{input}"));
        fs::create_dir_all(&repo).unwrap();
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={input}")],
            &repo,
        );
        assert_cli_success(&out, &format!("init --shared={input}"));
        let cfg = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), expected);
    }

    // P5: 0400, 0200 -> 129 LBR-CLI-002, file owner must have read and write permissions, zero writes
    for input in ["0400", "0200"] {
        let repo = root.path().join(format!("repo_p5_{input}"));
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={input}")],
            &repo,
        );
        assert_eq!(out.status.code(), Some(129));
        let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-CLI-002");
        assert!(
            report
                .message
                .contains("file owner must have read and write permissions"),
            "expected owner permission message: {}",
            report.message
        );
        assert!(!repo.join(".libra").exists(), "zero write on refusal");
    }

    // P6: bogus -> 129 LBR-CLI-002
    let repo_bogus = root.path().join("repo_p6_bogus");
    let out = run_libra_command(&["init", "--vault", "false", "--shared=bogus"], &repo_bogus);
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        !repo_bogus.join(".libra").exists(),
        "zero write on bogus shared mode"
    );

    // P7: Legacy values in core.sharedRepository (group, all, 0775) rewritten on reinit
    let legacy_cases = [("group", "1"), ("all", "2"), ("0775", "0664")];
    for (legacy_val, rewritten_val) in legacy_cases {
        let repo = root.path().join(format!("repo_p7_{legacy_val}"));
        fs::create_dir_all(&repo).unwrap();
        assert_cli_success(
            &run_libra_command(&["init", "--vault", "false"], &repo),
            "initial init",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "--local", "core.sharedRepository", legacy_val],
                &repo,
            ),
            "seed legacy config",
        );
        // Reinit without explicit --shared rewrites legacy value to Git format
        let reinit = run_libra_command(&["init", "--vault", "false"], &repo);
        assert_cli_success(&reinit, "reinit legacy value");
        let cfg = run_libra_command(
            &["config", "--local", "--get", "core.sharedRepository"],
            &repo,
        );
        assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), rewritten_val);
    }

    // P8: cascaded global core.sharedRepository=group when --shared is omitted
    let p8_dir = root.path().join("p8_dir");
    fs::create_dir_all(&p8_dir).unwrap();
    assert_cli_success(
        &run_libra_command(
            &["config", "--global", "core.sharedRepository", "group"],
            &p8_dir,
        ),
        "set global core.sharedRepository",
    );
    let p8_repo = p8_dir.join("repo_p8");
    let out = run_libra_command(&["init", "--vault", "false", "repo_p8"], &p8_dir);
    assert_cli_success(&out, "init with cascaded global sharedRepository");
    let cfg = run_libra_command(
        &["config", "--local", "--get", "core.sharedRepository"],
        &p8_repo,
    );
    assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "1");
}

/// IN-04: Git t1301 test case: git init --shared=all persists 2.
#[test]
fn test_t1301_shared_all_persists_2() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let out = run_libra_command(&["init", "--vault", "false", "--shared=all"], &repo);
    assert_cli_success(&out, "init --shared=all");
    let cfg = run_libra_command(
        &["config", "--local", "--get", "core.sharedRepository"],
        &repo,
    );
    assert_eq!(String::from_utf8_lossy(&cfg.stdout).trim(), "2");
}

/// IN-04: Git t1301 test case: git init --shared=0400 fails because file owner must have read and write permissions.
#[test]
fn test_t1301_shared_0400_rejected() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    let out = run_libra_command(&["init", "--vault", "false", "--shared=0400"], &repo);
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        report
            .message
            .contains("file owner must have read and write permissions")
    );
    assert!(!repo.join(".libra").exists());
}

/// IN-05 (M-SPERM Q1..Q7): permission calculation and initial application matrix.
#[cfg(unix)]
#[test]
fn test_init_shared_permission_matrix() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();

    // Q1: --shared=group: directories 2775, files 0664, hooks 0775, no files with setgid
    let repo_group = temp.path().join("repo_group");
    let out = run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo_group);
    assert_cli_success(&out, "init --shared=group");
    let meta_root = fs::metadata(repo_group.join(".libra")).unwrap();
    assert_eq!(
        meta_root.permissions().mode() & 0o7777,
        0o2775,
        ".libra dir mode"
    );
    let meta_info = fs::metadata(repo_group.join(".libra/info")).unwrap();
    assert_eq!(
        meta_info.permissions().mode() & 0o7777,
        0o2775,
        ".libra/info dir mode"
    );
    let meta_exclude = fs::metadata(repo_group.join(".libra/info/exclude")).unwrap();
    assert_eq!(
        meta_exclude.permissions().mode() & 0o7777,
        0o664,
        "exclude file mode"
    );
    assert_eq!(
        meta_exclude.permissions().mode() & 0o2000,
        0,
        "file must not carry setgid"
    );
    if let Ok(meta_hook) = fs::metadata(repo_group.join(".libra/hooks/pre-commit.sh")) {
        assert_eq!(
            meta_hook.permissions().mode() & 0o7777,
            0o775,
            "hook script mode"
        );
    }

    // Q2: --shared=all: directory 2775, files 0664, no world-writable path
    let repo_all = temp.path().join("repo_all");
    let out = run_libra_command(&["init", "--vault", "false", "--shared=all"], &repo_all);
    assert_cli_success(&out, "init --shared=all");
    let meta_all_root = fs::metadata(repo_all.join(".libra")).unwrap();
    assert_eq!(
        meta_all_root.permissions().mode() & 0o7777,
        0o2775,
        ".libra all mode"
    );
    let meta_all_exclude = fs::metadata(repo_all.join(".libra/info/exclude")).unwrap();
    assert_eq!(
        meta_all_exclude.permissions().mode() & 0o7777,
        0o664,
        "exclude file mode for all"
    );
    for entry in walkdir::WalkDir::new(repo_all.join(".libra")) {
        let entry = entry.unwrap();
        let mode = fs::symlink_metadata(entry.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(
            mode & 0o002,
            0,
            "path {} must not be world-writable",
            entry.path().display()
        );
    }

    // Q3: 0660 -> 2770/0660, 0640 -> 2750/0640, 0600 -> 0700/0600
    let numeric_cases = [
        ("0660", 0o2770, 0o660),
        ("0640", 0o2750, 0o640),
        ("0600", 0o700, 0o600),
    ];
    for (mode_str, expected_dir, expected_file) in numeric_cases {
        let repo_num = temp.path().join(format!("repo_num_{mode_str}"));
        let out = run_libra_command(
            &["init", "--vault", "false", &format!("--shared={mode_str}")],
            &repo_num,
        );
        assert_cli_success(&out, &format!("init --shared={mode_str}"));
        let dir_mode = fs::metadata(repo_num.join(".libra"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(dir_mode, expected_dir, "directory mode for {mode_str}");
        let file_mode = fs::metadata(repo_num.join(".libra/info/exclude"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(file_mode, expected_file, "file mode for {mode_str}");
    }

    // Q4: Vault database and sidecars stay un-widened under any shared mode
    let repo_vault = temp.path().join("repo_vault");
    let out = run_libra_command(&["init"], &repo_vault);
    assert_cli_success(&out, "init with vault");
    let vault_mode_before = fs::metadata(repo_vault.join(".libra/vault.db"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let out = run_libra_command(&["init", "--shared=all"], &repo_vault);
    assert_cli_success(&out, "init --shared=all with vault");
    let vault_mode_after = fs::metadata(repo_vault.join(".libra/vault.db"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        vault_mode_after, vault_mode_before,
        "vault.db must not be widened"
    );

    // Q6: reinit recalculates permissions and does not widen vault
    let out = run_libra_command(&["init", "--shared=0640"], &repo_vault);
    assert_cli_success(&out, "reinit --shared=0640 with vault");
    let dir_mode = fs::metadata(repo_vault.join(".libra"))
        .unwrap()
        .permissions()
        .mode()
        & 0o7777;
    assert_eq!(dir_mode, 0o2750, "reinit directory mode");
    let vault_mode_reinit = fs::metadata(repo_vault.join(".libra/vault.db"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        vault_mode_reinit, vault_mode_before,
        "vault.db must remain un-widened on reinit"
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// Issue #473 IN-12: t0001 ports and verified-ok regression guards
// ─────────────────────────────────────────────────────────────────────────────

/// Upstream t0001:34, :112, :162 — plain, plain-bare, and reinit.
#[test]
fn test_t0001_plain_bare_reinit_ports() {
    let temp = tempdir().unwrap();

    // t0001:34 'plain'
    let plain = temp.path().join("plain");
    let out = run_libra_command(&["init", "--vault", "false", "plain"], temp.path());
    assert_cli_success(&out, "init plain");
    assert!(repo_storage_db_path(&plain.join(".libra")).exists());
    let bare_cfg = run_libra_command(&["config", "--local", "--get", "core.bare"], &plain);
    assert_eq!(String::from_utf8_lossy(&bare_cfg.stdout).trim(), "false");

    // t0001:112 'plain bare'
    let bare = temp.path().join("plain-bare");
    let out = run_libra_command(
        &["init", "--bare", "--vault", "false", "plain-bare"],
        temp.path(),
    );
    assert_cli_success(&out, "init plain bare");
    assert!(repo_storage_db_path(&bare).exists());
    let bare_cfg = run_libra_command(&["config", "--local", "--get", "core.bare"], &bare);
    assert_eq!(String::from_utf8_lossy(&bare_cfg.stdout).trim(), "true");

    // t0001:162 'reinit'
    let again = temp.path().join("again");
    fs::create_dir_all(&again).unwrap();
    let out1 = run_libra_command(&["init", "--vault", "false", "-b", "initial"], &again);
    assert_cli_success(&out1, "first init");
    assert!(String::from_utf8_lossy(&out1.stdout).contains("Initialized empty"));

    let out2 = run_libra_command(&["init", "--vault", "false"], &again);
    assert_cli_success(&out2, "reinit");
    assert!(String::from_utf8_lossy(&out2.stdout).contains("Reinitialized existing"));
}

/// Upstream t0001:237, :243, :249, :256, :263 — directory creation matrix.
#[test]
fn test_t0001_directory_creation_ports() {
    let temp = tempdir().unwrap();

    // :237 'init creates a new directory'
    let newdir1 = temp.path().join("newdir1");
    let out = run_libra_command(&["init", "--vault", "false", "newdir1"], temp.path());
    assert_cli_success(&out, "init newdir1");
    assert!(repo_storage_db_path(&newdir1.join(".libra")).exists());

    // :243 'init creates a new bare directory'
    let newdir2 = temp.path().join("newdir2");
    let out = run_libra_command(
        &["init", "--bare", "--vault", "false", "newdir2"],
        temp.path(),
    );
    assert_cli_success(&out, "init bare newdir2");
    assert!(repo_storage_db_path(&newdir2).exists());

    // :249 'init recreates a directory'
    let newdir3 = temp.path().join("newdir3");
    fs::create_dir_all(&newdir3).unwrap();
    let out = run_libra_command(&["init", "--vault", "false", "newdir3"], temp.path());
    assert_cli_success(&out, "init recreates newdir3");
    assert!(repo_storage_db_path(&newdir3.join(".libra")).exists());

    // :256 'init recreates a new bare directory'
    let newdir4 = temp.path().join("newdir4");
    fs::create_dir_all(&newdir4).unwrap();
    let out = run_libra_command(
        &["init", "--bare", "--vault", "false", "newdir4"],
        temp.path(),
    );
    assert_cli_success(&out, "init recreates bare newdir4");
    assert!(repo_storage_db_path(&newdir4).exists());

    // :263 'init creates a new deep directory'
    let deep = temp.path().join("deep/a/b/c");
    let out = run_libra_command(&["init", "--vault", "false", "deep/a/b/c"], temp.path());
    assert_cli_success(&out, "init deep directory");
    assert!(repo_storage_db_path(&deep.join(".libra")).exists());
}

/// Upstream t0001:855, :890, :913 — initial branch configuration ports.
#[test]
fn test_t0001_initial_branch_ports() {
    let temp = tempdir().unwrap();

    // :855 '--initial-branch'
    let repo_hello = temp.path().join("repo_hello");
    let out = run_libra_command(
        &["init", "--vault", "false", "--initial-branch=hello"],
        &repo_hello,
    );
    assert_cli_success(&out, "init --initial-branch=hello");
    let branch = run_libra_command(&["branch", "--show-current"], &repo_hello);
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "hello");

    // Re-initializing does not change the branch name and warns
    let reinit = run_libra_command(
        &["init", "--vault", "false", "--initial-branch=ignore"],
        &repo_hello,
    );
    assert_cli_success(&reinit, "reinit with different initial-branch");
    let stderr = String::from_utf8_lossy(&reinit.stderr);
    assert!(
        stderr.contains("re-init: ignored --initial-branch=ignore"),
        "{stderr}"
    );
    let branch_after = run_libra_command(&["branch", "--show-current"], &repo_hello);
    assert_eq!(
        String::from_utf8_lossy(&branch_after.stdout).trim(),
        "hello"
    );

    // :890 'default branch name' is main
    let repo_def = temp.path().join("repo_def");
    let out = run_libra_command(&["init", "--vault", "false"], &repo_def);
    assert_cli_success(&out, "init default branch");
    let branch_def = run_libra_command(&["branch", "--show-current"], &repo_def);
    assert_eq!(String::from_utf8_lossy(&branch_def.stdout).trim(), "main");

    // :913 'invalid default branch name' fails with 129
    let repo_bad = temp.path().join("repo_bad");
    let out = run_libra_command(
        &["init", "--vault", "false", "--initial-branch=with space"],
        &repo_bad,
    );
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

/// Issue #473 items 4–6 verified ok regression guards:
/// - Item 4: --shared=group directory 2775, file 0664, no file with setgid.
/// - Item 5: nested init in a subfolder initializes independently.
/// - Item 6: template top-up preserves customized files, refuses symlink destination.
#[cfg(unix)]
#[test]
fn test_init_issue473_verified_ok_guards() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();

    // Item 4: --shared=group directory 2775, file 0664, file has no setgid
    let repo_item4 = temp.path().join("repo_item4");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo_item4),
        "init group",
    );
    let dot_libra = repo_item4.join(".libra");
    let dir_mode = fs::metadata(&dot_libra).unwrap().permissions().mode() & 0o7777;
    assert_eq!(dir_mode, 0o2775, ".libra directory must be 2775");

    let exclude_file = dot_libra.join("info/exclude");
    let file_mode = fs::metadata(&exclude_file).unwrap().permissions().mode() & 0o7777;
    assert_eq!(file_mode, 0o664, "exclude file must be 0664");
    assert_eq!(file_mode & 0o2000, 0, "file must not carry setgid");

    // Item 5: nested init
    let nested_sub = repo_item4.join("sub/nested");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "sub/nested"], &repo_item4),
        "nested init",
    );
    assert!(repo_storage_db_path(&nested_sub.join(".libra")).exists());
    assert!(repo_storage_db_path(&repo_item4.join(".libra")).exists());

    // Item 6: template top-up preserves customized file, refuses symlink target
    let custom_exclude = repo_item4.join(".libra/info/exclude");
    fs::write(&custom_exclude, "custom content\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo_item4),
        "reinit top-up",
    );
    assert_eq!(
        fs::read_to_string(&custom_exclude).unwrap(),
        "custom content\n",
        "customized file must be preserved by top-up"
    );
}

#[test]
#[serial(cwd)]
fn reinit_ignored_initial_branch_warning() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false", "-b", "main"], &repo),
        "init",
    );
    let reinit = run_libra_command(&["init", "--vault=false", "-b", "foo"], &repo);
    assert_cli_success(&reinit, "reinit");
    let stderr = String::from_utf8_lossy(&reinit.stderr);
    assert!(
        stderr.contains("warning: re-init: ignored --initial-branch=foo"),
        "{stderr}"
    );
    let branch = run_libra_command(&["branch", "--show-current"], &repo);
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "main");
}

fn relative_entries(root: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            out.push(
                path.strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned(),
            );
            if path.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out.sort();
    out
}

#[test]
fn missing_template_warns_and_succeeds() {
    let root = tempdir().unwrap();
    let missing = root.path().join("missing");
    let repo = root.path().join("repo");
    let out = run_libra_command(
        &[
            "init",
            &format!("--template={}", missing.display()),
            repo.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&out, "missing template init");
    assert!(String::from_utf8_lossy(&out.stderr).contains(&format!(
        "warning: templates not found in {}",
        missing.display()
    )));

    let plain = root.path().join("plain");
    assert_cli_success(
        &run_libra_command(
            &["init", "--template=", plain.to_str().unwrap()],
            root.path(),
        ),
        "plain init",
    );
    assert_eq!(
        relative_entries(&repo.join(".libra")),
        relative_entries(&plain.join(".libra"))
    );
    assert_cli_success(
        &run_libra_command(&["status"], &repo),
        "open missing-template repo",
    );

    let long_name = "x".repeat(10_001);
    let long_template = root.path().join(&long_name);
    let long_repo = root.path().join("long-repo");
    let out = run_libra_command(
        &[
            "init",
            &format!("--template={}", long_template.display()),
            long_repo.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&out, "long template init");
    assert!(String::from_utf8_lossy(&out.stderr).contains(&format!(
        "warning: templates not found in {}",
        long_template.display()
    )));
    assert_eq!(
        relative_entries(&long_repo.join(".libra")),
        relative_entries(&plain.join(".libra"))
    );
    assert_cli_success(
        &run_libra_command(&["status"], &long_repo),
        "open long-template repo",
    );
}

#[test]
fn global_dash_c_directory() {
    let root = tempdir().unwrap();
    let repo = root.path().join("r");
    super::init_repo_via_cli(&repo);
    fs::write(repo.join("u.txt"), "u\n").unwrap();
    fs::write(repo.join("-C"), "-C\n").unwrap();
    let baseline = run_libra_command(&["status", "--short"], &repo);
    assert_cli_success(&baseline, "baseline status");
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();

    let split = run_libra_command(
        &["-C", repo.to_str().unwrap(), "status", "--short"],
        &outside,
    );
    assert_cli_success(&split, "-C split");
    assert_eq!(split.stdout, baseline.stdout);

    let joined = format!("-C{}", repo.display());
    let attached = run_libra_command(&[&joined, "status", "--short"], &outside);
    assert_cli_success(&attached, "-C attached");
    assert_eq!(attached.stdout, baseline.stdout);

    let late = run_libra_command(
        &[
            "--no-pager",
            "--color=never",
            "--max-connections",
            "8",
            "-C",
            repo.to_str().unwrap(),
            "status",
            "--short",
        ],
        &outside,
    );
    assert_cli_success(&late, "late -C after global flags");
    assert_eq!(late.stdout, baseline.stdout);

    let empty = run_libra_command(&["-C", "", "status", "--short"], &repo);
    assert_cli_success(&empty, "-C empty stays put");
    assert_eq!(empty.stdout, baseline.stdout);

    let missing_value = run_libra_command(&["-C"], &outside);
    assert_ne!(missing_value.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_value.stderr).contains("LBR-CLI-002"));

    let missing_dir = run_libra_command(&["-C", "does-not-exist", "status"], &outside);
    assert_ne!(missing_dir.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_dir.stderr).contains("LBR-IO-001"));
}

#[test]
fn global_bare_init() {
    let root = tempdir().unwrap();
    let b1 = root.path().join("b1");
    let b2 = root.path().join("b2");
    assert_cli_success(
        &run_libra_command(&["--bare", "init", b1.to_str().unwrap()], root.path()),
        "global bare init",
    );
    assert_cli_success(
        &run_libra_command(&["init", "--bare", b2.to_str().unwrap()], root.path()),
        "subcommand bare init",
    );
    let names = |path: &Path| {
        let mut names: Vec<String> = fs::read_dir(path)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(&b1), names(&b2));
    let bare = run_libra_command(
        &["-C", b1.to_str().unwrap(), "config", "get", "core.bare"],
        root.path(),
    );
    assert_cli_success(&bare, "core.bare");
    assert_eq!(String::from_utf8_lossy(&bare.stdout).trim(), "true");

    let nonbare = root.path().join("r");
    super::init_repo_via_cli(&nonbare);
    let storage = nonbare.join(".libra");
    let inside = run_libra_command(&["--bare", "rev-parse", "--is-bare-repository"], &storage);
    assert_cli_success(&inside, "bare rev-parse");
    assert_eq!(String::from_utf8_lossy(&inside.stdout).trim(), "true");

    let root_status = run_libra_command(&["--bare", "status"], &nonbare);
    assert_ne!(root_status.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&root_status.stderr).contains("LBR-REPO-001"));

    let storage_status = run_libra_command(&["--bare", "status"], &storage);
    assert_ne!(storage_status.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&storage_status.stderr).contains("LBR-REPO-003"));
}

#[test]
fn global_dash_c_interleaves_with_global_flags() {
    let root = tempdir().unwrap();
    let repo = root.path().join("r");
    super::init_repo_via_cli(&repo);
    fs::write(repo.join("u.txt"), "u\n").unwrap();
    fs::create_dir(repo.join("sub")).unwrap();
    let outside = root.path().join("outside");
    fs::create_dir(&outside).unwrap();
    let baseline = run_libra_command(&["status", "--short"], &repo);

    let json_args = ["--json", "-C", repo.to_str().unwrap(), "status", "--short"];
    let json = run_libra_command(&json_args, &outside);
    assert_cli_success(&json, "json with late -C");
    let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("JSON status");
    assert!(
        String::from_utf8_lossy(&json.stdout).contains("u.txt"),
        "{value}"
    );

    for args in [
        vec![
            "--progress",
            "text",
            "-C",
            repo.to_str().unwrap(),
            "status",
            "--short",
        ],
        vec![
            "--progress=text",
            "-C",
            repo.to_str().unwrap(),
            "status",
            "--short",
        ],
    ] {
        let out = run_libra_command(&args, &outside);
        assert_cli_success(&out, "progress with -C");
        assert_eq!(out.stdout, baseline.stdout);
    }

    let missing_progress = run_libra_command(
        &["--progress", "-C", repo.to_str().unwrap(), "status"],
        &outside,
    );
    assert_ne!(missing_progress.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&missing_progress.stderr).contains("LBR-CLI-002"));

    let repeated = run_libra_command(
        &[
            "-C",
            repo.to_str().unwrap(),
            "-C",
            "sub",
            "status",
            "--short",
        ],
        &outside,
    );
    assert_cli_success(&repeated, "repeated -C");

    let after_dash = run_libra_command(&["status", "--", "--json"], &outside);
    assert_ne!(after_dash.status.code(), Some(0));
    let stderr = String::from_utf8_lossy(&after_dash.stderr);
    assert!(stderr.contains("Error-Code:"), "{stderr}");
}

#[test]
fn repositoryformatversion_and_extensions_validation() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.repositoryformatversion", "2"], p),
        "set version 2",
    );
    let status = run_libra_command(&["status"], p);
    assert_ne!(status.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&status.stderr).contains("LBR-REPO-002"));
    let count = run_libra_command(&["count-objects"], p);
    assert_ne!(count.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&count.stderr).contains("LBR-REPO-002"));
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.repositoryformatversion", "0"], p),
        "repair version",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "status after repair");

    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.objectformat", "sha1"], p),
        "set v0 extension",
    );
    let status = run_libra_command(&["status"], p);
    assert_ne!(status.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&status.stderr)
            .contains("repo version is 0, but v1-only extension found")
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "extensions.objectformat"], p),
        "unset v0 extension",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "status after unset");

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.repositoryformatversion", "1"], p),
        "set version 1",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.nosuchext", "x"], p),
        "set unsupported extension",
    );
    let status = run_libra_command(&["status"], p);
    assert_ne!(status.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&status.stderr).contains("LBR-REPO-002"));
    assert_cli_success(
        &run_libra_command(&["config", "unset", "extensions.nosuchext"], p),
        "unset unsupported extension",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "status after ext unset");
}

#[test]
fn refstorage_extension_validation() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.refstorage", "files"], p),
        "v0 refstorage",
    );
    let out = run_libra_command(&["status"], p);
    assert_ne!(out.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("repo version is 0, but v1-only extension found")
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "extensions.refstorage"], p),
        "unset v0",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "after unset");

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.repositoryformatversion", "1"], p),
        "v1",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.refstorage", "files"], p),
        "files",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "v1 files");

    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.refstorage", "reftable"], p),
        "reftable",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "v1 reftable status");
    assert_cli_success(
        &run_libra_command(&["count-objects"], p),
        "v1 reftable count-objects",
    );
    assert_cli_success(
        &run_libra_command(&["config", "unset", "extensions.refstorage"], p),
        "unset reftable",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "after reftable unset");

    let bogus = run_libra_command(&["config", "set", "extensions.refstorage", "bogus"], p);
    assert_eq!(bogus.status.code(), Some(128));
    let bogus_stderr = String::from_utf8_lossy(&bogus.stderr);
    assert!(
        bogus_stderr.contains("invalid value for 'extensions.refstorage': 'bogus'"),
        "expected write-time invalid refstorage rejection, got: {bogus_stderr}"
    );
    assert_cli_success(
        &run_libra_command(&["status"], p),
        "status remains clean after rejected bogus refstorage write",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.refstorage", "files"], p),
        "set files",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "after files");
}

#[test]
fn objectformat_extension_value_validation() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.repositoryformatversion", "1"], p),
        "v1",
    );
    let garbage = run_libra_command(&["config", "set", "extensions.objectformat", "garbage"], p);
    assert_eq!(garbage.status.code(), Some(128));
    let garbage_stderr = String::from_utf8_lossy(&garbage.stderr);
    assert!(
        garbage_stderr.contains("invalid value for 'extensions.objectformat': 'garbage'"),
        "expected write-time invalid objectformat rejection, got: {garbage_stderr}"
    );
    assert_cli_success(
        &run_libra_command(&["status"], p),
        "status remains clean after rejected garbage write",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "extensions.objectformat", "sha1"], p),
        "set matching sha1",
    );
    assert_cli_success(&run_libra_command(&["status"], p), "after sha1 set");

    let root = tempdir().unwrap();
    let sha256 = root.path().join("s256");
    assert_cli_success(
        &run_libra_command(
            &["init", "--object-format=sha256", sha256.to_str().unwrap()],
            root.path(),
        ),
        "sha256 init",
    );
    super::configure_identity_via_cli(&sha256);
    let mismatch = run_libra_command(
        &["config", "set", "extensions.objectformat", "sha1"],
        &sha256,
    );
    assert_eq!(mismatch.status.code(), Some(128));
    let mismatch_stderr = String::from_utf8_lossy(&mismatch.stderr);
    assert!(
        mismatch_stderr.contains("does not match core.objectformat 'sha256'"),
        "expected mismatch rejection on write, got: {mismatch_stderr}"
    );
    assert_cli_success(
        &run_libra_command(&["status"], &sha256),
        "sha256 repo stays valid after rejected mismatch write",
    );

    let blake = root.path().join("b3");
    assert_cli_success(
        &run_libra_command(
            &["init", "--object-format=blake3", blake.to_str().unwrap()],
            root.path(),
        ),
        "blake init",
    );
    super::configure_identity_via_cli(&blake);
    assert_cli_success(&run_libra_command(&["status"], &blake), "blake consistent");
}

/// IN-06 (M-SLATER L7): `create_database` config read failure surfaces `LBR-IO-001`.
#[test]
fn test_shared_repo_config_read_failure_is_reported() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l7");
    let out = super::run_libra_command_with_env(
        &["init", "--vault", "false", "--shared=group"],
        &repo,
        &[("LIBRA_TEST_SHARED_PERM_FAIL", "config-read")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on config read failure, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-001");
    assert!(
        report.message.contains("core.sharedRepository"),
        "expected config-read path context, got: {}",
        report.message
    );
}

/// IN-06 (M-SLATER L8): pack chmod failure surfaces `LBR-IO-002`.
#[cfg(unix)]
#[test]
fn test_shared_repo_pack_chmod_failure_is_io_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l8");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo),
        "init group repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("f.txt"), "pack payload\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );

    let out = super::run_libra_command_with_env(
        &["repack", "-a"],
        &repo,
        &[("LIBRA_TEST_SHARED_PERM_FAIL", "pack-chmod")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on pack chmod failure, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        report.message.contains("shared permissions"),
        "expected path-contextual chmod message, got: {}",
        report.message
    );

    // Permission failure must happen BEFORE publishing either `.pack` or `.idx`.
    let pack_dir = repo.join(".libra/objects/pack");
    if pack_dir.exists() {
        let published: Vec<_> = fs::read_dir(&pack_dir)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| {
                matches!(
                    entry.path().extension().and_then(|ext| ext.to_str()),
                    Some("pack" | "idx")
                )
            })
            .map(|entry| entry.path())
            .collect();
        assert!(
            published.is_empty(),
            "pack-chmod failure must not leave any published .pack or .idx files behind, found: {published:?}"
        );
    }

    // Without the failpoint, repack succeeds and publishes both files with 0444.
    use std::os::unix::fs::PermissionsExt;
    assert_cli_success(
        &run_libra_command(&["repack", "-a"], &repo),
        "repack without failpoint",
    );
    let published: Vec<_> = fs::read_dir(&pack_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            matches!(
                entry.path().extension().and_then(|ext| ext.to_str()),
                Some("pack" | "idx")
            )
        })
        .map(|entry| entry.path())
        .collect();
    assert_eq!(
        published.len(),
        2,
        "expected .pack and .idx after clean repack, got: {published:?}"
    );
    for file in &published {
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o7777,
            0o444,
            "published pack artifact {} must have mode 0444",
            file.display()
        );
    }
}

/// IN-06 (M-SLATER L9): `create_database` chmod failure surfaces `LBR-IO-002`.
#[cfg(unix)]
#[test]
fn test_shared_repo_create_database_chmod_failure_is_io_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l9");
    let out = super::run_libra_command_with_env(
        &["init", "--vault", "false", "--shared=group"],
        &repo,
        &[("LIBRA_TEST_SHARED_PERM_FAIL", "db-chmod")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on create_database chmod failure, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        report.message.contains("shared permissions"),
        "expected database chmod path context, got: {}",
        report.message
    );
}

/// IN-06 (M-SLATER L10): write-transaction database chmod failure rolls back the
/// transaction and surfaces `LBR-IO-002`.
#[cfg(unix)]
#[test]
fn test_shared_repo_write_txn_chmod_failure_is_io_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l10");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo),
        "init group repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("f.txt"), "txn payload\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );

    if repo.join(".libra/libra.db").is_file() {
        let reflog_before = run_libra_command(&["reflog", "show", "HEAD"], &repo);
        assert_cli_success(&reflog_before, "reflog show before failed expire");

        let out = super::run_libra_command_with_env(
            &["reflog", "expire", "--expire=now", "--all"],
            &repo,
            &[("LIBRA_TEST_SHARED_PERM_FAIL", "db-chmod")],
        );
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 on write-txn db chmod failure, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-IO-002");
        assert!(
            report.message.contains("shared permissions"),
            "expected db chmod context in reflog error, got: {}",
            report.message
        );

        // Because shared-permission adjustment runs before commit, the failed
        // `reflog expire` transaction must have rolled back cleanly.
        let reflog_after = run_libra_command(&["reflog", "show", "HEAD"], &repo);
        assert_cli_success(&reflog_after, "reflog show after failed expire");
        assert_eq!(
            reflog_after.stdout, reflog_before.stdout,
            "reflog entries must remain intact when write_transaction rolls back on db-chmod failure"
        );
    } else {
        // Under Redb repository storage, `reflog expire` uses Redb rather than
        // SQLite `write_transaction`; still verify `db::create_database` /
        // `adjust_shared_perm_for_db` error propagation directly.
        let missing_db = temp.path().join("no_such_dir/libra.db");
        let err = libra::utils::shared_perm::adjust_shared_perm_for_db(
            &missing_db,
            &libra::utils::shared_perm::SharedMode::Group,
        )
        .expect_err("adjust_shared_perm_for_db must propagate errors with path context");
        assert!(
            err.to_string().contains("shared permissions"),
            "expected contextual error, got: {err}"
        );
    }
}

#[cfg(unix)]
fn collect_loose_object_fanouts_and_files(
    objects_dir: &std::path::Path,
) -> (Vec<std::path::PathBuf>, Vec<std::path::PathBuf>) {
    let mut fanout_dirs = Vec::new();
    let mut loose_files = Vec::new();
    for entry in fs::read_dir(objects_dir).expect("read objects dir") {
        let entry = entry.expect("objects dir entry");
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.len() != 2 || !name_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        fanout_dirs.push(path.clone());
        for obj in fs::read_dir(&path).expect("read fanout dir") {
            let obj = obj.expect("fanout entry").path();
            if obj.is_file() {
                loose_files.push(obj);
            }
        }
    }
    (fanout_dirs, loose_files)
}

/// IN-20 (M-SLATER L1b): group shared repository commit creates loose-object
/// fanout directories with lower 12 mode bits `02775`.
#[cfg(unix)]
#[test]
fn test_shared_repo_fanout_dir_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l1b");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo),
        "init group repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("fanout.txt"), "fanout dir mode check\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "fanout.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );

    let (fanouts, loose_files) =
        collect_loose_object_fanouts_and_files(&repo.join(".libra/objects"));
    assert!(
        !fanouts.is_empty(),
        "expected at least one loose object fanout directory after commit"
    );
    assert!(
        !loose_files.is_empty(),
        "expected at least one loose object file after commit"
    );
    for dir in &fanouts {
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            0o2775,
            "fanout directory {} must have mode 2775, got {:04o}",
            dir.display(),
            mode
        );
    }
}

/// IN-20 (M-SLATER L4): `0640` shared repository commit creates loose objects
/// with mode `0440` (and fanout directories with mode `2750`).
#[cfg(unix)]
#[test]
fn test_shared_repo_0640_object_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l4");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=0640"], &repo),
        "init 0640 repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("secret.txt"), "0640 object mode check\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "secret.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );

    let (fanouts, loose_files) =
        collect_loose_object_fanouts_and_files(&repo.join(".libra/objects"));
    assert!(
        !fanouts.is_empty(),
        "expected at least one loose object fanout directory after commit"
    );
    assert!(
        !loose_files.is_empty(),
        "expected at least one loose object file after commit"
    );
    for dir in &fanouts {
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            0o2750,
            "0640 fanout directory {} must have mode 2750, got {:04o}",
            dir.display(),
            mode
        );
    }
    for obj in &loose_files {
        let mode = fs::metadata(obj).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            0o440,
            "0640 loose object {} must have mode 0440, got {:04o}",
            obj.display(),
            mode
        );
    }
}

/// IN-20 (M-SLATER L5): unshared repository commit creates loose objects with
/// the exact same default mode produced by `atomic_write` before shared-repo
/// overrides (short-circuiting shared-permission chmod and leaving fanout dirs
/// without setgid).
#[cfg(unix)]
#[test]
fn test_shared_repo_unshared_object_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let ref_file = temp.path().join("default_atomic_write_ref");
    libra::utils::atomic_write::write_atomic(&ref_file, b"ref", false).unwrap();
    let expected_default_mode = fs::metadata(&ref_file).unwrap().permissions().mode() & 0o7777;

    let repo = temp.path().join("repo_l5");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "init unshared repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("plain.txt"), "unshared object mode check\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "plain.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );

    let (fanouts, loose_files) =
        collect_loose_object_fanouts_and_files(&repo.join(".libra/objects"));
    assert!(
        !fanouts.is_empty(),
        "expected at least one loose object fanout directory after commit"
    );
    assert!(
        !loose_files.is_empty(),
        "expected at least one loose object file after commit"
    );
    for dir in &fanouts {
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode & 0o2000,
            0,
            "unshared fanout directory {} must not set setgid, got {:04o}",
            dir.display(),
            mode
        );
    }
    for obj in &loose_files {
        let mode = fs::metadata(obj).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            expected_default_mode,
            "unshared loose object {} must match default write_atomic mode {:04o}, got {:04o}",
            obj.display(),
            expected_default_mode,
            mode
        );
    }
}

/// IN-20 (M-SLATER L6): group shared repository `repack` creates `.pack` (and
/// `.idx`) artifacts with mode `0444`.
#[cfg(unix)]
#[test]
fn test_shared_repo_repack_pack_mode() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l6");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo),
        "init group repo",
    );
    super::configure_identity_via_cli(&repo);
    fs::write(repo.join("packed.txt"), "repack shared mode check\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "packed.txt"], &repo), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &repo),
        "commit",
    );
    assert_cli_success(&run_libra_command(&["repack", "-a"], &repo), "repack -a");

    let pack_dir = repo.join(".libra/objects/pack");
    let pack_dir_mode = fs::metadata(&pack_dir).unwrap().permissions().mode() & 0o7777;
    assert_eq!(
        pack_dir_mode, 0o2775,
        "pack directory must have mode 2775, got {:04o}",
        pack_dir_mode
    );

    let pack_files: Vec<_> = fs::read_dir(&pack_dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("pack"))
        .collect();
    assert!(
        !pack_files.is_empty(),
        "expected at least one .pack file after repack -a"
    );
    for pack in &pack_files {
        let mode = fs::metadata(pack).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode,
            0o444,
            "published pack {} must have mode 0444, got {:04o}",
            pack.display(),
            mode
        );
        let idx = pack.with_extension("idx");
        assert!(
            idx.is_file(),
            "companion .idx missing for {}",
            pack.display()
        );
        let idx_mode = fs::metadata(&idx).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            idx_mode,
            0o444,
            "published pack index {} must have mode 0444, got {:04o}",
            idx.display(),
            idx_mode
        );
    }
}

#[cfg(unix)]
#[test]
fn in01_reinit_loop() {
    use std::os::unix::fs::symlink;

    let temp = tempdir().expect("create IN-01 reinit tempdir");
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).expect("create repo dir");
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], &repo),
        "initial init",
    );
    symlink("loop2", repo.join("loop1")).expect("create loop1 -> loop2");
    symlink("loop1", repo.join("loop2")).expect("create loop2 -> loop1");

    let reinit = run_libra_command(&["init", "--vault=false"], &repo);
    assert_cli_success(&reinit, "reinit with static mutual symlink loop");
    println!("IN01_BODY_REACHED=command::init_test::in01_reinit_loop");
}

#[test]
fn gic16_init_non_sha1_writes_v1_and_extensions_objectformat() {
    let root = tempdir().expect("create tempdir");

    // SHA-1 keeps v0 and omits extensions.objectformat.
    let sha1 = root.path().join("r_sha1");
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault=false", "--object-format=sha1", "r_sha1"],
            root.path(),
        ),
        "init sha1",
    );
    let ver = run_libra_command(
        &["config", "--local", "--get", "core.repositoryformatversion"],
        &sha1,
    );
    assert_cli_success(&ver, "sha1 repositoryformatversion");
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "0");
    let ext = run_libra_command(
        &["config", "--local", "--get", "extensions.objectformat"],
        &sha1,
    );
    assert_ne!(
        ext.status.code(),
        Some(0),
        "sha1 init must not write extensions.objectformat"
    );

    // SHA-256 and BLAKE3 write v1 + extensions.objectformat + core.objectformat.
    for (dir_name, format) in [("r_sha256", "sha256"), ("r_blake3", "blake3")] {
        let dir = root.path().join(dir_name);
        assert_cli_success(
            &run_libra_command(
                &[
                    "init",
                    "--vault=false",
                    &format!("--object-format={format}"),
                    dir_name,
                ],
                root.path(),
            ),
            &format!("init {format}"),
        );
        let ver = run_libra_command(
            &["config", "--local", "--get", "core.repositoryformatversion"],
            &dir,
        );
        assert_cli_success(&ver, "non-sha1 repositoryformatversion");
        assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "1");
        let ext = run_libra_command(
            &["config", "--local", "--get", "extensions.objectformat"],
            &dir,
        );
        assert_cli_success(&ext, "non-sha1 extensions.objectformat");
        assert_eq!(String::from_utf8_lossy(&ext.stdout).trim(), format);
        let core_fmt =
            run_libra_command(&["config", "--local", "--get", "core.objectformat"], &dir);
        assert_cli_success(&core_fmt, "non-sha1 core.objectformat");
        assert_eq!(String::from_utf8_lossy(&core_fmt.stdout).trim(), format);
    }

    // GIT_DEFAULT_HASH=sha256 also produces v1 + extensions.objectformat=sha256.
    let env_dir = root.path().join("r_env_sha256");
    assert_cli_success(
        &super::run_libra_command_with_env(
            &["init", "--vault=false", "r_env_sha256"],
            root.path(),
            &[("GIT_DEFAULT_HASH", "sha256")],
        ),
        "init with GIT_DEFAULT_HASH=sha256",
    );
    let env_ver = run_libra_command(
        &["config", "--local", "--get", "core.repositoryformatversion"],
        &env_dir,
    );
    assert_cli_success(&env_ver, "env sha256 repositoryformatversion");
    assert_eq!(String::from_utf8_lossy(&env_ver.stdout).trim(), "1");
    let env_ext = run_libra_command(
        &["config", "--local", "--get", "extensions.objectformat"],
        &env_dir,
    );
    assert_cli_success(&env_ext, "env sha256 extensions.objectformat");
    assert_eq!(String::from_utf8_lossy(&env_ext.stdout).trim(), "sha256");
}

#[test]
fn gic16_tc1706_sha256_v0_downgrade_fails_rev_parse_show_object_format() {
    let root = tempdir().expect("create tempdir");
    let repo = root.path().join("r");
    assert_cli_success(
        &run_libra_command(
            &["init", "--vault=false", "--object-format=sha256", "r"],
            root.path(),
        ),
        "init sha256 repo",
    );

    // Baseline v1 succeeds.
    let ok = run_libra_command(&["rev-parse", "--show-object-format"], &repo);
    assert_cli_success(&ok, "baseline rev-parse --show-object-format");
    assert_eq!(String::from_utf8_lossy(&ok.stdout).trim(), "sha256");

    // Downgrading repositoryformatversion to 0 succeeds via `config`, then
    // `rev-parse --show-object-format` fails closed (exit 128, LBR-REPO-002).
    assert_cli_success(
        &run_libra_command(&["config", "core.repositoryformatversion", "0"], &repo),
        "downgrade core.repositoryformatversion to 0",
    );
    let bad = run_libra_command(&["rev-parse", "--show-object-format"], &repo);
    assert_eq!(bad.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("LBR-REPO-002"),
        "expected LBR-REPO-002, got: {stderr}"
    );
    assert!(
        stderr.contains("repo version is 0, but v1-only extension found")
            && stderr.contains("objectformat"),
        "expected Git v0+v1-only diagnostic, got: {stderr}"
    );

    // Legacy v0 sha256 repo (without extensions.objectformat) continues opening cleanly.
    assert_cli_success(
        &run_libra_command(&["config", "--unset", "extensions.objectformat"], &repo),
        "unset extensions.objectformat to simulate legacy v0 sha256 repo",
    );
    let legacy = run_libra_command(&["rev-parse", "--show-object-format"], &repo);
    assert_cli_success(&legacy, "legacy v0 sha256 repo opens cleanly");
    assert_eq!(String::from_utf8_lossy(&legacy.stdout).trim(), "sha256");
    assert_cli_success(&run_libra_command(&["status"], &repo), "legacy v0 status");
}

#[test]
fn gic16_refstorage_v0_fails_rev_parse_show_object_format() {
    let repo = super::create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "extensions.refstorage", "files"], p),
        "set extensions.refstorage files on v0 repo",
    );
    let bad = run_libra_command(&["rev-parse", "--show-object-format"], p);
    assert_eq!(bad.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr.contains("LBR-REPO-002"),
        "expected LBR-REPO-002, got: {stderr}"
    );
    assert!(
        stderr.contains("repo version is 0, but v1-only extension found")
            && stderr.contains("refstorage"),
        "expected refstorage v0+v1-only diagnostic, got: {stderr}"
    );
}

#[test]
fn gic01_init_ref_format_env_empty_override_and_refusal_wording() {
    let root = tempdir().unwrap();

    // Empty `--ref-format=` overrides `GIT_DEFAULT_REF_FORMAT=garbage` back to default (`TC-1709`).
    let r_empty = root.path().join("empty-override");
    let out_empty = run_libra_command_with_env(
        &["init", "--ref-format=", r_empty.to_str().unwrap()],
        root.path(),
        &[("GIT_DEFAULT_REF_FORMAT", "garbage")],
    );
    assert_cli_success(
        &out_empty,
        "init --ref-format= overrides GIT_DEFAULT_REF_FORMAT",
    );
    assert!(r_empty.join(".libra").is_dir());

    // `GIT_DEFAULT_REF_FORMAT=filesystem` is honored when `--ref-format` is absent.
    let r_fs = root.path().join("env-fs");
    let out_fs = run_libra_command_with_env(
        &["init", "--json", r_fs.to_str().unwrap()],
        root.path(),
        &[("GIT_DEFAULT_REF_FORMAT", "filesystem")],
    );
    assert_cli_success(&out_fs, "GIT_DEFAULT_REF_FORMAT=filesystem");
    let json: serde_json::Value = serde_json::from_slice(&out_fs.stdout).expect("valid json");
    assert_eq!(json["data"]["ref_format"], "filesystem");

    // Issue #550 (`TC-1708`): `--ref-format=files|reftable` maps cleanly to `extensions.refstorage`.
    for fmt in ["files", "reftable"] {
        let r_fmt = root.path().join(format!("ref-fmt-{fmt}"));
        let out_fmt = run_libra_command(
            &[
                "init",
                "--json",
                &format!("--ref-format={fmt}"),
                r_fmt.to_str().unwrap(),
            ],
            root.path(),
        );
        assert_cli_success(&out_fmt, &format!("init --ref-format={fmt}"));
        let json: serde_json::Value =
            serde_json::from_slice(&out_fmt.stdout).expect("valid json for ref-format");
        assert_eq!(json["data"]["ref_format"], "strict");
        let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_fmt);
        assert_cli_success(&show, "rev-parse --show-ref-format");
        assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), fmt);
    }

    // Unknown `--ref-format=bogus` fails with exit 129 without creating target dir.
    let r_bogus = root.path().join("ref-fmt-bogus");
    let out_bogus = run_libra_command(
        &["init", "--ref-format=bogus", r_bogus.to_str().unwrap()],
        root.path(),
    );
    assert_eq!(out_bogus.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out_bogus.stderr);
    assert!(stderr.contains("LBR-CLI-002"), "stderr={stderr}");
    assert!(!r_bogus.exists());

    // TC-2187 functional check: `update-ref --delete` deletes a branch ref cleanly.
    let r_del = root.path().join("delete-ref");
    assert_cli_success(
        &run_libra_command(
            &["init", "--template=", r_del.to_str().unwrap()],
            root.path(),
        ),
        "init --template=",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Tester"], &r_del),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "tester@example.com"], &r_del),
        "user.email",
    );
    fs::write(r_del.join("a.txt"), "hello\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &r_del), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], &r_del),
        "commit",
    );
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &r_del).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["update-ref", "refs/heads/tmp-del", &head], &r_del),
        "create ref",
    );
    assert_cli_success(
        &run_libra_command(&["update-ref", "-d", "refs/heads/tmp-del"], &r_del),
        "delete ref via update-ref -d",
    );
    assert!(
        !run_libra_command(&["rev-parse", "--verify", "refs/heads/tmp-del"], &r_del)
            .status
            .success(),
        "deleted ref must no longer resolve"
    );
}

#[test]
fn cfp13_init_ref_storage_format_precedence_and_reinit_guard() {
    if let Some(dest) = std::env::var_os("CFP13_REFTABLE_CHILD") {
        let r_reftable = std::path::PathBuf::from(dest);
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let init_args = <libra::command::init::InitArgs as clap::Parser>::parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "--ref-storage-format=reftable",
                r_reftable.to_str().unwrap(),
            ]);
            libra::command::init::execute_safe(
                init_args,
                &libra::utils::output::OutputConfig::default(),
            )
            .await
            .expect("execute_safe --ref-storage-format=reftable");
        });
        return;
    }
    let root = tempdir().unwrap();

    // TC-1707: `init --ref-storage-format=files` sets `extensions.refstorage=files` & v1.
    let r_files = root.path().join("rsf-files");
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--ref-storage-format=files",
                r_files.to_str().unwrap(),
            ],
            root.path(),
        ),
        "init --ref-storage-format=files",
    );
    let fmt_out = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &r_files);
    assert_cli_success(&fmt_out, "rev-parse --show-ref-storage-format");
    assert_eq!(String::from_utf8_lossy(&fmt_out.stdout).trim(), "files");

    // TC-1707: `init --ref-storage-format=reftable` persists `extensions.refstorage=reftable`
    // and `core.repositoryformatversion=1` (tested via library `run_init` + `config --get`,
    // while CLI post-command validation on `reftable` is verified in `cfp13_cli_reftable_end_to_end`
    // once the `src/cli.rs` join-pass lifts `validate_repo_extensions` for `reftable`).
    let r_reftable = root.path().join("rsf-reftable");
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "command::init_test::cfp13_init_ref_storage_format_precedence_and_reinit_guard",
        ])
        .current_dir(root.path())
        .env("CFP13_REFTABLE_CHILD", &r_reftable)
        .output()
        .unwrap();
    assert!(child.status.success() && r_reftable.is_dir(), "{child:?}");
    let cfg_rt = run_libra_command(&["config", "--get", "extensions.refstorage"], &r_reftable);
    assert_cli_success(&cfg_rt, "config get extensions.refstorage");
    assert_eq!(String::from_utf8_lossy(&cfg_rt.stdout).trim(), "reftable");
    let cfg_ver = run_libra_command(
        &["config", "--get", "core.repositoryformatversion"],
        &r_reftable,
    );
    assert_cli_success(&cfg_ver, "config get core.repositoryformatversion");
    assert_eq!(String::from_utf8_lossy(&cfg_ver.stdout).trim(), "1");

    // Unknown format via CLI fails with exact Git wording and leaves no target directory.
    let r_garbage = root.path().join("rsf-garbage");
    let bad_cli = run_libra_command(
        &[
            "init",
            "--ref-storage-format=garbage",
            r_garbage.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(!bad_cli.status.success());
    let stderr_cli = String::from_utf8_lossy(&bad_cli.stderr);
    assert!(
        stderr_cli.contains("unknown ref storage format specified via command line: 'garbage'"),
        "expected init CLI diagnostic, got: {stderr_cli}"
    );
    assert!(
        !r_garbage.exists(),
        "must not create target dir on invalid format"
    );

    // TC-1708 / TC-1709: `GIT_DEFAULT_REF_STORAGE_FORMAT` precedence + CLI override.
    let r_env = root.path().join("rsf-env");
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", r_env.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_STORAGE_FORMAT", "files")],
        ),
        "GIT_DEFAULT_REF_STORAGE_FORMAT=files",
    );
    let env_fmt = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &r_env);
    assert_cli_success(&env_fmt, "rev-parse on env files repo");
    assert_eq!(String::from_utf8_lossy(&env_fmt.stdout).trim(), "files");

    // Empty CLI `--ref-storage-format=` overrides invalid `GIT_DEFAULT_REF_STORAGE_FORMAT`.
    let r_reset = root.path().join("rsf-reset");
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", "--ref-storage-format=", r_reset.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_STORAGE_FORMAT", "garbage")],
        ),
        "empty --ref-storage-format= overrides env",
    );
    assert!(r_reset.join(".libra").is_dir());

    // TC-3612 (t0001#66): mismatched reinit via `GIT_REF_STORAGE_FORMAT` or CLI fails closed.
    let mismatch_env = run_libra_command_with_env(
        &["init", r_files.to_str().unwrap()],
        root.path(),
        &[("GIT_REF_STORAGE_FORMAT", "reftable")],
    );
    assert!(
        !mismatch_env.status.success(),
        "mismatched env reinit must fail"
    );
    let mismatch_cli = run_libra_command(
        &[
            "init",
            "--ref-storage-format=reftable",
            r_files.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        !mismatch_cli.status.success(),
        "mismatched CLI reinit must fail"
    );

    // Matching reinit succeeds cleanly.
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", r_files.to_str().unwrap()],
            root.path(),
            &[("GIT_REF_STORAGE_FORMAT", "files")],
        ),
        "matching GIT_REF_STORAGE_FORMAT reinit succeeds",
    );
}

/// CLI end-to-end test for `--ref-storage-format=reftable` (requires the
/// coordinator `src/cli.rs` join-pass accepting `"reftable"` in
/// `validate_repo_extensions`).
#[test]
fn cfp13_cli_reftable_end_to_end() {
    let root = tempdir().unwrap();
    let repo = root.path().join("reftable-cli");
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--ref-storage-format=reftable",
                repo.to_str().unwrap(),
            ],
            root.path(),
        ),
        "cli init --ref-storage-format=reftable",
    );
    let rev = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &repo);
    assert_cli_success(&rev, "cli rev-parse --show-ref-storage-format reftable");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), "reftable");
    assert_cli_success(
        &run_libra_command(&["status"], &repo),
        "cli status on reftable repo",
    );
}

/// GIC-14 (#944 / GII-04 AC6 / TC-1695): `libra --bare init` matches
/// `libra init --bare`, and running `libra --bare <cmd>` against an existing
/// non-bare repository NEVER mutates `core.bare` or any `config_kv` row on
/// either SQLite or pure-Redb.
#[test]
fn gic14_global_bare_init_and_config_immutability() {
    let root = tempdir().expect("tempdir");

    // 1. TC-1695 (`t0001-init.sh#32`): `--bare init newdir` == `init --bare newdir2`.
    let b1 = root.path().join("newdir");
    let b2 = root.path().join("newdir2");
    assert_cli_success(
        &run_libra_command(
            &["--bare", "init", b1.to_str().expect("utf-8 b1")],
            root.path(),
        ),
        "libra --bare init newdir",
    );
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", b2.to_str().expect("utf-8 b2")],
            root.path(),
        ),
        "libra init --bare newdir2",
    );
    let top_entries = |dir: &Path| {
        let mut names: Vec<String> = fs::read_dir(dir)
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    };
    assert_eq!(top_entries(&b1), top_entries(&b2));
    let bare_val = run_libra_command(&["config", "--local", "--get", "core.bare"], &b1);
    assert_cli_success(&bare_val, "get core.bare on --bare init");
    assert_eq!(String::from_utf8_lossy(&bare_val.stdout).trim(), "true");

    // 2. GII-04 AC6: `--bare` invocations against a non-bare repository NEVER
    // mutate `core.bare` or any local config entry (SQLite + pure-Redb).
    let nonbare = root.path().join("nonbare");
    super::init_repo_via_cli(&nonbare);
    let storage = nonbare.join(".libra");

    let cfg_before = run_libra_command(&["config", "--local", "--list"], &nonbare);
    assert_cli_success(&cfg_before, "config --local --list before");
    let bare_before = run_libra_command(&["config", "--local", "--get", "core.bare"], &nonbare);
    assert_cli_success(&bare_before, "core.bare before");
    assert_eq!(String::from_utf8_lossy(&bare_before.stdout).trim(), "false");

    // Run `--bare` inside `<r>/.libra` and via `--git-dir=<r>/.libra`.
    let rev_in_storage =
        run_libra_command(&["--bare", "rev-parse", "--is-bare-repository"], &storage);
    assert_cli_success(&rev_in_storage, "--bare rev-parse in .libra");
    assert_eq!(
        String::from_utf8_lossy(&rev_in_storage.stdout).trim(),
        "true"
    );

    let rev_with_git_dir = run_libra_command(
        &[
            "--bare",
            "--git-dir",
            storage.to_str().expect("utf-8 storage"),
            "rev-parse",
            "--is-bare-repository",
        ],
        root.path(),
    );
    assert_cli_success(&rev_with_git_dir, "--bare --git-dir rev-parse");
    assert_eq!(
        String::from_utf8_lossy(&rev_with_git_dir.stdout).trim(),
        "true"
    );

    let status_in_storage = run_libra_command(&["--bare", "status"], &storage);
    assert!(!status_in_storage.status.success());
    let status_stderr = String::from_utf8_lossy(&status_in_storage.stderr);
    assert!(
        status_stderr.contains("this operation must be run in a work tree"),
        "stderr={status_stderr}"
    );
    assert!(
        status_stderr.contains("LBR-REPO-003"),
        "stderr={status_stderr}"
    );

    let status_with_git_dir = run_libra_command(
        &[
            "--bare",
            "--git-dir",
            storage.to_str().expect("utf-8 storage"),
            "status",
        ],
        root.path(),
    );
    assert!(!status_with_git_dir.status.success());
    assert!(
        String::from_utf8_lossy(&status_with_git_dir.stderr)
            .contains("this operation must be run in a work tree")
    );

    // Config store must be byte-for-byte unchanged (`core.bare` still `false`).
    let cfg_after = run_libra_command(&["config", "--local", "--list"], &nonbare);
    assert_cli_success(&cfg_after, "config --local --list after");
    assert_eq!(
        cfg_before.stdout, cfg_after.stdout,
        "global --bare must never mutate local config"
    );
    let bare_after = run_libra_command(&["config", "--local", "--get", "core.bare"], &nonbare);
    assert_cli_success(&bare_after, "core.bare after");
    assert_eq!(String::from_utf8_lossy(&bare_after.stdout).trim(), "false");
}

#[tokio::test]
async fn r261209_01_init_ref_format_files_reftable_precedence_conflicts_and_reinit() {
    let root = tempdir().unwrap();
    let default_backend = if cfg!(feature = "storage-redb") && !cfg!(feature = "storage-sqlite") {
        "redb"
    } else {
        "sqlite"
    };

    // 1. TC-1708: `--ref-format=files` overrides `GIT_DEFAULT_REF_FORMAT=reftable`
    //    (and `GIT_DEFAULT_REF_STORAGE_FORMAT=reftable`), persisting v1 + `extensions.refstorage=files`.
    let r_tc1708_files = root.path().join("tc1708-files");
    let out = run_libra_command_with_env(
        &[
            "init",
            "--ref-format=files",
            r_tc1708_files.to_str().unwrap(),
        ],
        root.path(),
        &[
            ("GIT_DEFAULT_REF_FORMAT", "reftable"),
            ("GIT_DEFAULT_REF_STORAGE_FORMAT", "reftable"),
        ],
    );
    assert_cli_success(&out, "TC-1708 --ref-format=files overrides env");
    let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_tc1708_files);
    assert_cli_success(&show, "rev-parse --show-ref-format files");
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), "files");
    let conn = open_repo_conn(&r_tc1708_files, false).await;
    assert_eq!(
        config_value(&conn, "core.repositoryformatversion")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        config_value(&conn, "extensions.refstorage")
            .await
            .as_deref(),
        Some("files")
    );
    assert_eq!(
        config_value(&conn, "core.initrefformat").await.as_deref(),
        Some("strict")
    );
    drop(conn);

    // 2. TC-1708: `--ref-format=reftable` overrides `GIT_DEFAULT_REF_FORMAT=files`
    //    (and `GIT_DEFAULT_REF_STORAGE_FORMAT=files`).
    let r_tc1708_reftable = root.path().join("tc1708-reftable");
    let out = run_libra_command_with_env(
        &[
            "init",
            "--ref-format=reftable",
            r_tc1708_reftable.to_str().unwrap(),
        ],
        root.path(),
        &[
            ("GIT_DEFAULT_REF_FORMAT", "files"),
            ("GIT_DEFAULT_REF_STORAGE_FORMAT", "files"),
        ],
    );
    assert_cli_success(&out, "TC-1708 --ref-format=reftable overrides env");
    let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_tc1708_reftable);
    assert_cli_success(&show, "rev-parse --show-ref-format reftable");
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), "reftable");
    let conn = open_repo_conn(&r_tc1708_reftable, false).await;
    assert_eq!(
        config_value(&conn, "core.repositoryformatversion")
            .await
            .as_deref(),
        Some("1")
    );
    assert_eq!(
        config_value(&conn, "extensions.refstorage")
            .await
            .as_deref(),
        Some("reftable")
    );
    drop(conn);

    // 3. `GIT_DEFAULT_REF_FORMAT=files|reftable` is honored when `--ref-format` is absent.
    for env_fmt in ["files", "reftable"] {
        let r_env = root.path().join(format!("env-{env_fmt}"));
        let out = run_libra_command_with_env(
            &["init", r_env.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", env_fmt)],
        );
        assert_cli_success(&out, &format!("GIT_DEFAULT_REF_FORMAT={env_fmt}"));
        let show = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &r_env);
        assert_cli_success(&show, "rev-parse on env GIT_DEFAULT_REF_FORMAT repo");
        assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), env_fmt);
    }

    // 4. TC-1709: empty `--ref-format=` overrides `GIT_DEFAULT_REF_FORMAT=files|reftable|garbage`
    //    back to Libra's backend default (`sqlite`/`redb`, v0, `extensions.refstorage` unset).
    for env_fmt in ["files", "reftable", "garbage"] {
        let r_reset = root.path().join(format!("tc1709-reset-{env_fmt}"));
        let out = run_libra_command_with_env(
            &["init", "--ref-format=", r_reset.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", env_fmt)],
        );
        assert_cli_success(&out, &format!("TC-1709 --ref-format= overrides {env_fmt}"));
        let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_reset);
        assert_cli_success(&show, "rev-parse on reset repo");
        assert_eq!(
            String::from_utf8_lossy(&show.stdout).trim(),
            default_backend
        );
        let conn = open_repo_conn(&r_reset, false).await;
        assert_eq!(
            config_value(&conn, "core.repositoryformatversion")
                .await
                .as_deref(),
            Some("0")
        );
        assert_eq!(config_value(&conn, "extensions.refstorage").await, None);
        assert_eq!(
            config_value(&conn, "core.initrefformat").await.as_deref(),
            Some("strict")
        );
        drop(conn);
    }

    // 5. Explicit CLI `--ref-storage-format=files` overrides `GIT_DEFAULT_REF_FORMAT=reftable`.
    let r_rsf_cli = root.path().join("rsf-cli-overrides-rf-env");
    let out = run_libra_command_with_env(
        &[
            "init",
            "--ref-storage-format=files",
            r_rsf_cli.to_str().unwrap(),
        ],
        root.path(),
        &[("GIT_DEFAULT_REF_FORMAT", "reftable")],
    );
    assert_cli_success(
        &out,
        "--ref-storage-format overrides GIT_DEFAULT_REF_FORMAT",
    );
    let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_rsf_cli);
    assert_cli_success(&show, "rev-parse --show-ref-format");
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), "files");

    // 6. Conflicting explicit CLI `--ref-format` and `--ref-storage-format` fail closed with exit 129 (`LBR-CLI-002`).
    for (rf, rsf) in [
        ("files", "reftable"),
        ("reftable", "files"),
        ("files", "sqlite"),
        ("reftable", "redb"),
    ] {
        let r_conflict = root.path().join(format!("conflict-{rf}-{rsf}"));
        let out = run_libra_command(
            &[
                "init",
                &format!("--ref-format={rf}"),
                &format!("--ref-storage-format={rsf}"),
                r_conflict.to_str().unwrap(),
            ],
            root.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(129),
            "expected exit 129 for --ref-format={rf} --ref-storage-format={rsf}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("LBR-CLI-002"), "stderr={stderr}");
        assert!(stderr.contains("conflicts with"), "stderr={stderr}");
        assert!(!r_conflict.exists());
    }

    // 7. Matching `--ref-format` and `--ref-storage-format` succeed cleanly.
    for fmt in ["files", "reftable"] {
        let r_match = root.path().join(format!("match-{fmt}"));
        let out = run_libra_command(
            &[
                "init",
                &format!("--ref-format={fmt}"),
                &format!("--ref-storage-format={fmt}"),
                r_match.to_str().unwrap(),
            ],
            root.path(),
        );
        assert_cli_success(
            &out,
            &format!("matching --ref-format={fmt} + --ref-storage-format={fmt}"),
        );
        let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_match);
        assert_cli_success(&show, "rev-parse --show-ref-format matching");
        assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), fmt);
    }

    // 8. Backward compatibility: `--ref-format=strict` and `--ref-format=filesystem`
    //    override `GIT_DEFAULT_REF_FORMAT=files` back to default storage unless `--ref-storage-format` is given.
    let r_fs = root.path().join("compat-filesystem");
    let out = run_libra_command_with_env(
        &[
            "init",
            "--json",
            "--ref-format=filesystem",
            r_fs.to_str().unwrap(),
        ],
        root.path(),
        &[("GIT_DEFAULT_REF_FORMAT", "files")],
    );
    assert_cli_success(
        &out,
        "--ref-format=filesystem overrides GIT_DEFAULT_REF_FORMAT=files",
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid json");
    assert_eq!(json["data"]["ref_format"], "filesystem");
    let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_fs);
    assert_cli_success(&show, "rev-parse on filesystem repo");
    assert_eq!(
        String::from_utf8_lossy(&show.stdout).trim(),
        default_backend
    );

    // 9. Re-initialization checks for `--ref-format=files|reftable` and `GIT_DEFAULT_REF_FORMAT`:
    //    a) Matching `--ref-format=files` on a `files` repo succeeds.
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--ref-format=files",
                r_tc1708_files.to_str().unwrap(),
            ],
            root.path(),
        ),
        "reinit files repo with --ref-format=files",
    );
    //    b) Mismatching `--ref-format=reftable` on a `files` repo fails closed (exit 128).
    let mismatch_files = run_libra_command(
        &[
            "init",
            "--ref-format=reftable",
            r_tc1708_files.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_eq!(mismatch_files.status.code(), Some(128));
    let mismatch_stderr = String::from_utf8_lossy(&mismatch_files.stderr);
    assert!(
        mismatch_stderr.contains("LBR-REPO-003"),
        "{mismatch_stderr}"
    );
    //    c) Mismatching `--ref-format=files` on a default (`sqlite`/`redb`) repo fails closed (exit 128).
    let r_default = root.path().join("default-repo");
    assert_cli_success(
        &run_libra_command(&["init", r_default.to_str().unwrap()], root.path()),
        "init default repo",
    );
    let mismatch_default = run_libra_command(
        &["init", "--ref-format=files", r_default.to_str().unwrap()],
        root.path(),
    );
    assert_eq!(mismatch_default.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&mismatch_default.stderr).contains("LBR-REPO-003"),
        "{}",
        String::from_utf8_lossy(&mismatch_default.stderr)
    );
    //    d) `GIT_DEFAULT_REF_FORMAT=reftable` on reinit of an existing `files` repo succeeds
    //       and preserves `extensions.refstorage=files`.
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", r_tc1708_files.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", "reftable")],
        ),
        "reinit files repo ignores GIT_DEFAULT_REF_FORMAT=reftable",
    );
    let show = run_libra_command(&["rev-parse", "--show-ref-format"], &r_tc1708_files);
    assert_cli_success(&show, "rev-parse after env reinit");
    assert_eq!(String::from_utf8_lossy(&show.stdout).trim(), "files");
    //    e) `GIT_REF_STORAGE_FORMAT=reftable` with CLI `--ref-format=files` on `files` repo succeeds (CLI wins).
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "init",
                "--ref-format=files",
                r_tc1708_files.to_str().unwrap(),
            ],
            root.path(),
            &[("GIT_REF_STORAGE_FORMAT", "reftable")],
        ),
        "CLI --ref-format=files overrides GIT_REF_STORAGE_FORMAT=reftable on reinit",
    );
    //    f) Conflicting CLI `--ref-format=files --ref-storage-format=reftable` on reinit fails exit 129.
    let reinit_conflict = run_libra_command(
        &[
            "init",
            "--ref-format=files",
            "--ref-storage-format=reftable",
            r_tc1708_files.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_eq!(reinit_conflict.status.code(), Some(129));
    assert!(
        String::from_utf8_lossy(&reinit_conflict.stderr).contains("LBR-CLI-002"),
        "{}",
        String::from_utf8_lossy(&reinit_conflict.stderr)
    );

    //    g) Invalid `GIT_DEFAULT_REF_FORMAT=bogus` must NOT block fresh init when overridden by
    //       `--ref-storage-format=<fmt>`, `--ref-storage-format=`, or `GIT_DEFAULT_REF_STORAGE_FORMAT`,
    //       and must NOT block re-initializing an existing repo; unoverridden fresh init still fails 129.
    let overridden_cli = root.path().join("invalid-env-overridden-cli");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "init",
                "--ref-storage-format=files",
                overridden_cli.to_str().unwrap(),
            ],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", "bogus")],
        ),
        "explicit --ref-storage-format=files must ignore invalid GIT_DEFAULT_REF_FORMAT",
    );
    let overridden_reset = root.path().join("invalid-env-reset");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "init",
                "--ref-storage-format=",
                overridden_reset.to_str().unwrap(),
            ],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", "bogus")],
        ),
        "--ref-storage-format= reset must ignore invalid GIT_DEFAULT_REF_FORMAT",
    );
    let overridden_env = root.path().join("invalid-env-overridden-storage-env");
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", overridden_env.to_str().unwrap()],
            root.path(),
            &[
                ("GIT_DEFAULT_REF_STORAGE_FORMAT", "reftable"),
                ("GIT_DEFAULT_REF_FORMAT", "bogus"),
            ],
        ),
        "GIT_DEFAULT_REF_STORAGE_FORMAT must take precedence over invalid GIT_DEFAULT_REF_FORMAT",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", r_tc1708_files.to_str().unwrap()],
            root.path(),
            &[("GIT_DEFAULT_REF_FORMAT", "bogus")],
        ),
        "reinit must ignore invalid GIT_DEFAULT_REF_FORMAT",
    );
    let fresh_invalid_env = root.path().join("invalid-env-fresh");
    let fresh_bad = run_libra_command_with_env(
        &["init", fresh_invalid_env.to_str().unwrap()],
        root.path(),
        &[("GIT_DEFAULT_REF_FORMAT", "bogus")],
    );
    assert_eq!(fresh_bad.status.code(), Some(129));
    assert!(!fresh_invalid_env.exists());
}

#[cfg(all(unix, feature = "test-bridge-hooks"))]
#[path = "../helpers/sqr_capture_witness.rs"]
#[allow(clippy::duplicate_mod)]
mod sqr_capture_witness;

#[cfg(all(unix, feature = "test-bridge-hooks"))]
fn write_sqr104_child_env(cwd: &std::path::Path, file: &std::path::Path) {
    std::fs::create_dir_all(cwd).expect("identity dir");
    let identity = super::gc14::repo_identity(cwd).expect("prepare private CLI identity");
    let probe = identity.command(cwd, &["version"]);
    sqr_capture_witness::write_child_env(cwd, file, &probe);
}

#[test]
fn sqr104_ordinary_init_makes_zero_external_witness_calls() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("ordinary");
    let traffic = temp.path().join("traffic");
    fs::write(&traffic, []).unwrap();
    fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "--vault", "false"][..],
        &["config", "user.name", "Witness"],
        &["config", "user.email", "fixture@example.org"],
        &["commit", "--allow-empty", "-m", "ordinary"],
        &["clone", ".", "../copy"],
    ] {
        let output = super::run_libra_command_with_env(
            args,
            &repo,
            &[
                ("LIBRA_TEST_WITNESS_TRAFFIC", traffic.to_str().unwrap()),
                ("LIBRA_STORAGE_BACKEND", "sqlite"),
            ],
        );
        assert_cli_success(&output, "ordinary command");
        assert_eq!(fs::metadata(&traffic).unwrap().len(), 0);
    }
    assert!(!temp.path().join("custodian").exists());
}

#[cfg(all(unix, feature = "test-bridge-hooks"))]
#[test]
fn sqr104_controlled_init_seals_the_independent_sample() {
    if std::env::var_os("LIBRA_CAPTURE_WITNESS_HANDLE").is_some() {
        use libra::internal::protocol::namespace::{
            parse_namespace, upsert_namespace_ref_with_conn,
        };
        use sea_orm::ConnectionTrait;
        let root = std::env::current_dir().unwrap().join("controlled");
        let storage = root.join(".libra");
        tokio::runtime::Runtime::new().unwrap().block_on(async{
 let conn=libra::internal::db::open_database_without_migrations(&storage.join("libra.db")).await.unwrap();
 let namespace=parse_namespace("sample").unwrap().unwrap();
 let oid="a".repeat(40);
 let count:i64=sea_orm::sqlx::query_scalar("SELECT COUNT(*) FROM namespace_reference").fetch_one(conn.get_sqlite_connection_pool()).await.unwrap();
 if count==0{
 conn.execute_unprepared(&format!("INSERT INTO namespace_reference(id,namespace,refname,target_oid) VALUES(7,'sample','refs/heads/main','{oid}');UPDATE sqlite_sequence SET seq=20 WHERE name='namespace_reference'")).await.unwrap();
 }else{
 for _ in 0..2 {upsert_namespace_ref_with_conn(&conn,&namespace,"refs/heads/main",&oid).await.unwrap();}
 }
 conn.close().await.unwrap();
 libra::storage::capture_witness::observe_capture_phase(&root,&storage,"write-r").unwrap();
 });
        return;
    }
    let libra_bin = env!("CARGO_BIN_EXE_libra");
    let temp = tempdir().unwrap();
    let custodian = temp.path().join("custodian");
    let child_env_file = temp.path().join("child-env.txt");
    write_sqr104_child_env(&temp.path().join("controlled-identity"), &child_env_file);
    let child_env = sqr_capture_witness::read_child_env(&child_env_file);
    let repo = temp.path().join("controlled");
    let mut request =
        sqr_capture_witness::witness_request(temp.path(), "controlled", &["init", "write-r"]);
    let argv = vec![
        libra_bin.to_string(),
        "init".to_string(),
        "--vault".to_string(),
        "false".to_string(),
        repo.display().to_string(),
    ];
    request.commands.insert("init".into(), argv.clone());
    let writer = vec![
        std::env::current_exe().unwrap().display().to_string(),
        "--exact".into(),
        "command::init_test::sqr104_controlled_init_seals_the_independent_sample".into(),
    ];
    request.commands.insert("write-r".into(), writer.clone());
    let begun = sqr_capture_witness::begin(&custodian, &request).expect("begin");
    sqr_capture_witness::repository_watermark(&custodian);
    fs::create_dir_all(&repo).unwrap();
    let settled = sqr_capture_witness::serve_run(
        &custodian,
        &begun.registration_id,
        "init",
        &argv,
        &child_env,
        Some(temp.path()),
    )
    .expect("serve");
    let independent = sqr_capture_witness::oracle(&repo);
    assert_eq!(settled.digest, independent);
    assert_eq!(settled.state, "completed");
    assert!(
        settled
            .handover_events
            .iter()
            .any(|event| event == "repository-initialized"),
        "handover events: {:?}",
        settled.handover_events
    );
    assert!(repo.join(".libra").join("libra.db").is_file());
    for expected in [20, 22] {
        let run = sqr_capture_witness::serve_run(
            &custodian,
            &begun.registration_id,
            "write-r",
            &writer,
            &child_env,
            Some(temp.path()),
        )
        .unwrap();
        assert_eq!(run.digest, sqr_capture_witness::oracle(&repo));
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(custodian.join("ledger.json")).unwrap()).unwrap();
        let last = record["registrations"][&begun.registration_id]["generations"]
            .as_array()
            .unwrap()
            .last()
            .unwrap();
        let seq = last["sqlite"]["sequences"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["table"] == "namespace_reference")
            .unwrap();
        assert_eq!(seq["value"]["Integer"], expected);
        let status=std::process::Command::new("/usr/bin/python3").args(["-c","import sqlite3,sys; c=sqlite3.connect(sys.argv[1]); assert c.execute('select id,target_oid from namespace_reference').fetchall()==[(7,'a'*40)]; assert c.execute(\"select seq from sqlite_sequence where name='namespace_reference'\").fetchone()==(int(sys.argv[2]),)"]).arg(repo.join(".libra/libra.db")).arg(expected.to_string()).status().unwrap();
        assert!(status.success());
    }
    assert!(
        sqr_capture_witness::freeze(&custodian, &begun.registration_id)
            .unwrap()
            .key_diff_empty
    );
    assert_eq!(
        sqr_capture_witness::end(&custodian, &begun.registration_id)
            .unwrap()
            .state,
        "ended"
    );
}
