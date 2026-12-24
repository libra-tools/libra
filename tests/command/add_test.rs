//! Tests `libra add` behavior for staging files, refresh operations, and
//! edge cases via the in-process API (`add::execute`).
//!
//! **Layer:** L1 — deterministic, no external dependencies.
//!
//! Fixture convention: every test creates a `tempdir()`, calls
//! `test::setup_with_new_libra_in()` to bootstrap a fresh repo, holds a
//! `ChangeDirGuard` (hence `#[serial]`), then operates on plain text files
//! at the repo root or in nested subdirectories. Assertions inspect the
//! index via `changes_to_be_committed()` (staged) or
//! `changes_to_be_staged()` (working-tree-vs-index).

use std::{fs, io::Write};

use libra::{
    internal::ai::automation::AutomationHistory,
    utils::{error::StableErrorCode, output::OutputConfig},
};

use super::*;

pub(super) fn i1062_command(repo: &std::path::Path, args: &[&str]) -> std::process::Command {
    let home = repo.parent().unwrap().join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(repo)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env_remove("RUST_LOG")
        .env_remove("LIBRA_LOG");
    command
}

pub(super) fn i1062_run(repo: &std::path::Path, args: &[&str]) -> std::process::Output {
    i1062_command(repo, args).output().unwrap()
}

pub(super) fn i1062_ok(repo: &std::path::Path, args: &[&str]) -> Vec<u8> {
    let output = i1062_run(repo, args);
    assert!(output.status.success(), "{args:?}: {output:?}");
    output.stdout
}

pub(super) fn i1062_index_oid(repo: &std::path::Path, path: &str) -> String {
    String::from_utf8(i1062_ok(repo, &["ls-files", "--stage", "--", path]))
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned()
}

fn lfs_object_path_for(repo: &std::path::Path, oid: &str) -> std::path::PathBuf {
    repo.join(".libra")
        .join("lfs")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(oid)
}

#[test]
fn i1062_explicit_add_normalizes_without_rewriting_worktree() {
    use git_internal::{hash::HashKind, internal::index::Index, utils::HashAlgorithm};

    for (format, kind) in [("sha1", HashKind::Sha1), ("sha256", HashKind::Sha256)] {
        let temp = tempdir().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir(&repo).unwrap();
        i1062_ok(&repo, &["init", "--object-format", format]);
        fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
        let cases: &[(&[u8], &[u8])] = &[
            (b"one\r\ntwo\r\n", b"one\ntwo\n"),
            (b"one\r\ntwo\n", b"one\ntwo\n"),
            (b"one\ntwo\n", b"one\ntwo\n"),
            (b"one\rtwo\r\nend", b"one\rtwo\nend"),
            (b"\0one\r\ntwo\r", b"\0one\ntwo\r"),
        ];
        for (number, (input, clean)) in cases.iter().enumerate() {
            let path = format!("case-{number}.ps1");
            fs::write(repo.join(&path), input).unwrap();
            i1062_ok(&repo, &["add", &path]);
            let oid = i1062_index_oid(&repo, &path);
            assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &oid]), *clean);
            assert_eq!(fs::read(repo.join(&path)).unwrap(), *input);
            let index = Index::load_with_hash_kind(kind, repo.join(".libra/index")).unwrap();
            assert_eq!(index.get(&path, 0).unwrap().size, input.len() as u32);
            assert_eq!(
                String::from_utf8(i1062_ok(&repo, &["cat-file", "-s", &oid]))
                    .unwrap()
                    .trim(),
                clean.len().to_string()
            );
            let mut hash = HashAlgorithm::new_for_kind(kind);
            hash.update(format!("blob {}\0", clean.len()).as_bytes());
            hash.update(clean);
            assert_eq!(oid, hex::encode(hash.finalize()), "{format}: {path}");
        }
    }
}

#[test]
fn i1062_explicit_rules_preserve_unset_lfs_and_symlinks() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(
        repo.join(".gitattributes"),
        "*.ps1 text eol=crlf\nraw.ps1 -text eol=crlf\nauto.ps1 text=auto eol=lf\neol.txt eol=lf\nlfs.ps1 filter=lfs text eol=crlf\n",
    )
    .unwrap();
    let input = b"one\r\ntwo\r\n";
    for (path, expected) in [
        ("raw.ps1", input.as_slice()),
        ("auto.ps1", b"one\ntwo\n".as_slice()),
        ("plain.txt", input.as_slice()),
        ("eol.txt", b"one\ntwo\n".as_slice()),
    ] {
        fs::write(repo.join(path), input).unwrap();
        i1062_ok(&repo, &["add", path]);
        let oid = i1062_index_oid(&repo, path);
        assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &oid]), expected);
        assert_eq!(fs::read(repo.join(path)).unwrap(), input);
    }
    fs::write(repo.join("lfs.ps1"), input).unwrap();
    i1062_ok(&repo, &["add", "lfs.ps1"]);
    let oid = i1062_index_oid(&repo, "lfs.ps1");
    let pointer = i1062_ok(&repo, &["cat-file", "-p", &oid]);
    assert!(pointer.starts_with(b"version https://git-lfs.github.com/spec/v1\n"));
    assert!(pointer.ends_with(b"size 10\n"));
    assert_eq!(fs::read(repo.join("lfs.ps1")).unwrap(), input);
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("target\r\n", repo.join("link.ps1")).unwrap();
        i1062_ok(&repo, &["add", "link.ps1"]);
        let oid = i1062_index_oid(&repo, "link.ps1");
        assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &oid]), b"target\r\n");
    }
}

#[test]
fn add_persists_lfs_payload_for_single_file() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(
        repo.join(".gitattributes"),
        "*.prt filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();

    let payload = b"single LFS payload\n".to_vec();
    let source = repo.join("asset.prt");
    fs::write(&source, &payload).unwrap();
    let oid = libra::utils::lfs::calc_lfs_file_hash(&source).expect("hash LFS payload");
    let object_path = lfs_object_path_for(&repo, &oid);

    i1062_ok(&repo, &["add", "--dry-run", "asset.prt"]);
    assert!(
        !object_path.exists(),
        "dry-run must not persist an LFS object"
    );

    i1062_ok(&repo, &["add", "asset.prt"]);
    assert_eq!(
        fs::read(&object_path).expect("read persisted LFS object"),
        payload,
        "add must persist the original LFS payload",
    );
    assert_eq!(fs::read(&source).unwrap(), payload);
}

#[test]
fn add_batch_persists_all_lfs_payloads_through_staging_fanout() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(
        repo.join(".libra_attributes"),
        "*.prt filter=lfs diff=lfs merge=lfs -text\n",
    )
    .unwrap();

    let mut expected = Vec::new();
    // 17 total paths exceed the add batch threshold and exercise the fanout path.
    for index in 0..16 {
        let name = format!("part-{index:02}.prt");
        let payload = format!("batch LFS payload {index}\n").into_bytes();
        let source = repo.join(&name);
        fs::write(&source, &payload).unwrap();
        let oid = libra::utils::lfs::calc_lfs_file_hash(&source).expect("hash LFS payload");
        expected.push((payload, lfs_object_path_for(&repo, &oid)));
    }

    i1062_ok(&repo, &["add", "."]);

    for (payload, object_path) in expected {
        assert_eq!(
            fs::read(&object_path).expect("read persisted batch LFS object"),
            payload,
            "batch add must persist every LFS payload",
        );
    }
}

#[test]
fn i1062_explicit_existing_index_and_renormalize_keep_historical_blob() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    fs::write(repo.join("probe.ps1"), b"one\ntwo\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    let clean_oid = i1062_index_oid(&repo, "probe.ps1");
    fs::write(repo.join("probe.ps1"), b"one\r\ntwo\r\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    assert_eq!(i1062_index_oid(&repo, "probe.ps1"), clean_oid);
    fs::write(repo.join(".gitattributes"), "*.ps1 -text\n").unwrap();
    fs::write(repo.join("history.ps1"), b"one\r\ntwo\r\n").unwrap();
    i1062_ok(&repo, &["add", "history.ps1"]);
    let historical = i1062_index_oid(&repo, "history.ps1");
    assert_ne!(historical, clean_oid);
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    i1062_ok(&repo, &["add", "--renormalize", "history.ps1"]);
    assert_eq!(i1062_index_oid(&repo, "history.ps1"), clean_oid);
    assert_eq!(
        i1062_ok(&repo, &["cat-file", "-p", &historical]),
        b"one\r\ntwo\r\n"
    );
    assert_eq!(
        fs::read(repo.join("history.ps1")).unwrap(),
        b"one\r\ntwo\r\n"
    );
}

#[test]
fn i1062_explicit_patch_stages_clean_hunks_and_preserves_source() {
    use std::process::Stdio;

    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    fs::write(repo.join("probe.ps1"), b"one\ntwo\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    let input = b"one\r\nchanged\r\n";
    fs::write(repo.join("probe.ps1"), input).unwrap();
    let mut child = i1062_command(&repo, &["add", "-p", "--auto-advance", "probe.ps1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"y\n").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let oid = i1062_index_oid(&repo, "probe.ps1");
    assert_eq!(
        i1062_ok(&repo, &["cat-file", "-p", &oid]),
        b"one\nchanged\n"
    );
    assert_eq!(fs::read(repo.join("probe.ps1")).unwrap(), input);
}

#[test]
fn i1062_explicit_add_updates_git_prepared_index() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        output.stdout
    };
    git(&["init", "--initial-branch=main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    fs::write(repo.join("probe.ps1"), b"one\r\ntwo\r\n").unwrap();
    git(&["add", "."]);
    git(&[
        "-c",
        "commit.gpgsign=false",
        "commit",
        "--no-verify",
        "-m",
        "base",
    ]);
    let original = String::from_utf8(git(&["rev-parse", ":probe.ps1"])).unwrap();
    i1062_ok(&repo, &["init", "--from-git-repository", "."]);
    assert_eq!(i1062_index_oid(&repo, "probe.ps1"), original.trim());
    fs::write(repo.join("probe.ps1"), b"one\r\nchanged\r\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    let oid = i1062_index_oid(&repo, "probe.ps1");
    assert_ne!(oid, original.trim());
    assert_eq!(
        i1062_ok(&repo, &["cat-file", "-p", &oid]),
        b"one\nchanged\n"
    );
    assert_eq!(
        i1062_ok(&repo, &["cat-file", "-p", original.trim()]),
        b"one\ntwo\n"
    );
    assert_eq!(
        fs::read(repo.join("probe.ps1")).unwrap(),
        b"one\r\nchanged\r\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn i1062_conversion_failure_preserves_index_and_names_attribute_source() {
    let temp = tempdir().unwrap();
    let repo = temp.path();
    test::setup_with_new_libra_in(repo).await;
    let _guard = test::ChangeDirGuard::new(repo);
    fs::write(repo.join("seed.txt"), b"seed\n").unwrap();
    add::execute_safe(
        AddArgs {
            pathspec: vec!["seed.txt".to_owned()],
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .unwrap();
    let before = fs::read(repo.join(".libra/index")).unwrap();
    fs::create_dir_all(repo.join("nested/.gitattributes")).unwrap();
    fs::write(repo.join("good.txt"), b"good\n").unwrap();
    fs::write(repo.join("nested/bad.ps1"), b"bad\r\n").unwrap();
    let error = add::execute_safe(
        AddArgs {
            pathspec: vec!["good.txt".to_owned(), "nested/bad.ps1".to_owned()],
            ..Default::default()
        },
        &OutputConfig::default(),
    )
    .await
    .unwrap_err()
    .to_string();
    assert!(error.contains(".gitattributes"), "{error}");
    assert!(error.contains("not a regular attributes file"), "{error}");
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
    assert_eq!(fs::read(repo.join("nested/bad.ps1")).unwrap(), b"bad\r\n");
}

/// Scenario: smoke test for the simplest staging path — create one file,
/// run `add`, and confirm the path appears in the staged "new" set.
#[tokio::test]
#[serial(cwd)]
async fn test_add_single_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a new file
    let file_content = "Hello, World!";
    let file_path = "test_file.txt";
    let mut file = fs::File::create(file_path).unwrap();
    file.write_all(file_content.as_bytes()).unwrap();

    // Execute add command
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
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

    // Verify the file was added to index.
    let changes = changes_to_be_committed().await;

    assert!(changes.new.iter().any(|x| x.to_str().unwrap() == file_path));
}

#[tokio::test]
#[serial(cwd)]
async fn test_add_reports_marker_registration_failure_without_panicking() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());
    fs::write(
        test_dir.path().join(".libra/object-index-repair"),
        b"conflicting non-directory",
    )
    .unwrap();
    fs::write("marker-failure.txt", "content").unwrap();

    let error = add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["marker-failure.txt".to_string()],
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
        },
        &OutputConfig::default(),
    )
    .await
    .expect_err("marker registration failure must be returned");

    assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
    // ADR-OI-05 item 2: the single-prefix canonical message explains that the
    // payloads are safe, nothing was staged, and a direct retry is enough.
    let message = error.to_string();
    assert!(
        message.contains("object payloads were stored safely"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("no paths were staged"),
        "unexpected error: {message}"
    );
    assert!(
        message.contains("retry the command directly"),
        "unexpected error: {message}"
    );

    fs::remove_file(test_dir.path().join(".libra/object-index-repair"))
        .expect("remove injected marker-directory conflict");
    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["marker-failure.txt".to_string()],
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
        },
        &OutputConfig::default(),
    )
    .await
    .expect("a normal retry should stage and re-register the existing blob");
    libra::utils::client_storage::ClientStorage::wait_for_background_tasks();
    let repo_id = libra::internal::config::ConfigKv::get("libra.repoid")
        .await
        .ok()
        .flatten()
        .map(|entry| entry.value)
        .unwrap_or_else(|| "unknown-repo".to_string());
    let store = libra::storage::runtime::open_git_store_read_only(&test_dir.path().join(".libra"))
        .await
        .expect("open git store for retried blob index row");
    let matching_count = store
        .list_object_index_by_repo(&repo_id, None)
        .await
        .expect("query retried blob index rows")
        .into_iter()
        .filter(|record| record.o_type == "blob" && record.o_size == 7)
        .count();
    assert_eq!(
        matching_count, 1,
        "retry staged the existing blob without restoring its cloud index row"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_add_dispatches_vcs_automation_history() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());
    fs::write(
        test_dir.path().join(".libra").join("automations.toml"),
        r#"
        [[rules]]
        id = "index_summary"
        trigger = { kind = "vcs", event = "post_add" }
        action = { kind = "prompt", prompt = "summarize staged changes" }
    "#,
    )
    .unwrap();
    fs::write("automated.txt", "content").unwrap();

    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["automated.txt".to_string()],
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
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .unwrap();

    let store =
        libra::storage::runtime::open_git_state_store_read_only(&test_dir.path().join(".libra"))
            .await
            .unwrap();
    let rows = AutomationHistory::list_recent_with_store(store.as_ref(), 10)
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].rule_id, "index_summary");
    assert_eq!(rows[0].trigger_kind, "vcs");
    assert_eq!(rows[0].details["prompt"], "summarize staged changes");
}

#[tokio::test]
#[serial(cwd)]
async fn test_add_dry_run_does_not_dispatch_vcs_automation_history() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());
    fs::write(
        test_dir.path().join(".libra").join("automations.toml"),
        r#"
        [[rules]]
        id = "index_summary"
        trigger = { kind = "vcs", event = "post_add" }
        action = { kind = "prompt", prompt = "summarize staged changes" }
    "#,
    )
    .unwrap();
    fs::write("dry-run.txt", "content").unwrap();

    add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["dry-run.txt".to_string()],
            all: false,
            update: false,
            refresh: false,
            force: false,
            verbose: false,
            dry_run: true,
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
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .unwrap();

    let store =
        libra::storage::runtime::open_git_state_store_read_only(&test_dir.path().join(".libra"))
            .await
            .unwrap();
    let rows = AutomationHistory::list_recent_with_store(store.as_ref(), 10)
        .await
        .unwrap();
    assert!(rows.is_empty());
}

/// Scenario: passing several pathspecs in one `add` call must stage every
/// listed file. Guards against accidental short-circuiting after the first
/// path.
#[tokio::test]
#[serial(cwd)]
async fn test_add_multiple_files() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create multiple files
    for i in 1..=3 {
        let file_content = format!("File content {i}");
        let file_path = format!("test_file_{i}.txt");
        let mut file = fs::File::create(&file_path).unwrap();
        file.write_all(file_content.as_bytes()).unwrap();
    }

    // Execute add command
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![
            String::from("test_file_1.txt"),
            String::from("test_file_2.txt"),
            String::from("test_file_3.txt"),
        ],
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

    // Verify all files were added to index
    let changes = changes_to_be_committed().await;
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_1.txt")
    );
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_2.txt")
    );
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_3.txt")
    );
}

/// Scenario: `--all` walks the working tree and stages every untracked
/// file even though no pathspec is supplied. Locks in the recursive
/// scan behavior of `-A`.
#[tokio::test]
#[serial(cwd)]
async fn test_add_all_flag() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create multiple files
    for i in 1..=3 {
        let file_content = format!("File content {i}");
        let file_path = format!("test_file_{i}.txt");
        let mut file = fs::File::create(&file_path).unwrap();
        file.write_all(file_content.as_bytes()).unwrap();
    }

    // Execute add command with --all flag
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![],
        all: true,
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

    // Verify all files were added to index
    let changes = changes_to_be_committed().await;
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_1.txt")
    );
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_2.txt")
    );
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == "test_file_3.txt")
    );
}

/// Scenario: `--update` (`-u`) must update tracked files only and never
/// promote untracked files to staged. Verifies that the previously-tracked
/// file ceases to show as modified (it was restaged) while the untracked
/// file remains in the "new" set.
#[tokio::test]
#[serial(cwd)]
async fn test_add_update_flag() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create files and add one to the index
    let tracked_file = "tracked_file.txt";
    let untracked_file = "untracked_file.txt";

    // Create and write initial content
    let mut file1 = fs::File::create(tracked_file).unwrap();
    file1.write_all(b"Initial content").unwrap();

    let mut file2 = fs::File::create(untracked_file).unwrap();
    file2.write_all(b"Initial content").unwrap();

    // Add only one file to the index
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(tracked_file)],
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

    // Modify both files
    let mut file1 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(tracked_file)
        .unwrap();
    file1.write_all(b" - Modified").unwrap();

    let mut file2 = fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(untracked_file)
        .unwrap();
    file2.write_all(b" - Modified").unwrap();

    // Execute add command with --update flag
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
        all: false,
        update: true,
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

    // Verify only tracked file was updated
    let changes = changes_to_be_staged().unwrap();
    // Tracked file should not appear in changes (because it was updated in index)
    assert!(
        !changes
            .modified
            .iter()
            .any(|x| x.to_str().unwrap() == tracked_file)
    );
    // Untracked file should still be untracked and show as new
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == untracked_file)
    );
}

/// Scenario: `.libraignore` patterns must filter both globbed file names
/// and entire directories. The non-ignored file must end up staged while
/// `ignored_*.txt` and `ignore_dir/**` remain hidden in both staged and
/// committed change lists. Pins ignore-glob semantics.
#[tokio::test]
#[serial(cwd)]
async fn test_add_with_ignore_patterns() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create .libraignore file
    let mut ignore_file = fs::File::create(".libraignore").unwrap();
    ignore_file
        .write_all(b"ignored_*.txt\nignore_dir/**")
        .unwrap();

    // Create files that should be ignored and not ignored
    let ignored_file = "ignored_file.txt";
    let tracked_file = "tracked_file.txt";

    // Create directory that should be ignored
    fs::create_dir("ignore_dir").unwrap();
    let ignored_dir_file = "ignore_dir/file.txt";

    // Create and write content
    let mut file1 = fs::File::create(ignored_file).unwrap();
    file1.write_all(b"Should be ignored").unwrap();

    let mut file2 = fs::File::create(tracked_file).unwrap();
    file2.write_all(b"Should be tracked").unwrap();

    let mut file3 = fs::File::create(ignored_dir_file).unwrap();
    file3.write_all(b"Should be ignored").unwrap();

    // Execute add command with all files
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(".")],
        all: true,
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

    // Verify only non-ignored files were added
    let changes_staged = changes_to_be_staged().unwrap();
    let changes_committed = changes_to_be_committed().await;

    // Ignored files should not appear in any status (they are ignored)
    assert!(
        !changes_staged
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == ignored_file)
    );
    assert!(
        !changes_staged
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == ignored_dir_file)
    );
    assert!(
        !changes_committed
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == ignored_file)
    );
    assert!(
        !changes_committed
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == ignored_dir_file)
    );

    // Non-ignored file should not show as new in staged (was added) but should show in committed
    assert!(
        !changes_staged
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == tracked_file)
    );
    assert!(
        changes_committed
            .new
            .iter()
            .any(|x| x.to_str().unwrap() == tracked_file)
    );
}

/// Scenario: `--force` lifts the ignore filter for a single path and once
/// that path is tracked, subsequent edits flow through without `--force`.
/// Validates the "force once, stay tracked" promise.
#[tokio::test]
#[serial(cwd)]
async fn test_add_force_tracks_ignored_file() {
    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write(".libraignore", "ignored.txt\n").unwrap();
    fs::write("ignored.txt", "first").unwrap();

    let ignored_path = "ignored.txt";

    // Without --force the ignored file should stay hidden from staging
    let unstaged_initial = changes_to_be_staged().unwrap();
    assert!(
        !unstaged_initial
            .new
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![ignored_path.into()],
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

    let staged_without_force = changes_to_be_committed().await;
    assert!(
        !staged_without_force
            .new
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );

    // Force add should stage the ignored file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![ignored_path.into()],
        all: false,
        update: false,
        refresh: false,
        force: true,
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

    let staged_with_force = changes_to_be_committed().await;
    assert!(
        staged_with_force
            .new
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );

    // After being tracked, further updates should appear without --force
    fs::write("ignored.txt", "second").unwrap();

    let unstaged_after_edit = changes_to_be_staged().unwrap();
    assert!(
        unstaged_after_edit
            .modified
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![ignored_path.into()],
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

    let staged_after_update = changes_to_be_committed().await;
    assert!(
        staged_after_update
            .new
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );

    let unstaged_final = changes_to_be_staged().unwrap();
    assert!(
        !unstaged_final
            .modified
            .iter()
            .any(|p| p.to_str().unwrap() == ignored_path)
    );
}

/// Scenario: `add --force .` recursively includes the contents of an
/// ignored directory. Path separators are normalized to forward slashes
/// for cross-platform comparison. Pins the directory-level force semantic.
#[tokio::test]
#[serial(cwd)]
async fn test_add_force_dot_includes_ignored_directory() {
    let repo = tempdir().unwrap();
    test::setup_with_new_libra_in(repo.path()).await;
    let _guard = test::ChangeDirGuard::new(repo.path());

    fs::write(".libraignore", "ignored_dir/\n").unwrap();
    fs::create_dir_all("ignored_dir").unwrap();
    fs::write("ignored_dir/nested.txt", "ignored").unwrap();
    fs::write("visible.txt", "seen").unwrap();

    // Baseline: without --force the ignored directory stays hidden
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![".".into()],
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

    let staged_without_force = changes_to_be_committed().await;
    assert!(
        !staged_without_force
            .new
            .iter()
            .any(|p| p.to_str().unwrap().replace("\\", "/") == "ignored_dir/nested.txt"),
        "ignored entries should not be staged when force is false"
    );
    assert!(
        staged_without_force
            .new
            .iter()
            .any(|p| p.to_str().unwrap() == "visible.txt"),
        "non-ignored files should still be staged"
    );

    // Re-run with --force to include ignored entries
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![".".into()],
        all: false,
        update: false,
        refresh: false,
        force: true,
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

    let staged_with_force = changes_to_be_committed().await;
    assert!(
        staged_with_force
            .new
            .iter()
            .any(|p| p.to_str().unwrap().replace("\\", "/") == "ignored_dir/nested.txt"),
        "`add --force .` should surface ignored children"
    );
}

/// Scenario: `--dry-run` should leave the index unchanged. Note: this
/// test asserts that the path appears in `changes_to_be_staged().new` —
/// i.e. the file is detected as untracked in the working tree, confirming
/// it was not staged.
#[tokio::test]
#[serial(cwd)]
async fn test_add_dry_run() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file.
    let file_path = "test_file.txt";
    let mut file = fs::File::create(file_path).unwrap();
    file.write_all(b"Test content").unwrap();

    // Execute add command with dry-run
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: true,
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

    // Verify the file was not actually added to index
    let changes = changes_to_be_staged().unwrap();
    assert!(changes.new.iter().any(|x| x.to_str().unwrap() == file_path));
    // M-BATCH B6: preview commands publish no durable repair markers.
    assert!(
        !test_dir
            .path()
            .join(".libra")
            .join("object-index-repair")
            .exists(),
        "a dry-run must not publish object-index repair markers"
    );
}

/// Scenario: in-process `add::execute` with no pathspec and no `--all`
/// must not silently stage anything. The index should be empty after the
/// call. Boundary condition: the in-process API does not surface CLI exit
/// codes, so the assertion is on side effects only.
#[tokio::test]
#[serial(cwd)]
async fn test_add_without_path_should_error() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create a file to ensure there's something that could be added
    let file_path = "existing_file.txt";
    let mut file = fs::File::create(file_path).unwrap();
    file.write_all(b"Some content").unwrap();

    // Try running `add` without any pathspec and without --all
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![], // Empty pathspec
        all: false,       // Not using --all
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

    // Verify no files were added to the index
    let changes = changes_to_be_committed().await;
    assert!(
        changes.new.is_empty(),
        "Expected no files in index when no pathspec provided and --all not used"
    );
}

/// Scenario: passing a path that doesn't exist must not stage anything.
/// Pins the post-condition: the bogus path never appears in
/// `changes_to_be_committed().new`.
#[tokio::test]
#[serial(cwd)]
async fn test_add_nonexistent_file_should_error() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let fake_path = "no_such_file.txt";

    // Try to add non-existent file
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(fake_path)],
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

    // The file should not be in the index
    let changes = changes_to_be_committed().await;
    let file_in_index = changes.new.iter().any(|x| x.to_str().unwrap() == fake_path);
    assert!(
        !file_in_index,
        "Non-existent file should not be added to index"
    );
}

/// Scenario: invoking `add` twice on the same path must not produce
/// duplicate index entries. Pins the idempotency invariant of the staging
/// pipeline.
#[tokio::test]
#[serial(cwd)]
async fn test_add_duplicate_file_should_not_duplicate_index() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    let file_path = "dup_test.txt";
    let mut file = fs::File::create(file_path).unwrap();
    file.write_all(b"content").unwrap();

    // Add same file twice
    for i in 0..2 {
        add::execute(AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec![String::from(file_path)],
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

        // Check after each add operation
        let changes = changes_to_be_committed().await;
        let occurrences = changes
            .new
            .iter()
            .filter(|x| x.to_str().unwrap() == file_path)
            .count();
        assert_eq!(
            occurrences,
            1,
            "File should appear exactly once in index after {} add operation(s)",
            i + 1
        );
    }
}

/// Scenario: zero-byte files must be stageable. Regression guard against
/// "non-empty content required" assumptions in the blob hashing path.
#[tokio::test]
#[serial(cwd)]
async fn test_add_empty_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create an empty file
    let file_path = "empty.txt";
    fs::File::create(file_path).unwrap();

    // Execute add command
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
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

    // Verify the empty file was added to index
    let changes = changes_to_be_committed().await;
    assert!(
        changes.new.iter().any(|x| x.to_str().unwrap() == file_path),
        "Empty file should be added to index"
    );
}

/// Scenario: deeply nested paths (`a/b/c/deep.txt`) must be staged with
/// their full repository-relative path. Path separators are normalized to
/// `/` so the test passes on Windows.
#[tokio::test]
#[serial(cwd)]
async fn test_add_sub_directory_file() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    // Create nested subdirectory structure
    let sub_dir = "a/b/c";
    fs::create_dir_all(sub_dir).unwrap();
    let file_path = "a/b/c/deep.txt";
    fs::write(file_path, "hello deep").unwrap();

    // Execute add command
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![String::from(file_path)],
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

    // Verify the file in nested directory was added to index
    let changes = changes_to_be_committed().await;
    assert!(
        changes
            .new
            .iter()
            .any(|x| x.to_str().unwrap().replace("\\", "/") == file_path),
        "File in nested subdirectory should be added to index"
    );
}

/// `--pathspec-from-file` (newline-separated) stages only the listed paths and
/// merges with any pathspecs passed on the command line.
#[tokio::test]
#[serial(cwd)]
async fn test_add_pathspec_from_file_newline_stages_listed_paths() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("file1.txt", "one\n").unwrap();
    fs::write("file2.txt", "two\n").unwrap();
    fs::write("file3.txt", "three\n").unwrap();
    // Only file1 is listed; file2/file3 stay unstaged. (ADR-PSF-03: a
    // command-line pathspec cannot be combined with `--pathspec-from-file`.)
    fs::write("paths.txt", "file1.txt\n").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        pathspec_from_file: Some(String::from("paths.txt")),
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

    let changes = changes_to_be_committed().await;
    let staged = |name: &str| changes.new.iter().any(|x| x.to_str().unwrap() == name);
    assert!(
        staged("file1.txt"),
        "file1.txt (from file list) should be staged"
    );
    assert!(!staged("file2.txt"), "file2.txt should NOT be staged");
    assert!(!staged("file3.txt"), "file3.txt should NOT be staged");
}

/// `--pathspec-from-file` with `--pathspec-file-nul` reads a NUL-separated list.
#[tokio::test]
#[serial(cwd)]
async fn test_add_pathspec_from_file_nul_stages_listed_paths() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());

    fs::write("keep.txt", "keep\n").unwrap();
    fs::write("skip.txt", "skip\n").unwrap();
    // NUL-separated list naming only keep.txt.
    fs::write("paths.bin", b"keep.txt\0").unwrap();

    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec![],
        all: false,
        update: false,
        refresh: false,
        force: false,
        verbose: false,
        dry_run: false,
        ignore_errors: false,
        pathspec_from_file: Some(String::from("paths.bin")),
        pathspec_file_nul: true,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    })
    .await;

    let changes = changes_to_be_committed().await;
    let staged = |name: &str| changes.new.iter().any(|x| x.to_str().unwrap() == name);
    assert!(
        staged("keep.txt"),
        "keep.txt (from NUL list) should be staged"
    );
    assert!(!staged("skip.txt"), "skip.txt should NOT be staged");
}

/// `--pathspec-file-nul` requires `--pathspec-from-file` (clap `requires`); using
/// it alone is a usage error.
#[test]
fn test_add_pathspec_file_nul_requires_from_file() {
    let repo = create_committed_repo_via_cli();
    let output = run_libra_command(&["add", "--pathspec-file-nul", "."], repo.path());
    assert!(
        !output.status.success(),
        "--pathspec-file-nul without --pathspec-from-file should fail"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("pathspec-from-file"),
        "error should mention the required --pathspec-from-file, got: {stderr}"
    );
}

#[test]
fn test_add_dry_run_short_n_and_d_alias() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    std::fs::write(p.join("new.txt"), "x\n").unwrap();

    // `-n` (Git's short for --dry-run) previews without staging.
    let dry = run_libra_command(&["add", "-n", "new.txt"], p);
    assert_cli_success(&dry, "add -n");
    let status = run_libra_command(&["status", "--short"], p);
    assert!(
        !String::from_utf8_lossy(&status.stdout).contains("A  new.txt"),
        "add -n does not stage the file"
    );

    // `-d` remains a working back-compat alias for --dry-run.
    let dry_d = run_libra_command(&["add", "-d", "new.txt"], p);
    assert_cli_success(&dry_d, "add -d (alias)");
    let status2 = run_libra_command(&["status", "--short"], p);
    assert!(
        !String::from_utf8_lossy(&status2.stdout).contains("A  new.txt"),
        "add -d also does not stage the file"
    );
}

/// `--chmod=+x` sets the executable bit (index mode 100755) on the matched
/// file and `--chmod=-x` clears it (100644), without changing the blob.
#[tokio::test]
#[serial(cwd)]
async fn test_add_chmod_sets_and_clears_exec_bit() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("f.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "f.txt"], p).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
            .status
            .success()
    );

    let mode = |p: &std::path::Path| -> String {
        let out = run_libra_command(&["ls-files", "-s", "f.txt"], p);
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap_or("")
            .to_string()
    };

    assert!(
        run_libra_command(&["add", "--chmod=+x", "f.txt"], p)
            .status
            .success()
    );
    assert_eq!(mode(p), "100755", "--chmod=+x sets the executable bit");
    assert!(
        run_libra_command(&["add", "--chmod=-x", "f.txt"], p)
            .status
            .success()
    );
    assert_eq!(mode(p), "100644", "--chmod=-x clears the executable bit");
}

/// An invalid `--chmod` value is a usage error (exit 129), not a panic.
#[tokio::test]
#[serial(cwd)]
async fn test_add_chmod_invalid_value_errors() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("f.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "f.txt"], p).status.success());

    let out = run_libra_command(&["add", "--chmod=bogus", "f.txt"], p);
    assert_eq!(out.status.code(), Some(129), "invalid --chmod exits 129");
    assert!(String::from_utf8_lossy(&out.stderr).contains("invalid --chmod value"));
}

/// `--renormalize` re-stages tracked files and never stages an untracked file
/// (it implies `-u`).
#[tokio::test]
#[serial(cwd)]
async fn test_add_renormalize_only_tracked() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("tracked.txt"), "x\n").unwrap();
    assert!(
        run_libra_command(&["add", "tracked.txt"], p)
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
            .status
            .success()
    );
    fs::write(p.join("untracked.txt"), "u\n").unwrap();

    assert!(
        run_libra_command(&["add", "--renormalize"], p)
            .status
            .success()
    );
    let status = run_libra_command(&["status", "--short"], p);
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(
        s.lines()
            .any(|l| l.contains("untracked.txt") && l.trim_start().starts_with("??")),
        "untracked file must remain untracked under --renormalize: {s}"
    );
}

/// `--renormalize` stages the deletion of a tracked file removed from the
/// working tree.
#[tokio::test]
#[serial(cwd)]
async fn test_add_renormalize_stages_tracked_deletion() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("gone.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "gone.txt"], p).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
            .status
            .success()
    );
    fs::remove_file(p.join("gone.txt")).unwrap();

    assert!(
        run_libra_command(&["add", "--renormalize"], p)
            .status
            .success()
    );
    let status = run_libra_command(&["status", "--short"], p);
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(
        s.lines()
            .any(|l| l.contains("gone.txt") && l.starts_with("D")),
        "deletion of a tracked file must be staged under --renormalize: {s}"
    );
}

/// `--dry-run --ignore-missing` skips a pathspec that does not exist instead of
/// failing; `--ignore-missing` without `--dry-run` is rejected (Git requires it).
#[tokio::test]
#[serial(cwd)]
async fn test_add_ignore_missing_dry_run_skips() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("real.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "real.txt"], p).status.success());

    let skip = run_libra_command(&["add", "--dry-run", "--ignore-missing", "nope.txt"], p);
    assert!(
        skip.status.success(),
        "missing pathspec must be skipped under --dry-run --ignore-missing"
    );
    assert!(String::from_utf8_lossy(&skip.stderr).contains("--ignore-missing"));

    // Without --dry-run the flag is rejected up front.
    let bad = run_libra_command(&["add", "--ignore-missing", "nope.txt"], p);
    assert_eq!(
        bad.status.code(),
        Some(129),
        "--ignore-missing requires --dry-run"
    );
}

/// Regression: a chmod-only change (same blob, new mode) is detected by
/// `status` as staged and can be committed — the committed tree carries 100755.
#[tokio::test]
#[serial(cwd)]
async fn test_add_chmod_only_change_is_committable() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("s.sh"), "echo hi\n").unwrap();
    assert!(run_libra_command(&["add", "s.sh"], p).status.success());
    assert!(
        run_libra_command(&["commit", "-m", "base", "--no-verify"], p)
            .status
            .success()
    );

    assert!(
        run_libra_command(&["add", "--chmod=+x", "s.sh"], p)
            .status
            .success()
    );
    // status must surface the mode-only change as staged...
    let status = run_libra_command(&["status", "--short"], p);
    let s = String::from_utf8_lossy(&status.stdout);
    assert!(
        s.lines().any(|l| l.contains("s.sh") && l.starts_with('M')),
        "chmod-only change must show as staged-modified: {s}"
    );
    // ...and commit must accept it (not "nothing to commit").
    let commit = run_libra_command(&["commit", "-m", "chmod", "--no-verify"], p);
    assert!(
        commit.status.success(),
        "chmod-only change must be committable: {}",
        String::from_utf8_lossy(&commit.stderr)
    );
    let mode = run_libra_command(&["ls-files", "-s", "s.sh"], p);
    assert!(
        String::from_utf8_lossy(&mode.stdout).starts_with("100755"),
        "committed entry carries the executable bit: {}",
        String::from_utf8_lossy(&mode.stdout)
    );
}

/// `--json --dry-run --ignore-missing` exposes the skipped pathspec as a
/// machine-readable `missing` list (not just a stderr warning).
#[tokio::test]
#[serial(cwd)]
async fn test_add_ignore_missing_json_exposes_skipped() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("real.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "real.txt"], p).status.success());

    let out = run_libra_command(
        &["add", "--json", "--dry-run", "--ignore-missing", "nope.txt"],
        p,
    );
    assert!(out.status.success());
    let json = parse_json_stdout(&out);
    let missing = &json["data"]["missing"];
    assert_eq!(
        missing.as_array().map(|a| a.len()),
        Some(1),
        "missing list has the skipped pathspec: {json}"
    );
    assert_eq!(missing[0], "nope.txt");
}

/// `--exit-code-on-warning` must honor an `--ignore-missing` skip: a skipped
/// pathspec is a warning, so the process exits non-zero under that contract.
#[tokio::test]
#[serial(cwd)]
async fn test_add_ignore_missing_triggers_warning_exit() {
    let dir = tempdir().unwrap();
    test::setup_with_new_libra_in(dir.path()).await;
    let p = dir.path();
    let _guard = test::ChangeDirGuard::new(p);

    fs::write(p.join("real.txt"), "x\n").unwrap();
    assert!(run_libra_command(&["add", "real.txt"], p).status.success());

    // A skip under --ignore-missing is a warning -> non-zero exit.
    let warned = run_libra_command(
        &[
            "--exit-code-on-warning",
            "add",
            "--dry-run",
            "--ignore-missing",
            "nope.txt",
        ],
        p,
    );
    assert!(
        !warned.status.success(),
        "a skipped pathspec must trip --exit-code-on-warning"
    );
    // No skip -> clean exit under the same contract.
    let clean = run_libra_command(
        &["--exit-code-on-warning", "add", "--dry-run", "real.txt"],
        p,
    );
    assert!(clean.status.success(), "no warning -> success exit");
}

fn t2207_conflicted_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    for name in ["file1.txt", "file2.txt", "file3.txt", "file4.txt"] {
        fs::write(p.join(name), "base\n").unwrap();
    }
    assert_cli_success(
        &run_libra_command(
            &["add", "file1.txt", "file2.txt", "file3.txt", "file4.txt"],
            p,
        ),
        "add base files",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "commit initial",
    );
    assert_cli_success(&run_libra_command(&["branch", "topic"], p), "branch topic");
    fs::write(p.join("file1.txt"), "ours 1\n").unwrap();
    fs::write(p.join("file2.txt"), "ours 2\n").unwrap();
    fs::write(p.join("file3.txt"), "ours 3\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file1.txt", "file2.txt", "file3.txt"], p),
        "add ours",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
        "commit ours",
    );
    assert_cli_success(&run_libra_command(&["switch", "topic"], p), "switch topic");
    fs::write(p.join("file1.txt"), "theirs 1\n").unwrap();
    fs::write(p.join("file2.txt"), "theirs 2\n").unwrap();
    fs::write(p.join("file3.txt"), "theirs 3\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "file1.txt", "file2.txt", "file3.txt"], p),
        "add theirs",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
        "commit theirs",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let merge = run_libra_command(&["merge", "topic"], p);
    assert!(
        !merge.status.success(),
        "expected a content conflict, stderr:\n{}",
        String::from_utf8_lossy(&merge.stderr)
    );
    repo
}

fn ls_unmerged(p: &std::path::Path, path: &str) -> String {
    let out = if path.is_empty() {
        run_libra_command(&["ls-files", "-u"], p)
    } else {
        run_libra_command(&["ls-files", "-u", path], p)
    };
    assert_cli_success(&out, "ls-files -u");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn ls_staged(p: &std::path::Path, path: &str) -> String {
    let out = run_libra_command(&["ls-files", "-s", path], p);
    assert_cli_success(&out, "ls-files -s");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn unmerged_line_count(text: &str) -> usize {
    text.lines().filter(|line| !line.is_empty()).count()
}

fn index_bytes(p: &std::path::Path) -> Vec<u8> {
    fs::read(p.join(".libra/index")).expect("read index")
}

/// Port of git `t/t2207-add-resolved.sh` (R1–R10 / AU-06).
#[test]
fn test_t2207_add_resolved_matrix() {
    // R6: option conflict does not need a merge; still run inside a repo.
    {
        let repo = tempdir().unwrap();
        init_repo_via_cli(repo.path());
        let with_u = run_libra_command(&["add", "--resolved", "-u"], repo.path());
        assert_eq!(with_u.status.code(), Some(129), "resolved -u exits 129");
        let err = String::from_utf8_lossy(&with_u.stderr);
        assert!(
            err.contains("cannot be used together"),
            "resolved -u diagnostic: {err}"
        );
        let with_a = run_libra_command(&["add", "--resolved", "-A"], repo.path());
        assert_eq!(with_a.status.code(), Some(129), "resolved -A exits 129");
        let err = String::from_utf8_lossy(&with_a.stderr);
        assert!(
            err.contains("cannot be used together"),
            "resolved -A diagnostic: {err}"
        );
        let with_p = run_libra_command(&["add", "--resolved", "-p"], repo.path());
        assert_eq!(with_p.status.code(), Some(129), "resolved -p exits 129");
        let err = String::from_utf8_lossy(&with_p.stderr);
        assert!(
            err.contains("cannot be used together"),
            "resolved -p diagnostic: {err}"
        );
    }

    // R7: no unmerged entries → success, no index write.
    {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join("clean.txt"), "ok\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "clean.txt"], p), "add clean");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "clean", "--no-verify"], p),
            "commit clean",
        );
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "--resolved"], p);
        assert_cli_success(&out, "resolved with no unmerged paths");
        assert_eq!(index_bytes(p), before, "R7 must not rewrite the index");
    }

    // R1: leftover markers refuse the whole operation and leave the index.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "--resolved"], p);
        assert!(!out.status.success(), "R1 must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("the following paths still have conflict markers:"),
            "R1 message: {err}"
        );
        assert!(err.contains("file2.txt"), "R1 lists file2: {err}");
        assert!(err.contains("file3.txt"), "R1 lists file3: {err}");
        assert_eq!(index_bytes(p), before, "R1 zero index writes");
        assert_eq!(unmerged_line_count(&ls_unmerged(p, "file1.txt")), 3);
    }

    // R8 dry-run with leftover markers still fails; with all resolved, no write.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        let dry_fail = run_libra_command(&["add", "--dry-run", "--resolved"], p);
        assert!(
            !dry_fail.status.success(),
            "dry-run still checks markers: {}",
            String::from_utf8_lossy(&dry_fail.stderr)
        );
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        fs::write(p.join("file2.txt"), "resolved 2\n").unwrap();
        fs::write(p.join("file3.txt"), "resolved 3\n").unwrap();
        let before = index_bytes(p);
        let dry_ok = run_libra_command(&["add", "--dry-run", "--resolved"], p);
        assert_cli_success(&dry_ok, "dry-run resolved after markers removed");
        assert_eq!(index_bytes(p), before, "R8 dry-run must not write");
        assert!(!ls_unmerged(p, "").trim().is_empty(), "still unmerged");
    }

    // R2: all markers gone → stages collapse to stage 0.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        fs::write(p.join("file2.txt"), "resolved 2\n").unwrap();
        fs::write(p.join("file3.txt"), "resolved 3\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "--resolved"], p),
            "resolved all files",
        );
        assert!(ls_unmerged(p, "").trim().is_empty(), "R2 ls-files -u empty");
        assert_eq!(unmerged_line_count(&ls_staged(p, "file1.txt")), 1);
        assert_eq!(unmerged_line_count(&ls_staged(p, "file2.txt")), 1);
        assert_eq!(unmerged_line_count(&ls_staged(p, "file3.txt")), 1);
    }

    // R3: unconflicted dirty file is left unstaged.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        let mut file4 = fs::read_to_string(p.join("file4.txt")).unwrap();
        file4.push_str("unconflicted local change\n");
        fs::write(p.join("file4.txt"), &file4).unwrap();
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        fs::write(p.join("file2.txt"), "resolved 2\n").unwrap();
        fs::write(p.join("file3.txt"), "resolved 3\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "--resolved"], p),
            "resolved ignoring file4",
        );
        assert!(ls_unmerged(p, "").trim().is_empty());
        let diff = run_libra_command(&["diff", "file4.txt"], p);
        assert_cli_success(&diff, "diff file4");
        let diff_text = String::from_utf8_lossy(&diff.stdout);
        assert!(
            diff_text.contains("unconflicted local change"),
            "file4 stays unstaged: {diff_text}"
        );
        let cached = run_libra_command(&["diff", "--cached", "file4.txt"], p);
        assert_cli_success(&cached, "diff --cached file4");
        assert!(
            String::from_utf8_lossy(&cached.stdout).trim().is_empty(),
            "file4 must not be cached"
        );
    }

    // R4: deleted conflict file is removed from the index.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        fs::remove_file(p.join("file2.txt")).unwrap();
        fs::write(p.join("file3.txt"), "resolved 3\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "--resolved"], p),
            "resolved with deletion",
        );
        assert!(
            ls_staged(p, "file2.txt").trim().is_empty(),
            "R4 file2 gone from index"
        );
    }

    // R5: pathspec limits which unmerged path is resolved.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        fs::write(p.join("file1.txt"), "resolved 1\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "--resolved", "file1.txt"], p),
            "resolved pathspec file1",
        );
        assert!(
            ls_unmerged(p, "file1.txt").trim().is_empty(),
            "file1 resolved"
        );
        assert_eq!(unmerged_line_count(&ls_unmerged(p, "file2.txt")), 3);
    }

    // R9: binary worktree content (NUL before any marker) is not treated as
    // leftover markers. R10: --json reports resolved paths as modified.
    {
        let repo = t2207_conflicted_repo();
        let p = repo.path();
        fs::write(p.join("file1.txt"), b"\0binary-resolved").unwrap();
        fs::write(p.join("file2.txt"), "resolved 2\n").unwrap();
        fs::write(p.join("file3.txt"), "resolved 3\n").unwrap();
        let json = run_libra_command(&["--json", "add", "--resolved"], p);
        assert_cli_success(&json, "json resolved");
        let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json stdout");
        let modified = value["data"]["modified"]
            .as_array()
            .expect("modified array");
        let names: Vec<&str> = modified.iter().filter_map(|v| v.as_str()).collect();
        assert!(
            names.contains(&"file1.txt")
                && names.contains(&"file2.txt")
                && names.contains(&"file3.txt"),
            "json modified: {names:?}"
        );
        assert!(
            value["data"]["added"]
                .as_array()
                .map(|a| a.is_empty())
                .unwrap_or(false),
            "resolved paths are modified, not added"
        );
        assert!(ls_unmerged(p, "").trim().is_empty());
    }
}

fn run_libra_env(
    args: &[&str],
    cwd: &std::path::Path,
    extra: &[(&str, &str)],
) -> std::process::Output {
    spawn_libra_command_with_env(args, cwd, extra)
        .wait_with_output()
        .expect("wait libra")
}

fn committed_top_and_untracked_baz() -> tempfile::TempDir {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("top"), "tracked\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "top"], p), "add top");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("top"), "tracked\nmodified\n").unwrap();
    fs::write(p.join("baz"), "untracked\n").unwrap();
    repo
}

/// AU-01 / M-UPD: `add -u` pathspec must name index-known paths.
#[test]
fn test_add_update_untracked_pathspec_fails_atomically_matrix() {
    // U1/U2: untracked `baz` fails the whole `add -u` and leaves the index.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "-u", "baz", "top"], p);
        assert!(!out.status.success(), "U1 must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("pathspec 'baz' did not match any file(s) known to the index"),
            "U1 diagnostic: {err}"
        );
        assert_eq!(index_bytes(p), before, "U1 zero index writes");
        let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
        assert!(
            String::from_utf8_lossy(&cached.stdout).trim().is_empty(),
            "U1 nothing staged"
        );

        let out = run_libra_command(&["add", "-u", "baz"], p);
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .contains("did not match any file(s) known to the index")
        );
        let out = run_libra_command(&["add", "-u", "top", "baz"], p);
        assert!(!out.status.success());
        assert_eq!(index_bytes(p), before);
    }

    // U3: glob that matches nothing in the index.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "-u", "b*", "top"], p);
        assert!(!out.status.success(), "U3 glob must fail");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("pathspec 'b*' did not match any files"),
            "U3 diagnostic: {err}"
        );
        assert_eq!(index_bytes(p), before);
    }

    // U4: missing pathspec.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "-u", "nothere"], p);
        assert!(!out.status.success(), "U4 must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("did not match any files"),
            "U4 diagnostic"
        );
        assert_eq!(index_bytes(p), before);
    }

    // U5: dry-run still fails before preview / writes.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "-u", "-n", "baz", "top"], p);
        assert!(!out.status.success(), "U5 dry-run must fail");
        assert!(
            String::from_utf8_lossy(&out.stdout).trim().is_empty(),
            "U5 no preview before failure: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert_eq!(index_bytes(p), before);
    }

    // U6: --ignore-errors skips the unknown pathspec and stages the rest.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let out = run_libra_command(&["add", "-u", "--ignore-errors", "baz", "top"], p);
        assert_cli_success(&out, "U6 ignore-errors");
        let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
        let names = String::from_utf8_lossy(&cached.stdout);
        assert!(names.contains("top"), "U6 staged top: {names}");
        assert!(!names.contains("baz"), "U6 did not stage baz: {names}");
    }

    // U7: without -u, untracked baz is a valid add candidate.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["add", "baz", "top"], p),
            "U7 add without -u",
        );
        let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
        let names = String::from_utf8_lossy(&cached.stdout);
        assert!(names.contains("baz") && names.contains("top"), "{names}");
    }

    // U9: JSON envelope uses LBR-CLI-003.
    {
        let repo = committed_top_and_untracked_baz();
        let p = repo.path();
        let out = run_libra_command(&["--json", "add", "-u", "baz", "top"], p);
        assert!(!out.status.success());
        let blob = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(blob.contains("LBR-CLI-003"), "U9 error code: {blob}");
    }
}

fn one_file_conflict_repo() -> tempfile::TempDir {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("c.txt"), "base\n").unwrap();
    fs::write(p.join("bystander.txt"), "side\n").unwrap();
    fs::write(p.join("k.txt"), "keep\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "c.txt", "bystander.txt", "k.txt"], p),
        "add base",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    assert_cli_success(&run_libra_command(&["branch", "other"], p), "branch other");
    fs::write(p.join("c.txt"), "ours\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add ours");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "ours", "--no-verify"], p),
        "commit ours",
    );
    assert_cli_success(&run_libra_command(&["switch", "other"], p), "switch other");
    fs::write(p.join("c.txt"), "theirs\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "add theirs");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "theirs", "--no-verify"], p),
        "commit theirs",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    let merge = run_libra_command(&["merge", "other"], p);
    assert!(!merge.status.success(), "expected conflict");
    repo
}

/// AU-02 / M-UNM: staging an unmerged path writes stage 0 and drops 1–3.
#[test]
fn test_add_resolves_unmerged_entries_matrix() {
    // N1: explicit add of a resolved conflict path.
    {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        fs::write(p.join("c.txt"), "resolved\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "c.txt"], p), "N1 add c.txt");
        assert!(ls_unmerged(p, "c.txt").trim().is_empty(), "N1 no UU");
        assert_eq!(unmerged_line_count(&ls_staged(p, "c.txt")), 1);
        let json = run_libra_command(&["--json", "status", "--short"], p);
        // status --short after resolve should not show UU
        let short = run_libra_command(&["status", "--short"], p);
        let text = String::from_utf8_lossy(&short.stdout);
        assert!(!text.contains("UU c.txt"), "N1 status after add: {text}");
        let _ = json;
    }

    // N2/N3: -A / . / -u also resolve unmerged paths.
    for args in [vec!["add", "-A"], vec!["add", "."], vec!["add", "-u"]] {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        fs::write(p.join("c.txt"), "resolved\n").unwrap();
        assert_cli_success(&run_libra_command(&args, p), &format!("N2/N3 {args:?}"));
        assert!(
            ls_unmerged(p, "c.txt").trim().is_empty(),
            "{args:?} left unmerged"
        );
    }

    // N4: leftover markers are still staged by ordinary add.
    {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        assert_cli_success(
            &run_libra_command(&["add", "-u", "c.txt"], p),
            "N4 add -u with markers",
        );
        assert!(ls_unmerged(p, "c.txt").trim().is_empty());
    }

    // N6: deleted conflict path is removed from the index.
    {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        fs::remove_file(p.join("c.txt")).unwrap();
        assert_cli_success(&run_libra_command(&["add", "-u"], p), "N6 add -u delete");
        assert!(ls_staged(p, "c.txt").trim().is_empty());
    }

    // N7: dry-run previews the unmerged path and does not write.
    {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        fs::write(p.join("c.txt"), "resolved\n").unwrap();
        let before = index_bytes(p);
        let out = run_libra_command(&["add", "-u", "-n"], p);
        assert_cli_success(&out, "N7 dry-run");
        assert_eq!(index_bytes(p), before);
        assert!(!ls_unmerged(p, "c.txt").trim().is_empty());
        let preview = String::from_utf8_lossy(&out.stdout);
        assert!(
            preview.contains("c.txt"),
            "N7 preview includes unmerged path: {preview}"
        );
    }

    // N9: JSON classifies the resolved path as modified.
    {
        let repo = one_file_conflict_repo();
        let p = repo.path();
        fs::write(p.join("c.txt"), "resolved\n").unwrap();
        let json = run_libra_command(&["--json", "add", "c.txt"], p);
        assert_cli_success(&json, "N9 json add");
        let value: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
        let modified = value["data"]["modified"].as_array().expect("modified");
        assert!(
            modified.iter().any(|v| v.as_str() == Some("c.txt")),
            "N9 modified: {modified:?}"
        );
        assert!(
            value["data"]["added"]
                .as_array()
                .is_some_and(|a| a.is_empty()),
            "N9 not added"
        );
    }
}

/// AU-02 N5 / issue #493: deleting a bystander during a conflict does not
/// rename-pair, and `add -u` is silent. Ports `t2200-add-update.sh#18`
/// verbatim: `git add -u >out && test_must_be_empty out`, then `ls-files -u`
/// empty, only `conflict.txt` tracked, and `diff-files --name-only` empty.
#[test]
fn test_t2200_add_u_avoids_rename_pairing_on_unmerged_paths() {
    let repo = one_file_conflict_repo();
    let p = repo.path();
    fs::write(p.join("c.txt"), "resolved\n").unwrap();
    fs::remove_file(p.join("bystander.txt")).unwrap();
    let add = run_libra_command(&["add", "-u"], p);
    assert_cli_success(&add, "N5 add -u");
    // #493 AC 1: `test_must_be_empty out` — a removed non-merged path must not
    // be reported, and the resolution must not print anything.
    assert!(
        add.stdout.is_empty(),
        "add -u must emit no stdout while resolving unmerged paths: {}",
        String::from_utf8_lossy(&add.stdout)
    );
    assert!(ls_unmerged(p, "").trim().is_empty(), "N5 no unmerged");
    let listed = run_libra_command(&["ls-files", "bystander.txt", "c.txt"], p);
    assert_cli_success(&listed, "ls-files");
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("c.txt"), "{text}");
    assert!(!text.contains("bystander.txt"), "{text}");
}

/// Issue #493 AC 3: the faithful `t2200-add-update.sh#18` shape — two files
/// with IDENTICAL content, a conflicting edit on one, the other deleted during
/// the merge — so that `add -u` has a rename-pairing opportunity. Ports the
/// upstream tail verbatim: `add -u` silent, `ls-files -u` empty, only
/// `conflict.txt` tracked, `diff-files --name-only` empty.
#[test]
fn test_t2200_18_add_u_silent_and_clean_after_unmerged_resolution() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    // 100 identical lines in both files, so delete-vs-modify is rename-shaped.
    let identical: String = (1..=100)
        .map(|line| format!("line {line}: same text\n"))
        .collect();
    fs::write(p.join("conflict.txt"), &identical).unwrap();
    fs::write(p.join("bystander.txt"), &identical).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt", "bystander.txt"], p),
        "stage the identical pair",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
        "initial commit",
    );

    let edit_line_50 = |replacement: &str| {
        let edited: String = identical
            .lines()
            .map(|line| {
                if line.starts_with("line 50:") {
                    format!("line 50: {replacement}")
                } else {
                    line.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(p.join("conflict.txt"), format!("{edited}\n")).unwrap();
    };

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "feature"], p),
        "new branch",
    );
    edit_line_50("FEATURE");
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "stage feature",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "feature", "--no-verify"], p),
        "feature commit",
    );

    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "back to main");
    edit_line_50("MAIN");
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "stage main",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main", "--no-verify"], p),
        "main commit",
    );

    let merge = run_libra_command(&["merge", "feature"], p);
    assert!(
        !merge.status.success(),
        "the merge must conflict: {}",
        String::from_utf8_lossy(&merge.stdout)
    );

    fs::remove_file(p.join("bystander.txt")).unwrap();
    let add = run_libra_command(&["add", "-u"], p);
    assert_cli_success(&add, "add -u");
    // AC 1: `test_must_be_empty out`.
    assert!(
        add.stdout.is_empty(),
        "add -u must emit no stdout: {}",
        String::from_utf8_lossy(&add.stdout)
    );
    // AC 2/3: no rename pairing, nothing unmerged, only conflict.txt tracked.
    assert!(
        ls_unmerged(p, "").trim().is_empty(),
        "no unmerged entries may remain: {}",
        ls_unmerged(p, "")
    );
    let listed = run_libra_command(&["ls-files", "bystander.txt", "conflict.txt"], p);
    assert_cli_success(&listed, "ls-files paths");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout).trim(),
        "conflict.txt",
        "only conflict.txt stays tracked"
    );
    let diff = run_libra_command(&["diff-files", "--name-only"], p);
    assert_cli_success(&diff, "diff-files --name-only");
    assert!(
        String::from_utf8_lossy(&diff.stdout).trim().is_empty(),
        "diff-files --name-only must be empty: {}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

/// AU-03 / M-OUT: default add is silent when stdout is not a terminal.
#[test]
fn test_add_default_output_silent_when_not_terminal_matrix() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "a\n").unwrap();

    // O1: piped CLI stdout is empty on a successful default add.
    let out = run_libra_command(&["add", "a.txt"], p);
    assert_cli_success(&out, "O1 add");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "O1 stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // O3: -v still prints.
    fs::write(p.join("b.txt"), "b\n").unwrap();
    let verbose = run_libra_command(&["add", "-v", "b.txt"], p);
    assert_cli_success(&verbose, "O3 -v");
    assert!(
        !String::from_utf8_lossy(&verbose.stdout).trim().is_empty(),
        "O3 -v should print"
    );

    // O4: dry-run still prints.
    fs::write(p.join("c.txt"), "c\n").unwrap();
    let dry = run_libra_command(&["add", "-n", "c.txt"], p);
    assert_cli_success(&dry, "O4 dry-run");
    assert!(
        String::from_utf8_lossy(&dry.stdout).contains("c.txt"),
        "O4 dry-run preview"
    );

    // O2: forcing the TTY helper emits the existing summary.
    fs::write(p.join("d.txt"), "d\n").unwrap();
    let tty = run_libra_env(&["add", "d.txt"], p, &[("LIBRA_ADD_TTY", "1")]);
    assert_cli_success(&tty, "O2 LIBRA_ADD_TTY");
    assert!(
        String::from_utf8_lossy(&tty.stdout).contains("d.txt"),
        "O2 tty summary: {}",
        String::from_utf8_lossy(&tty.stdout)
    );
}

/// AU-04 / M-LIT: global `--literal-pathspecs` for `add`.
#[test]
fn test_literal_pathspecs_global_add_matrix() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    // NTFS forbids `*.txt`, so Windows uses `[a].txt`: a valid file name that
    // is still a real glob metacharacter (`[a]` matches `a.txt`).
    #[cfg(unix)]
    let (literal_name, glob_match_name) = ("*.txt", "x.txt");
    #[cfg(not(unix))]
    let (literal_name, glob_match_name) = ("[a].txt", "a.txt");
    fs::write(p.join(glob_match_name), "x\n").unwrap();
    fs::write(p.join(literal_name), "star\n").unwrap();

    // L4: literal mode only stages the file literally named like the pattern.
    let out = run_libra_command(&["--literal-pathspecs", "add", "--", literal_name], p);
    assert_cli_success(&out, "L4 literal add");
    let cached = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let names = String::from_utf8_lossy(&cached.stdout);
    assert!(names.contains(literal_name), "{names}");
    assert!(!names.contains(glob_match_name), "{names}");

    // L8: flag after the subcommand is accepted.
    let after = run_libra_command(
        &["add", "--literal-pathspecs", "-n", "--", glob_match_name],
        p,
    );
    assert_cli_success(&after, "L8 flag after subcommand");

    // L7: --no-literal-pathspecs restores glob.
    let restored = run_libra_command(
        &[
            "--literal-pathspecs",
            "--no-literal-pathspecs",
            "add",
            "-n",
            "--",
            literal_name,
        ],
        p,
    );
    assert_cli_success(&restored, "L7 restore glob");
    let preview = String::from_utf8_lossy(&restored.stdout);
    assert!(
        preview.contains(glob_match_name) || preview.contains(literal_name),
        "L7 glob preview: {preview}"
    );
}

/// M-GUARD G1: one `add` of 300 modified files stages everything without a
/// lock timeout or drain warning. The slow-consumer interleaving itself is
/// covered by the in-process `client_storage` test control so the CLI has no
/// environment-controlled capture-writer behavior.
#[test]
fn test_add_batch_survives_index_consumer() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    for i in 0..300 {
        fs::write(p.join(format!("f{i:03}.txt")), "base\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "stage base files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base files",
    );
    for i in 0..300 {
        fs::write(p.join(format!("f{i:03}.txt")), "modified\n").unwrap();
    }

    let out = run_libra_command(&["add", "."], p);
    assert_cli_success(&out, "batch add with index consumer");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("timed out"),
        "no lock timeout may be reported: {stderr}"
    );
    assert!(
        !stderr.contains("did not drain"),
        "the queued updates must drain within the child's budget: {stderr}"
    );

    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    let names = String::from_utf8_lossy(&staged.stdout);
    assert_eq!(
        names.lines().count(),
        300,
        "all 300 modified files must be staged: {names}"
    );
}

/// M-GUARD G3: the issue's original shape — 132 stale zero-byte lock files
/// (one generation lock plus 131 shard locks) — must not break a 33-file
/// batch add. Lock files that merely exist (no live holder) never block.
#[test]
fn test_add_batch_with_stale_lock_files() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    let locks_dir = p.join(".libra").join("object-index-repair-locks");
    fs::create_dir_all(&locks_dir).unwrap();
    fs::write(locks_dir.join("object-index-repair-generation.lock"), b"").unwrap();
    for i in 0..131u32 {
        fs::write(locks_dir.join(format!("{i:04x}.lock")), b"").unwrap();
    }
    for i in 0..33 {
        fs::write(p.join(format!("g{i:02}.txt")), format!("content {i}\n")).unwrap();
    }

    let out = run_libra_command(&["add", "."], p);
    assert_cli_success(&out, "batch add with 132 stale lock files");
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    let names = String::from_utf8_lossy(&staged.stdout);
    assert_eq!(
        names.lines().count(),
        33,
        "all 33 files must be staged: {names}"
    );
}

/// Concurrent index writers are mutually exclusive and the loser reports a
/// retryable conflict instead of the generic internal-invariant code.
#[test]
fn concurrent_add_reports_retryable_scope_lease_conflict() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(
        p.join("concurrent-a.txt"),
        "a
",
    )
    .unwrap();
    fs::write(
        p.join("concurrent-b.txt"),
        "b
",
    )
    .unwrap();

    let ready = p.join("operation-lease-ready");
    let ready_text = ready.to_string_lossy().into_owned();
    let holder = spawn_libra_command_with_env(
        &["add", "concurrent-a.txt"],
        p,
        &[
            ("LIBRA_TEST_HOLD_CLAIM_MS", "3000"),
            ("LIBRA_TEST_HOLD_CLAIM_READY_PATH", &ready_text),
        ],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !ready.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "first writer never acquired the operation lease"
        );
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let contender = run_libra_command(&["add", "concurrent-b.txt"], p);
    let holder = holder
        .wait_with_output()
        .expect("wait for the first index writer");

    assert_cli_success(&holder, "first concurrent add");
    assert!(
        !contender.status.success(),
        "the second concurrent add must be rejected"
    );
    let stderr = String::from_utf8_lossy(&contender.stderr);
    assert!(stderr.contains("Error-Code: LBR-CONFLICT-002"), "{stderr}");
    assert!(stderr.contains("operation-v2.lock"), "{stderr}");
    assert!(stderr.contains("wait for the other operation"), "{stderr}");
    assert!(!stderr.contains("LBR-INTERNAL-001"), "{stderr}");

    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "read the final staged snapshot");
    assert_eq!(
        String::from_utf8_lossy(&staged.stdout).trim(),
        "concurrent-a.txt"
    );
    let status = run_libra_command(&["status", "--short"], p);
    assert_cli_success(&status, "read the final worktree status");
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("?? concurrent-b.txt"), "{status}");
}

/// M-DIAG D1 (R2' shape): when another live process holds the generation
/// lock, `add` times out with a diagnostic that names the holder (pid and
/// purpose) and explains that lock files must not be deleted.
#[cfg(unix)]
#[test]
fn test_add_lock_timeout_names_foreign_holder() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("held.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "held.txt"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("held.txt"), "modified\n").unwrap();

    let gen_lock = p
        .join(".libra")
        .join("object-index-repair-locks")
        .join("object-index-repair-generation.lock");
    let mut helper = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "command::add_test::test_add_foreign_lock_holder_helper",
            "--exact",
            "--nocapture",
        ])
        .env("LIBRA_TEST_ADD_LOCK_HOLD_PATH", &gen_lock)
        .spawn()
        .expect("spawn foreign lock holder helper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fs::read_to_string(&gen_lock).map_or(true, |c| !c.contains("marker_publication")) {
        assert!(
            std::time::Instant::now() < deadline,
            "helper never wrote holder metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let out = run_libra_command(&["add", "held.txt"], p);
    assert!(
        !out.status.success(),
        "add must fail while the foreign holder holds the generation lock"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("another live Libra process (pid"),
        "{stderr}"
    );
    assert!(stderr.contains("marker_publication"), "{stderr}");
    assert!(
        stderr.contains("must not be deleted"),
        "the D4 lock-file note must be present: {stderr}"
    );

    let _ = helper.kill();
    let _ = helper.wait();
}

/// Helper process for `test_add_lock_timeout_names_foreign_holder`: holds the
/// generation lock with `marker_publication` metadata until killed. Regular
/// test runs return immediately (no env var set).
#[cfg(unix)]
#[test]
fn test_add_foreign_lock_holder_helper() {
    let Ok(path) = std::env::var("LIBRA_TEST_ADD_LOCK_HOLD_PATH") else {
        return;
    };
    use std::{io::Write, os::fd::AsRawFd};

    let path = std::path::PathBuf::from(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    // SAFETY: flock on an owned descriptor held until the process is killed.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(result, 0, "integration test helper flock must succeed");
    let metadata = format!(
        "{{\"pid\":{},\"purpose\":\"marker_publication\",\"started_at_ms\":{},\"invocation\":\"helper\"}}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    file.set_len(0).unwrap();
    file.write_all(metadata.as_bytes()).unwrap();
    file.flush().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(60));
}

/// Helper process for the M-WAIT integration tests: holds the generation lock
/// with `marker_publication` metadata for LIBRA_TEST_ADD_LOCK_HOLD_SECS
/// seconds (default 5), then exits and releases the lock. Regular test runs
/// return immediately (no env var set).
#[cfg(unix)]
#[test]
fn test_add_releasing_lock_holder_helper() {
    let Ok(path) = std::env::var("LIBRA_TEST_ADD_LOCK_HOLD_PATH") else {
        return;
    };
    let hold_secs: u64 = std::env::var("LIBRA_TEST_ADD_LOCK_HOLD_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    use std::{io::Write, os::fd::AsRawFd};

    let path = std::path::PathBuf::from(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    // SAFETY: flock on an owned descriptor held until process exit.
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    assert_eq!(result, 0, "releasing helper flock must succeed");
    let metadata = format!(
        "{{\"pid\":{},\"purpose\":\"marker_publication\",\"started_at_ms\":{},\"invocation\":\"helper\"}}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
    );
    file.set_len(0).unwrap();
    file.write_all(metadata.as_bytes()).unwrap();
    file.flush().unwrap();
    std::thread::sleep(std::time::Duration::from_secs(hold_secs));
}

/// M-WAIT W1: a foreign holder that releases after 5 seconds must make `add`
/// wait (10-second budget) and then succeed without a lock timeout.
#[cfg(unix)]
#[test]
fn test_add_waits_for_foreign_generation_lock_holder() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("held.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "held.txt"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("held.txt"), "modified\n").unwrap();

    let gen_lock = p
        .join(".libra")
        .join("object-index-repair-locks")
        .join("object-index-repair-generation.lock");
    let mut helper = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "command::add_test::test_add_releasing_lock_holder_helper",
            "--exact",
            "--nocapture",
        ])
        .env("LIBRA_TEST_ADD_LOCK_HOLD_PATH", &gen_lock)
        .env("LIBRA_TEST_ADD_LOCK_HOLD_SECS", "5")
        .spawn()
        .expect("spawn releasing lock holder helper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fs::read_to_string(&gen_lock).map_or(true, |c| !c.contains("marker_publication")) {
        assert!(
            std::time::Instant::now() < deadline,
            "helper never wrote holder metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let started = std::time::Instant::now();
    let out = run_libra_command(&["add", "held.txt"], p);
    assert_cli_success(&out, "add must wait out a short foreign holder");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= std::time::Duration::from_secs(3),
        "add must actually have waited for the holder: {elapsed:?}"
    );
    assert!(
        elapsed < std::time::Duration::from_secs(12),
        "add must succeed inside the 10s budget: {elapsed:?}"
    );

    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    let names = String::from_utf8_lossy(&staged.stdout);
    assert!(names.contains("held.txt"), "{names}");
    let _ = helper.wait();
}

/// M-WAIT W4/W5: while a foreign holder keeps the generation lock busy, the
/// read-only `status` command must not wait for it and must not emit a replay
/// warning; after the holder releases, `add` succeeds.
#[cfg(unix)]
#[test]
fn test_status_loop_during_batch_add_emits_no_replay_warning() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("held.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "held.txt"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("held.txt"), "modified\n").unwrap();

    let gen_lock = p
        .join(".libra")
        .join("object-index-repair-locks")
        .join("object-index-repair-generation.lock");
    let mut helper = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .args([
            "command::add_test::test_add_releasing_lock_holder_helper",
            "--exact",
            "--nocapture",
        ])
        .env("LIBRA_TEST_ADD_LOCK_HOLD_PATH", &gen_lock)
        .env("LIBRA_TEST_ADD_LOCK_HOLD_SECS", "8")
        .spawn()
        .expect("spawn holding lock holder helper");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while fs::read_to_string(&gen_lock).map_or(true, |c| !c.contains("marker_publication")) {
        assert!(
            std::time::Instant::now() < deadline,
            "helper never wrote holder metadata"
        );
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    for _ in 0..2 {
        let started = std::time::Instant::now();
        let out = run_libra_command(&["status"], p);
        assert_cli_success(&out, "status must succeed while the lock is busy");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.contains("replay") && !stderr.contains("repair"),
            "no replay warning while the lock is busy: {stderr}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "status must not wait for the busy generation lock"
        );
    }

    let _ = helper.wait();
    let out = run_libra_command(&["add", "held.txt"], p);
    assert_cli_success(&out, "add succeeds after the holder released");
}

/// M-BATCH B1: a 3000-file batch `add` publishes markers in bounded batches —
/// the generation lock acquisition count must stay at ⌈3000/256⌉ + a small
/// constant, not one lock per object.
#[test]
fn test_add_3000_files_bounded_generation_lock_acquisitions() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    for i in 0..3000 {
        fs::write(p.join(format!("f{i:04}.txt")), "base\n").unwrap();
    }
    assert_cli_success(&run_libra_command(&["add", "."], p), "stage base files");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base files",
    );
    for i in 0..3000 {
        fs::write(p.join(format!("f{i:04}.txt")), "modified\n").unwrap();
    }

    let count_path = p.join("generation-lock-count.txt");
    let out = spawn_libra_command_with_env(
        &["add", "."],
        p,
        &[(
            "LIBRA_TEST_OBJECT_INDEX_GENERATION_LOCK_COUNT_PATH",
            count_path.to_str().unwrap(),
        )],
    )
    .wait_with_output()
    .expect("run libra add with the count hook");
    assert_cli_success(&out, "3000-file batch add");
    let count: usize = fs::read_to_string(&count_path)
        .expect("count hook output")
        .trim()
        .parse()
        .expect("count is a number");
    assert!(
        count > 1,
        "batching must acquire more than one generation lock overall: {count}"
    );
    assert!(
        count <= 32,
        "3000 markers must publish in ≤ 32 generation locks, got {count}"
    );
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    let names = String::from_utf8_lossy(&staged.stdout);
    assert_eq!(names.lines().count(), 3000, "all 3000 files must be staged");
}

/// M-EXIT E1: with an ignored path in the mix, `add` stages the rest and
/// exits 1 (after rendering and event dispatch).
#[test]
fn test_add_ignored_with_others_stages_others_and_fails() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::write(p.join("other.txt"), "untracked\n").unwrap();
    fs::write(p.join("top.log"), "ignored\n").unwrap();

    let out = run_libra_command(&["add", "other.txt", "top.log"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "mixed ignored add must exit 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    let names = String::from_utf8_lossy(&staged.stdout);
    assert!(names.contains("other.txt"), "{names}");
    assert!(!names.contains("top.log"), "{names}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("the following paths are ignored"),
        "{stderr}"
    );
    assert!(stderr.contains("top.log"), "{stderr}");
}

/// M-EXIT E2: dry-run with a mixed ignored pathspec exits 1 and reports the
/// addable path without touching the index.
#[test]
fn test_add_dry_run_ignored_with_others_fails() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::write(p.join("other.txt"), "untracked\n").unwrap();
    fs::write(p.join("top.log"), "ignored\n").unwrap();

    let out = run_libra_command(&["add", "-n", "other.txt", "top.log"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("other.txt"), "{stdout}");
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "dry-run must leave the index unchanged"
    );
}

/// M-EXIT E4-E7: forms that must NOT flip to exit 1 (directory preview,
/// whole-tree preview, -A/-u preview, forced preview).
#[test]
fn test_add_ignored_report_unaffected_forms() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\nbuild/\n").unwrap();
    fs::create_dir_all(p.join("dir")).unwrap();
    fs::write(p.join("dir/new.txt"), "untracked\n").unwrap();
    fs::write(p.join("dir/inner.log"), "ignored\n").unwrap();
    fs::write(p.join("track-this"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "track-this"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("track-this"), "modified\n").unwrap();

    for args in [
        vec!["add", "-n", "dir"],
        vec!["add", "-n", "."],
        vec!["add", "-n", "-A"],
        vec!["add", "-n", "-u"],
        vec!["add", "-f", "-n", "dir", "dir/inner.log"],
    ] {
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, &format!("{args:?} must stay exit 0"));
    }
}

/// M-EXIT E8/E10/E11: --ignore-errors keeps exit 1; --exit-code-on-warning
/// still exits 1 (not 9); running from a subdirectory reports the ignored
/// path and exits 1. Each row uses its own repo so earlier stagings cannot
/// change later rows' candidate sets.
#[test]
fn test_add_ignored_report_flags_matrix() {
    // E8: --ignore-errors
    {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join(".libraignore"), "*.log\n").unwrap();
        fs::write(p.join("other.txt"), "untracked\n").unwrap();
        fs::write(p.join("top.log"), "ignored\n").unwrap();
        let out = run_libra_command(&["add", "--ignore-errors", "other.txt", "top.log"], p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
        assert!(String::from_utf8_lossy(&staged.stdout).contains("other.txt"));
    }

    // E10: --exit-code-on-warning (dry-run keeps index untouched)
    {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join(".libraignore"), "*.log\n").unwrap();
        fs::write(p.join("other.txt"), "untracked\n").unwrap();
        fs::write(p.join("top.log"), "ignored\n").unwrap();
        let out = run_libra_command(
            &[
                "--exit-code-on-warning",
                "add",
                "-n",
                "other.txt",
                "top.log",
            ],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "exit 1 must beat 9: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // E11: from sub/, mixed ignored path
    {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join(".libraignore"), "*.log\n").unwrap();
        fs::write(p.join("other.txt"), "untracked\n").unwrap();
        fs::create_dir_all(p.join("sub")).unwrap();
        fs::write(p.join("sub/.libraignore"), "local.tmp\n").unwrap();
        fs::write(p.join("sub/local.tmp"), "ignored\n").unwrap();
        let out = run_libra_command(&["add", "-n", "local.tmp", "../other.txt"], &p.join("sub"));
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("local.tmp"), "{stderr}");
    }
}

/// M-IGN O1-O3: the human ignored block has the title, one path per line and
/// the -f hint only (no restore --staged hint); --quiet suppresses stdout but
/// keeps the stderr block and exit 1.
#[test]
fn test_add_ignored_block_hints_and_quiet() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::write(p.join("other.txt"), "untracked\n").unwrap();
    fs::write(p.join("top.log"), "ignored\n").unwrap();

    let out = run_libra_command(&["add", "-n", "other.txt", "top.log"], p);
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("warning: the following paths are ignored by configured ignore rules:"),
        "{stderr}"
    );
    assert!(
        stderr.contains("Hint: use -f if you really want to add them."),
        "{stderr}"
    );
    assert!(
        !stderr.contains("libra restore --staged"),
        "the stale restore hint must be gone: {stderr}"
    );

    let quiet = run_libra_command(&["add", "--quiet", "-n", "other.txt", "top.log"], p);
    assert_eq!(quiet.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&quiet.stdout).trim().is_empty(),
        "quiet must suppress stdout"
    );
    assert!(
        String::from_utf8_lossy(&quiet.stderr).contains("the following paths are ignored"),
        "quiet must keep the stderr block"
    );
}

/// M-IGN O4: with a mixed ignored report and a real staging, the POST_ADD
/// automation event is dispatched before the non-zero return.
#[tokio::test]
#[serial(cwd)]
async fn test_add_ignored_dispatch_before_exit_one() {
    let test_dir = tempdir().unwrap();
    test::setup_with_new_libra_in(test_dir.path()).await;
    let _guard = test::ChangeDirGuard::new(test_dir.path());
    fs::write(
        test_dir.path().join(".libra").join("automations.toml"),
        r#"
        [[rules]]
        id = "index_summary"
        trigger = { kind = "vcs", event = "post_add" }
        action = { kind = "prompt", prompt = "summarize staged changes" }
    "#,
    )
    .unwrap();
    fs::write(".libraignore", "*.log\n").unwrap();
    fs::write("other.txt", "content").unwrap();
    fs::write("top.log", "ignored").unwrap();

    let error = add::execute_safe(
        AddArgs {
            intent_to_add: false,
            sparse: false,
            pathspec: vec!["other.txt".to_string(), "top.log".to_string()],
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
        },
        &libra::utils::output::OutputConfig::default(),
    )
    .await
    .expect_err("mixed ignored add must return the silent exit-1 error");
    assert_eq!(error.exit_code(), 1, "{error}");

    let store =
        libra::storage::runtime::open_git_state_store_read_only(&test_dir.path().join(".libra"))
            .await
            .unwrap();
    let rows = AutomationHistory::list_recent_with_store(store.as_ref(), 10)
        .await
        .unwrap();
    assert!(
        rows.iter().any(|row| row.rule_id == "index_summary"),
        "POST_ADD must be dispatched before the non-zero return: {rows:?}"
    );
}

/// TC-0004 / M-MISS M1: `--dry-run --ignore-missing` classifies a non-existent
/// but ignored pathspec as ignored (exit 1) while leaving the index untouched.
#[test]
fn test_add_dry_run_ignore_missing_ignored_path_tc0004() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\nignored-file\n").unwrap();
    fs::write(p.join("track-this"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "track-this"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("track-this"), "modified\n").unwrap();

    let out = run_libra_command(
        &[
            "add",
            "-n",
            "--ignore-missing",
            "track-this",
            "ignored-file",
        ],
        p,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "ignored missing pathspec must exit 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_cli_success(&staged, "list staged files");
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "dry-run must leave the index unchanged"
    );
}

/// TC-0005 / M-MISS M1: stdout reports the addable path, stderr's ignored block
/// lists the ignored pathspec, and no `did not match any files` skip line leaks.
#[test]
fn test_add_dry_run_ignore_missing_output_tc0005() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\nignored-file\n").unwrap();
    fs::write(p.join("track-this"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "track-this"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("track-this"), "modified\n").unwrap();

    let out = run_libra_command(
        &[
            "add",
            "-n",
            "--ignore-missing",
            "track-this",
            "ignored-file",
        ],
        p,
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("track-this"),
        "stdout must report the addable path: {stdout}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("the following paths are ignored"),
        "{stderr}"
    );
    assert!(
        stderr.contains("ignored-file"),
        "ignored block must list the ignored pathspec: {stderr}"
    );
    assert!(
        !stderr.contains("did not match any files"),
        "a spec classified as ignored must not surface a skip line: {stderr}"
    );
}

/// M-MISS M2/M3/M8/M9/M11: rule source (`.libraignore` vs `.gitignore`),
/// negation (`!keep.log`), literal magic, and wildcard pathspecs each classify
/// a non-existent pathspec the same way Git does.
#[test]
fn test_add_ignore_missing_rule_matrix() {
    let setup = |ignore: &str, gitignore: &str| {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join(".libraignore"), ignore).unwrap();
        if !gitignore.is_empty() {
            fs::write(p.join(".gitignore"), gitignore).unwrap();
        }
        fs::write(p.join("track-this"), "base\n").unwrap();
        assert_cli_success(&run_libra_command(&["add", "track-this"], p), "stage base");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
            "commit base",
        );
        fs::write(p.join("track-this"), "modified\n").unwrap();
        repo
    };

    // M2: `*.log` matches a missing `x.log` -> ignored, exit 1.
    {
        let repo = setup("*.log\n", "");
        let p = repo.path();
        let out = run_libra_command(&["add", "-n", "--ignore-missing", "track-this", "x.log"], p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("x.log"));
    }

    // M3: `!keep.log` negation makes the missing spec addable-or-skipped (not
    // ignored) -> skip warning, exit 0.
    {
        let repo = setup("*.log\n!keep.log\n", "");
        let p = repo.path();
        let out = run_libra_command(
            &["add", "-n", "--ignore-missing", "track-this", "keep.log"],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("--ignore-missing"));
    }

    // M8: `.gitignore` source also classifies a missing spec as ignored.
    {
        let repo = setup("", "gi.txt\n");
        let p = repo.path();
        let out = run_libra_command(
            &["add", "-n", "--ignore-missing", "track-this", "gi.txt"],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("gi.txt"));
    }

    // M9: `:(literal)x.log` strips magic and still matches `*.log`.
    {
        let repo = setup("*.log\n", "");
        let p = repo.path();
        let out = run_libra_command(
            &[
                "add",
                "-n",
                "--ignore-missing",
                "track-this",
                ":(literal)x.log",
            ],
            p,
        );
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stderr).contains("x.log"));
    }

    // M11: a wildcard pathspec (`ign*`) with no ignore-rule match is skipped,
    // not ignored -> exit 0.
    {
        let repo = setup("*.log\n", "");
        let p = repo.path();
        for spec in ["ign*", ":(glob)ign*"] {
            let out = run_libra_command(&["add", "-n", "--ignore-missing", "track-this", spec], p);
            assert_eq!(
                out.status.code(),
                Some(0),
                "{spec}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}

/// M-MISS M12/M13: `--force` skips the ignore classification; a mixed
/// force-free batch still reports x.log/y.log as ignored while `nope` stays a
/// skip warning.
#[test]
fn test_add_ignore_missing_force_and_mixed() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::write(p.join("track-this"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "track-this"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("track-this"), "modified\n").unwrap();

    // M12: with -f, x.log is NOT ignore-classified -> skip warning, exit 0.
    let forced = run_libra_command(
        &["add", "-f", "-n", "--ignore-missing", "track-this", "x.log"],
        p,
    );
    assert_eq!(
        forced.status.code(),
        Some(0),
        "force must skip ignore classification: {}",
        String::from_utf8_lossy(&forced.stderr)
    );

    // M13: without -f, x.log/y.log are ignored; nope stays a skip warning.
    let mixed = run_libra_command(
        &[
            "add",
            "-n",
            "--ignore-missing",
            "track-this",
            "x.log",
            "y.log",
            "nope",
        ],
        p,
    );
    assert_eq!(
        mixed.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&mixed.stderr)
    );
    let stderr = String::from_utf8_lossy(&mixed.stderr);
    assert!(stderr.contains("x.log"), "{stderr}");
    assert!(stderr.contains("y.log"), "{stderr}");
    assert!(
        stderr.contains("did not match any files"),
        "un-ignored missing path keeps its skip warning: {stderr}"
    );
}

/// M-MISS M14: only ignored missing pathspecs (nothing addable) collapse into
/// the `LBR-ADD-001` / exit 128 contract.
#[test]
fn test_add_ignore_missing_only_ignored_is_add_001() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join(".libraignore"), "*.log\n").unwrap();
    fs::create_dir_all(p.join("sub")).unwrap();
    fs::write(p.join("sub/.libraignore"), "local.tmp\n").unwrap();

    let out = run_libra_command(
        &["add", "-n", "--ignore-missing", "local.tmp", "../x.log"],
        &p.join("sub"),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "only-ignored must be LBR-ADD-001/128: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// CH-01 (plan-20260918): `add --chmod` refuses non-regular index entries.
// ---------------------------------------------------------------------------

/// M-CHMOD R1-R3 / TC-0008: a symlink index entry has no executable bit, so
/// `--chmod` refuses it (exit 1, `cannot chmod` on stderr) and the index is left
/// unchanged — dry-run and real mode alike.
#[cfg(unix)]
#[test]
fn test_add_chmod_rejects_nonregular_dry_run_tc0008() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    symlink("target", p.join("foo4")).unwrap();
    assert_cli_success(&run_libra_command(&["add", "foo4"], p), "stage symlink");

    let before = run_libra_command(&["ls-files", "-s", "foo4"], p);
    assert_cli_success(&before, "ls-files before");
    let before_out = String::from_utf8_lossy(&before.stdout).to_string();
    assert!(
        before_out.starts_with("120000"),
        "fixture must be a symlink: {before_out}"
    );

    // R1/R2: dry-run refuses with a per-path, per-flip error and no index write.
    for (mode_arg, flip) in [("--chmod=+x", "+x"), ("--chmod=-x", "-x")] {
        let out = run_libra_command(&["add", mode_arg, "--dry-run", "foo4"], p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{mode_arg}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("foo4"), "{stderr}");
        assert!(stderr.contains(flip), "{stderr}");
        assert!(stderr.contains("cannot chmod"), "{stderr}");
    }

    // R3: real mode refuses too and the entry stays 120000.
    let real = run_libra_command(&["add", "--chmod=+x", "foo4"], p);
    assert_eq!(
        real.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    assert!(
        String::from_utf8_lossy(&real.stderr).contains("cannot chmod +x"),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    let after = run_libra_command(&["ls-files", "-s", "foo4"], p);
    assert_cli_success(&after, "ls-files after");
    assert_eq!(
        String::from_utf8_lossy(&after.stdout),
        before_out,
        "a refused entry must be unchanged"
    );
}

/// M-CHMOD R4-R6: a refusal never blocks the regular files in the same
/// pathspec — they still get the mode, while the symlink is reported.
#[cfg(unix)]
#[test]
fn test_add_chmod_rejects_nonregular_but_updates_others() {
    use std::os::unix::fs::symlink;

    // Each row gets its own repo so an earlier mode flip cannot change a later
    // row's expected candidate set (same convention as the M-EXIT flag matrix).
    let setup = || {
        let repo = tempdir().unwrap();
        let p = repo.path();
        init_repo_via_cli(p);
        configure_identity_via_cli(p);
        fs::write(p.join("reg"), "content\n").unwrap();
        symlink("target", p.join("foo4")).unwrap();
        fs::create_dir_all(p.join("dir")).unwrap();
        fs::write(p.join("dir/a"), "a\n").unwrap();
        symlink("target", p.join("dir/l")).unwrap();
        for spec in ["reg", "foo4", "dir"] {
            assert_cli_success(&run_libra_command(&["add", spec], p), "stage fixture");
        }
        repo
    };

    // R4: mixed regular + symlink in real mode.
    {
        let repo = setup();
        let p = repo.path();
        let out = run_libra_command(&["add", "--chmod=+x", "reg", "foo4"], p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("foo4"),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let reg = run_libra_command(&["ls-files", "-s", "reg"], p);
        assert!(
            String::from_utf8_lossy(&reg.stdout).starts_with("100755"),
            "reg must become executable: {}",
            String::from_utf8_lossy(&reg.stdout)
        );
    }

    // R5: dry-run mixed reports `reg` and refuses `foo4`.
    {
        let repo = setup();
        let p = repo.path();
        let dry = run_libra_command(&["add", "--chmod=+x", "--dry-run", "reg", "foo4"], p);
        assert_eq!(
            dry.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&dry.stderr)
        );
        assert!(
            String::from_utf8_lossy(&dry.stdout).contains("reg"),
            "{}",
            String::from_utf8_lossy(&dry.stdout)
        );
    }

    // R6: a directory pathspec updates the regular child and refuses the symlink.
    {
        let repo = setup();
        let p = repo.path();
        let dir = run_libra_command(&["add", "--chmod=+x", "dir"], p);
        assert_eq!(
            dir.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&dir.stderr)
        );
        assert!(
            String::from_utf8_lossy(&dir.stderr).contains("dir/l"),
            "{}",
            String::from_utf8_lossy(&dir.stderr)
        );
        let dir_a = run_libra_command(&["ls-files", "-s", "dir/a"], p);
        assert!(
            String::from_utf8_lossy(&dir_a.stdout).starts_with("100755"),
            "dir/a must become executable: {}",
            String::from_utf8_lossy(&dir_a.stdout)
        );
    }
}

/// M-CHMOD R7-R8: a typechange staged in the same command is judged by the
/// post-staging index — dry-run leaves the unindexed link alone (exit 0), the
/// real run stages the symlink and then refuses to chmod it (exit 1).
#[cfg(unix)]
#[test]
fn test_add_chmod_staged_symlink_is_rejected() {
    use std::os::unix::fs::symlink;

    // R7: untracked symlink.
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    symlink("target", p.join("newlink")).unwrap();

    let dry = run_libra_command(&["add", "--chmod=+x", "--dry-run", "newlink"], p);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "dry-run must not judge an unindexed link: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let real = run_libra_command(&["add", "--chmod=+x", "newlink"], p);
    assert_eq!(
        real.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    let entry = run_libra_command(&["ls-files", "-s", "newlink"], p);
    assert!(
        String::from_utf8_lossy(&entry.stdout).starts_with("120000"),
        "newlink must be staged as a symlink: {}",
        String::from_utf8_lossy(&entry.stdout)
    );

    // R8: tracked regular file swapped for a symlink in the worktree.
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("swap"), "regular\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "swap"], p), "stage regular");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );
    fs::remove_file(p.join("swap")).unwrap();
    symlink("target", p.join("swap")).unwrap();

    let dry = run_libra_command(&["add", "--chmod=+x", "--dry-run", "swap"], p);
    assert_eq!(
        dry.status.code(),
        Some(0),
        "dry-run typechange is silent: {}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let real = run_libra_command(&["add", "--chmod=+x", "swap"], p);
    assert_eq!(
        real.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&real.stderr)
    );
    let entry = run_libra_command(&["ls-files", "-s", "swap"], p);
    assert!(
        String::from_utf8_lossy(&entry.stdout).starts_with("120000"),
        "swap must be staged as a symlink: {}",
        String::from_utf8_lossy(&entry.stdout)
    );
}

/// M-CHMOD R9: an index gitlink entry (mode 160000) is refused like a symlink.
#[test]
fn test_add_chmod_rejects_gitlink_entry() {
    use git_internal::{
        hash::ObjectHash,
        internal::index::{Index, IndexEntry},
    };

    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    let index_path = p.join(".libra/index");
    let mut index = Index::load(&index_path).expect("load index");
    let mut entry = IndexEntry::new_from_blob("gl".to_string(), ObjectHash::default(), 0);
    entry.mode = 0o160000;
    index.add(entry);
    index.save(&index_path).expect("save index");

    let before = run_libra_command(&["ls-files", "-s", "gl"], p);
    assert!(
        String::from_utf8_lossy(&before.stdout).starts_with("160000"),
        "fixture must be a gitlink: {}",
        String::from_utf8_lossy(&before.stdout)
    );

    let out = run_libra_command(&["add", "--chmod=+x", "--dry-run", "gl"], p);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("gl"), "{stderr}");
    assert!(stderr.contains("cannot chmod +x"), "{stderr}");
}

/// M-CHMOD R10: `--ignore-errors` does not suppress the refusal,
/// `--quiet` keeps the stderr error line, and `--exit-code-on-warning` yields 1
/// (not 9).
#[cfg(unix)]
#[test]
fn test_add_chmod_rejection_flag_matrix() {
    use std::os::unix::fs::symlink;

    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("reg"), "content\n").unwrap();
    symlink("target", p.join("foo4")).unwrap();
    for spec in ["reg", "foo4"] {
        assert_cli_success(&run_libra_command(&["add", spec], p), "stage fixture");
    }

    let ignored = run_libra_command(&["add", "--chmod=+x", "--ignore-errors", "reg", "foo4"], p);
    assert_eq!(
        ignored.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&ignored.stderr)
    );
    let reg = run_libra_command(&["ls-files", "-s", "reg"], p);
    assert!(String::from_utf8_lossy(&reg.stdout).starts_with("100755"));

    let quiet = run_libra_command(&["add", "--chmod=+x", "--dry-run", "--quiet", "foo4"], p);
    assert_eq!(quiet.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&quiet.stderr).contains("cannot chmod +x"),
        "{}",
        String::from_utf8_lossy(&quiet.stderr)
    );

    let warned = run_libra_command(
        &[
            "--exit-code-on-warning",
            "add",
            "--chmod=+x",
            "--dry-run",
            "foo4",
        ],
        p,
    );
    assert_eq!(
        warned.status.code(),
        Some(1),
        "the refusal outranks the warning exit: {}",
        String::from_utf8_lossy(&warned.stderr)
    );
}

/// M-CHMOD R12: no-op and invalid-value forms keep their existing behavior.
#[cfg(unix)]
#[test]
fn test_add_chmod_noop_cases_unchanged() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("exe"), "exe\n").unwrap();
    fs::write(p.join("reg"), "reg\n").unwrap();
    fs::write(p.join("gone"), "gone\n").unwrap();
    for spec in ["exe", "reg", "gone"] {
        assert_cli_success(&run_libra_command(&["add", spec], p), "stage fixture");
    }
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    // Make `exe` executable, then a second `+x` is a no-op.
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=+x", "exe"], p),
        "set exe +x",
    );
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=+x", "exe"], p),
        "already-executable no-op",
    );
    // `-x` against an already-100644 entry is a no-op.
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=-x", "--dry-run", "reg"], p),
        "clear-bit no-op",
    );
    // A tracked path deleted from the worktree stages its deletion, no refusal.
    fs::remove_file(p.join("gone")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=+x", "gone"], p),
        "deleted tracked path",
    );
    // An invalid value keeps the existing usage error.
    let bogus = run_libra_command(&["add", "--chmod=bogus", "reg"], p);
    assert_eq!(bogus.status.code(), Some(129), "invalid --chmod value");
}

/// CH-02 (plan-20260918): `add --chmod=+x` / `-x` with no pathspec is a
/// successful no-op — exit 0, no index write, no object write, and no
/// `chmod_rejected` in the JSON envelope. An invalid value is still a usage
/// error.
#[test]
fn test_add_chmod_empty_pathspec_is_noop() {
    fn object_file_count(root: &std::path::Path) -> usize {
        let mut count = 0usize;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    count += 1;
                }
            }
        }
        count
    }

    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked.txt"), "content\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked.txt"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit",
    );

    // Warm up once: `commit` leaves a few objects pending in the storage
    // batch, which the next `add` invocation flushes. Settle that before taking
    // the baseline so the assertion isolates the no-op behavior itself.
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=+x"], p),
        "warm-up no-op",
    );

    let objects_root = p.join(".libra/objects");
    let objects_before = object_file_count(&objects_root);
    let index_before = fs::read(p.join(".libra/index")).unwrap();

    for args in [
        vec!["add", "--chmod=+x"],
        vec!["add", "--chmod=-x"],
        vec!["add", "--chmod=+x", "--dry-run"],
    ] {
        let out = run_libra_command(&args, p);
        assert!(
            out.status.success(),
            "{args:?} must be a no-op success: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    assert_eq!(
        object_file_count(&objects_root),
        objects_before,
        "no object writes"
    );
    assert_eq!(
        fs::read(p.join(".libra/index")).unwrap(),
        index_before,
        "no index writes"
    );

    // JSON: ok, and no `chmod_rejected` key for a no-op.
    let json = run_libra_command(&["--json", "add", "--chmod=+x"], p);
    assert!(
        json.status.success(),
        "{}",
        String::from_utf8_lossy(&json.stderr)
    );
    let parsed = parse_json_stdout(&json);
    assert_eq!(parsed["ok"], true);
    assert!(
        parsed["data"].get("chmod_rejected").is_none(),
        "no chmod_rejected for a no-op: {parsed}"
    );

    // An invalid value without a pathspec stays a usage error.
    let bogus = run_libra_command(&["add", "--chmod=bogus"], p);
    assert_eq!(
        bogus.status.code(),
        Some(129),
        "{}",
        String::from_utf8_lossy(&bogus.stderr)
    );
}

/// PSF-01 (plan-20260918) / M-PSF P1/P4/P5/P10/P11: `--pathspec-from-file=-`
/// reads stdin, the delimiter modes match Git, and every failure path stays
/// zero-write with the documented exit code.
#[test]
fn test_add_pathspec_from_file_stdin_and_delimiters() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "a\n").unwrap();
    fs::write(p.join("b.txt"), "b\n").unwrap();
    // A worktree file literally named `-`: stdin must win over it.
    fs::write(p.join("-"), "b.txt\n").unwrap();

    // P1: LF stdin stages a.txt and never opens the `-` file.
    let p1 = run_libra_command_with_stdin(&["add", "--pathspec-from-file=-"], p, "a.txt\n");
    assert!(
        p1.status.success(),
        "{}",
        String::from_utf8_lossy(&p1.stderr)
    );
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let staged_out = String::from_utf8_lossy(&staged.stdout).to_string();
    assert!(staged_out.contains("a.txt"), "{staged_out}");
    assert!(
        !staged_out.contains("b.txt"),
        "the `-` file must not be read: {staged_out}"
    );

    // P4: CRLF is accepted and the CR is stripped.
    let p4 = run_libra_command_with_stdin(&["add", "--pathspec-from-file=-"], p, "b.txt\r\n");
    assert!(
        p4.status.success(),
        "{}",
        String::from_utf8_lossy(&p4.stderr)
    );

    // P5: NUL mode keeps the CR, so the whole line is one unmatched path.
    let p5 = run_libra_command_with_stdin(
        &["add", "--pathspec-from-file=-", "--pathspec-file-nul"],
        p,
        "a.txt\r\n",
    );
    assert_ne!(p5.status.code(), Some(0), "an unmatched CR path must fail");

    // P10 (issues/669 ADR-PSF-02): an empty list is a successful diagnosed no-op.
    let p10 = run_libra_command_with_stdin(&["add", "--pathspec-from-file=-"], p, "");
    assert_eq!(
        p10.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&p10.stderr)
    );
    assert!(p10.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&p10.stderr).trim_end_matches(['\r', '\n']),
        "Nothing specified, nothing added."
    );

    // P11: a missing file keeps its 128 + LBR-IO-001 contract.
    let p11 = run_libra_command(&["add", "--pathspec-from-file=nope.list"], p);
    assert_eq!(
        p11.status.code(),
        Some(128),
        "{}",
        String::from_utf8_lossy(&p11.stderr)
    );
    assert!(String::from_utf8_lossy(&p11.stderr).contains("LBR-IO-001"));

    // Non-UTF-8 content is a hard 128 + LBR-IO-001, never a silent skip.
    fs::write(p.join("bad.list"), b"\xff\xfe").unwrap();
    let bad = run_libra_command(&["add", "--pathspec-from-file=bad.list"], p);
    assert_eq!(
        bad.status.code(),
        Some(128),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    assert!(String::from_utf8_lossy(&bad.stderr).contains("LBR-IO-001"));

    // P3 (PSF-01 review P1-2): `-u` combined with `--pathspec-from-file`.
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit fixture",
    );
    fs::write(p.join("a.txt"), "a2\n").unwrap();
    let p3 = run_libra_command_with_stdin(&["add", "-u", "--pathspec-from-file=-"], p, "a.txt\n");
    assert!(
        p3.status.success(),
        "{}",
        String::from_utf8_lossy(&p3.stderr)
    );
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert!(
        String::from_utf8_lossy(&staged.stdout).contains("a.txt"),
        "{}",
        String::from_utf8_lossy(&staged.stdout)
    );
}

/// PSF-02 (plan-20260918) / M-PSF P6/P7: non-NUL `--pathspec-from-file`
/// decodes C-style quoted lines; an unterminated quote fails closed with a
/// from-file diagnostic and zero writes.
#[test]
fn test_add_pathspec_from_file_cquote() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    // NTFS forbids `"` in file names; Windows exercises the same C-quote
    // decoder with an octal UTF-8 escape that yields `caf\u{e9}.txt`.
    #[cfg(unix)]
    let (decoded_name, quoted_line) = ("qu\"ote.txt", "\"qu\\\"ote.txt\"\n");
    #[cfg(not(unix))]
    let (decoded_name, quoted_line) = ("caf\u{e9}.txt", "\"caf\\303\\251.txt\"\n");
    fs::write(p.join(decoded_name), "q\n").unwrap();
    fs::write(p.join("we ird.txt"), "w\n").unwrap();

    // P6: C-quoted lines decode to the real file names.
    let out = run_libra_command_with_stdin(
        &["add", "--pathspec-from-file=-"],
        p,
        &format!("{quoted_line}\"we ird.txt\"\n"),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let index_bytes = fs::read(p.join(".libra/index")).unwrap();
    let staged = |needle: &[u8]| index_bytes.windows(needle.len()).any(|w| w == needle);
    assert!(
        staged(decoded_name.as_bytes()),
        "the quoted name must be staged"
    );
    assert!(staged(b"we ird.txt"), "the spaced name must be staged");

    // P7: an unterminated quote is 128 with a from-file diagnostic, zero writes.
    let before = run_libra_command(&["diff", "--cached", "--name-only"], p);
    let before_out = String::from_utf8_lossy(&before.stdout).to_string();
    let bad = run_libra_command_with_stdin(&["add", "--pathspec-from-file=-"], p, "\"we ird.txt\n");
    assert_eq!(
        bad.status.code(),
        Some(128),
        "{}",
        String::from_utf8_lossy(&bad.stderr)
    );
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("badly quoted"), "{stderr}");
    assert!(stderr.contains("--pathspec-from-file"), "{stderr}");
    let after = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert_eq!(
        String::from_utf8_lossy(&after.stdout),
        before_out,
        "malformed quoting must write nothing"
    );
}

/// PSF-03 (plan-20260918) / M-PSF P8/P9: `--pathspec-from-file` refuses an
/// interactive patch mode or command-line pathspecs with 129 + `LBR-CLI-002`,
/// before any write.
#[test]
fn test_add_pathspec_from_file_rejects_interactive() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "a\n").unwrap();
    fs::write(p.join("list.txt"), "a.txt\n").unwrap();

    // `-p/--patch` is mutually exclusive.
    let patch = run_libra_command(&["add", "--pathspec-from-file=list.txt", "-p"], p);
    assert_eq!(
        patch.status.code(),
        Some(129),
        "{}",
        String::from_utf8_lossy(&patch.stderr)
    );
    let stderr = String::from_utf8_lossy(&patch.stderr);
    assert!(stderr.contains("cannot be used together"), "{stderr}");
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");

    // Command-line pathspecs are mutually exclusive, with Git's wording.
    let positional = run_libra_command(&["add", "--pathspec-from-file=list.txt", "a.txt"], p);
    assert_eq!(
        positional.status.code(),
        Some(129),
        "{}",
        String::from_utf8_lossy(&positional.stderr)
    );
    let stderr = String::from_utf8_lossy(&positional.stderr);
    assert!(
        stderr.contains("'--pathspec-from-file' and pathspec arguments cannot be used together"),
        "{stderr}"
    );
    assert!(stderr.contains("LBR-CLI-002"), "{stderr}");

    // `--edit` is unknown for `add`, so clap rejects it as a usage error (129).
    let edit = run_libra_command(&["add", "--pathspec-from-file=list.txt", "--edit"], p);
    assert_eq!(
        edit.status.code(),
        Some(129),
        "{}",
        String::from_utf8_lossy(&edit.stderr)
    );

    // `--interactive` combined with `--pathspec-from-file` reports the Git conflict (issues/669).
    let interactive = run_libra_command(
        &["add", "--pathspec-from-file=list.txt", "--interactive"],
        p,
    );
    assert_eq!(
        interactive.status.code(),
        Some(129),
        "from-file conflict precedes declined-interactive: {}",
        String::from_utf8_lossy(&interactive.stderr)
    );
    assert!(
        String::from_utf8_lossy(&interactive.stderr).contains(
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        ),
        "{}",
        String::from_utf8_lossy(&interactive.stderr)
    );

    // Every rejected combination left the index untouched.
    let staged = run_libra_command(&["diff", "--cached", "--name-only"], p);
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "rejected combinations must write nothing"
    );
}

/// Set `skip_worktree` on a tracked path through the git-internal index API.
fn mark_skip_worktree_for_add(repo: &std::path::Path, path: &str) {
    use git_internal::{
        hash::HashKind,
        internal::index::{Index, IndexEntry},
    };
    let index_path = repo.join(".libra/index");
    let mut index =
        Index::load_with_hash_kind(HashKind::Sha1, &index_path).expect("load index for marking");
    let (hash, mode, size) = {
        let entry = index.get(path, 0).expect("tracked path");
        (entry.hash, entry.mode, entry.size)
    };
    let mut entry = IndexEntry::new_from_blob(path.to_string(), hash, size);
    entry.mode = mode;
    entry.flags.skip_worktree = true;
    index.update(entry);
    index
        .save_with_hash_kind(HashKind::Sha1, &index_path)
        .expect("save index");
}

fn skip_worktree_set_for_add(repo: &std::path::Path, path: &str) -> bool {
    use git_internal::{hash::HashKind, internal::index::Index};
    Index::load_with_hash_kind(HashKind::Sha1, repo.join(".libra/index"))
        .expect("load index")
        .get(path, 0)
        .is_some_and(|entry| entry.flags.skip_worktree)
}

/// SW-06 (M-ADVICE D1–D5, D8–D9, plan-20260918): sparse pathspec diagnostics
/// and the `--sparse` opt-in for a skip-worktree entry.
#[test]
fn test_add_sparse_path_advice_matrix() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("other"), "other\n").expect("write other");
    fs::write(root.join("s"), "s\n").expect("write s");
    assert_cli_success(&run_libra_command(&["add", "other", "s"], root), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    mark_skip_worktree_for_add(root, "s");
    assert!(
        skip_worktree_set_for_add(root, "s"),
        "precondition: the skip-worktree bit must be set"
    );

    // D1: deleted skip-worktree file, --dry-run --ignore-missing.
    fs::remove_file(root.join("s")).expect("remove s");
    let d1 = run_libra_command(&["add", "--dry-run", "--ignore-missing", "s"], root);
    assert_eq!(d1.status.code(), Some(1), "D1 exit 1: {d1:?}");
    let stderr = String::from_utf8_lossy(&d1.stderr);
    assert!(
        stderr.contains("outside of your sparse-checkout definition") && stderr.contains('s'),
        "D1 sparse diagnostic: {stderr}"
    );
    assert!(stderr.contains("hint:"), "D1 hint: {stderr}");
    let staged = run_libra_command(&["diff", "--staged", "--", "s"], root);
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "D1 index unchanged: {}",
        String::from_utf8_lossy(&staged.stdout)
    );

    // D2: `add s` and `add --dry-run s` behave the same.
    for args in [vec!["add", "s"], vec!["add", "--dry-run", "s"]] {
        let out = run_libra_command(&args, root);
        assert_eq!(out.status.code(), Some(1), "D2 {:?} exit 1", args);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("sparse-checkout"),
            "D2 {:?} diagnostic",
            args
        );
    }

    // D3: modified skip-worktree file is not staged by a plain add.
    fs::write(root.join("s"), "modified\n").expect("modify s");
    let d3 = run_libra_command(&["add", "s"], root);
    assert_eq!(d3.status.code(), Some(1), "D3 exit 1");
    let staged = run_libra_command(&["diff", "--staged", "--", "s"], root);
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "D3 must not stage the new content"
    );

    // D4: --sparse stages the new content and keeps the bit.
    let d4 = run_libra_command(&["add", "--sparse", "s"], root);
    assert_cli_success(&d4, "D4 add --sparse");
    assert!(
        skip_worktree_set_for_add(root, "s"),
        "D4 the skip-worktree bit must survive"
    );
    let staged = run_libra_command(&["diff", "--staged", "--", "s"], root);
    assert!(
        String::from_utf8_lossy(&staged.stdout).contains("modified"),
        "D4 must stage the new content: {}",
        String::from_utf8_lossy(&staged.stdout)
    );

    // D5: --sparse with a deleted file reports the ordinary not-matched error.
    fs::remove_file(root.join("s")).expect("remove s again");
    let d5 = run_libra_command(&["add", "--sparse", "--dry-run", "s"], root);
    assert_ne!(d5.status.code(), Some(0), "D5 must fail");
    assert!(
        String::from_utf8_lossy(&d5.stderr).contains("did not match any files"),
        "D5 not-matched error: {}",
        String::from_utf8_lossy(&d5.stderr)
    );

    // D8: --renormalize/--chmod on a skip-worktree path report sparse.
    fs::write(root.join("s"), "renormalize-me\n").expect("rewrite s");
    for args in [
        vec!["add", "--renormalize", "s"],
        vec!["add", "--chmod=+x", "s"],
    ] {
        let out = run_libra_command(&args, root);
        assert_eq!(out.status.code(), Some(1), "D8 {:?} exit 1", args);
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("sparse-checkout"),
            "D8 {:?} diagnostic",
            args
        );
    }

    // D9: JSON carries `sparse_paths` and stays human-silent on stderr.
    fs::remove_file(root.join("s")).ok();
    let d9 = run_libra_command(
        &["--json", "add", "--dry-run", "--ignore-missing", "s"],
        root,
    );
    assert_eq!(d9.status.code(), Some(1), "D9 exit 1");
    let parsed = parse_json_stdout(&d9);
    assert_eq!(
        parsed["data"]["sparse_paths"],
        serde_json::json!(["s"]),
        "D9 sparse_paths: {parsed}"
    );
    assert!(
        String::from_utf8_lossy(&d9.stderr).trim().is_empty(),
        "D9 JSON must not print the human diagnostic: {}",
        String::from_utf8_lossy(&d9.stderr)
    );
}

/// SW-06 (M-ADVICE D6/D7): a pathspec matching both a sparse and a dense entry
/// gets no sparse diagnostic, and unrelated unmatched pathspecs keep their
/// ordinary error.
#[test]
fn test_add_dense_and_sparse_pathspec_no_advice() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("s_entry"), "s\n").expect("write s_entry");
    assert_cli_success(&run_libra_command(&["add", "s_entry"], root), "stage");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );
    mark_skip_worktree_for_add(root, "s_entry");
    fs::write(root.join("dense_entry"), "dense\n").expect("write dense_entry");

    let d6 = run_libra_command(&["add", "*_entry"], root);
    assert_cli_success(&d6, "D6 add *_entry");
    assert!(
        !String::from_utf8_lossy(&d6.stderr).contains("sparse-checkout"),
        "D6 must not emit the sparse diagnostic"
    );
    let staged = run_libra_command(&["diff", "--staged", "--name-only"], root);
    let staged_text = String::from_utf8_lossy(&staged.stdout).to_string();
    assert!(
        staged_text.contains("dense_entry") && !staged_text.contains("s_entry"),
        "D6 stages only the dense entry: {staged_text}"
    );

    let d7 = run_libra_command(&["add", "nonexistent"], root);
    assert_ne!(d7.status.code(), Some(0), "D7 must fail");
    assert!(
        !String::from_utf8_lossy(&d7.stderr).contains("sparse-checkout"),
        "D7 must not emit the sparse diagnostic"
    );
}

/// FM-03 (M-CFG K1–K4, K6, plan issues/470): `core.fileMode=false` makes new
/// files plain `100644`, keeps an existing entry's mode, leaves `--chmod`
/// unaffected, and an invalid value fails add/status closed.
#[cfg(unix)]
#[test]
fn test_add_honors_core_filemode_false_matrix() {
    use std::os::unix::fs::PermissionsExt;

    fn index_mode(root: &std::path::Path, path: &str) -> String {
        let out = run_libra_command(&["ls-files", "--stage", path], root);
        assert_cli_success(&out, "ls-files --stage");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // K1: `init` wrote core.filemode=true (the canonical lower-case key).
    let get = run_libra_command(&["config", "get", "core.filemode"], root);
    assert_eq!(
        String::from_utf8_lossy(&get.stdout).trim(),
        "true",
        "K1 init must record core.fileMode=true"
    );

    // K2: new executable file under fileMode=false is recorded 100644.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    let exe = root.join("new-exe");
    fs::write(&exe, "#!/bin/sh\n").expect("write exe");
    fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).expect("chmod exe");
    assert_cli_success(&run_libra_command(&["add", "new-exe"], root), "K2 add");
    assert_eq!(index_mode(root, "new-exe"), "100644", "K2 new file");

    // K3: an existing 100755 entry keeps its mode when re-staged with false.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], root),
        "reenable fileMode",
    );
    let tool = root.join("tool.sh");
    fs::write(&tool, "#!/bin/sh\necho v1\n").expect("write tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).expect("chmod tool");
    assert_cli_success(&run_libra_command(&["add", "tool.sh"], root), "stage tool");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "exec", "--no-verify"], root),
        "commit tool",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode again",
    );
    fs::write(&tool, "#!/bin/sh\necho v2\n").expect("rewrite tool");
    fs::set_permissions(&tool, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert_cli_success(&run_libra_command(&["add", "tool.sh"], root), "K3 add");
    assert_eq!(
        index_mode(root, "tool.sh"),
        "100755",
        "K3 existing mode must be kept"
    );

    // K4: --chmod still applies explicitly.
    let chmod_new = root.join("chmod-new");
    fs::write(&chmod_new, "#!/bin/sh\n").expect("write chmod-new");
    assert_cli_success(
        &run_libra_command(&["add", "--chmod=+x", "chmod-new"], root),
        "K4 add --chmod",
    );
    assert_eq!(index_mode(root, "chmod-new"), "100755", "K4 --chmod");

    // K6: invalid value fails add and status closed with the exact message.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "notabool"], root),
        "set invalid",
    );
    fs::write(root.join("another.txt"), "x\n").expect("write another");
    let add = run_libra_command(&["add", "another.txt"], root);
    assert_ne!(add.status.code(), Some(0), "K6 add must fail");
    assert!(
        String::from_utf8_lossy(&add.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "K6 add message: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let status = run_libra_command(&["status"], root);
    assert_ne!(status.status.code(), Some(0), "K6 status must fail");
    assert!(
        String::from_utf8_lossy(&status.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "K6 status message: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    // Lower-case key spelling is honored (`core.filemode`).
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.filemode", "false"], root),
        "set lowercase key",
    );
    // `config unset` the camel-case key so the lower-case one is the only value.
    let _ = run_libra_command(&["config", "unset", "core.fileMode"], root);
    let lower = run_libra_command(&["ls-files", "--stage"], root);
    assert_cli_success(&lower, "ls-files after lowercase config");
}

/// FM-04 (M-DET D3/D6, plan-20260918): a mode-only worktree change is staged
/// by `add` when `core.fileMode` is enabled and ignored when it is false.
#[cfg(unix)]
#[test]
fn test_add_mode_only_change_respects_filemode() {
    use std::os::unix::fs::PermissionsExt;

    fn index_mode(root: &std::path::Path, path: &str) -> String {
        let out = run_libra_command(&["ls-files", "--stage", path], root);
        assert_cli_success(&out, "ls-files --stage");
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    let run = root.join("run.sh");
    fs::write(&run, "#!/bin/sh\n").expect("write");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).expect("chmod 755");
    assert_cli_success(&run_libra_command(&["add", "run.sh"], root), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // D6: fileMode=false — add keeps the recorded 100755.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
        "disable fileMode",
    );
    fs::set_permissions(&run, fs::Permissions::from_mode(0o644)).expect("chmod 644");
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], root),
        "add with fileMode=false",
    );
    assert_eq!(
        index_mode(root, "run.sh"),
        "100755",
        "D6 must keep the index mode"
    );

    // D3: fileMode=true — add stages the mode-only change.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.fileMode", "true"], root),
        "enable fileMode",
    );
    assert_cli_success(
        &run_libra_command(&["add", "run.sh"], root),
        "add with fileMode=true",
    );
    assert_eq!(
        index_mode(root, "run.sh"),
        "100644",
        "D3 must stage the mode change"
    );
}

/// WT-05 (M-ITA-ADD N1–N7, plan-20260918): `add -N/--intent-to-add` records
/// empty-blob entries carrying the index v3 intent-to-add extended flag,
/// leaves tracked paths untouched, writes nothing for unmatched pathspecs or
/// dry-runs, and clears the flag once the real content is staged.
#[test]
fn test_add_intent_to_add_matrix() {
    const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";

    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::write(root.join("tracked.txt"), "tracked\n").expect("write tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], root),
        "add tracked",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "init", "--no-verify"], root),
        "commit",
    );

    // N5: dry-run previews the intent-to-add path and writes nothing.
    fs::write(root.join("dry.txt"), "dry\n").expect("write dry");
    let dry = run_libra_command(&["add", "-N", "-n", "dry.txt"], root);
    assert_cli_success(&dry, "add -N -n");
    assert!(
        String::from_utf8_lossy(&dry.stdout).contains("add: dry.txt"),
        "N5 preview: {}",
        String::from_utf8_lossy(&dry.stdout)
    );
    assert!(
        index_entry_snapshot(root, "dry.txt").is_none(),
        "N5 must not write an index entry"
    );

    // N1: a new path becomes an empty-blob entry flagged intent-to-add.
    fs::write(root.join("new.txt"), "content\n").expect("write new");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N",
    );
    assert_eq!(
        index_entry_snapshot(root, "new.txt"),
        Some((0o100644, EMPTY_BLOB.to_string(), 0, true, false)),
        "N1 entry shape"
    );
    // N7: any extended flag makes the on-disk index v3.
    assert_eq!(index_version(root), 3, "N7 index version with a flag set");

    // N2: a directory records each contained file.
    fs::create_dir_all(root.join("dir/sub")).expect("mkdir");
    fs::write(root.join("dir/f.txt"), "f\n").expect("write f");
    fs::write(root.join("dir/sub/g.txt"), "g\n").expect("write g");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "dir"], root),
        "add -N dir",
    );
    for path in ["dir/f.txt", "dir/sub/g.txt"] {
        assert_eq!(
            index_entry_snapshot(root, path),
            Some((0o100644, EMPTY_BLOB.to_string(), 0, true, false)),
            "N2 entry {path}"
        );
    }

    // N3: tracked paths and repeated `-N` are successful no-ops.
    let tracked_before = index_entry_snapshot(root, "tracked.txt");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "tracked.txt"], root),
        "add -N tracked",
    );
    assert_eq!(
        index_entry_snapshot(root, "tracked.txt"),
        tracked_before,
        "N3 tracked entry unchanged"
    );
    let ita_before = index_entry_snapshot(root, "new.txt");
    assert_cli_success(
        &run_libra_command(&["add", "-N", "new.txt"], root),
        "add -N again",
    );
    assert_eq!(
        index_entry_snapshot(root, "new.txt"),
        ita_before,
        "N3 repeated -N unchanged"
    );

    // N4: an unmatched pathspec fails with exit 128 and zero writes.
    let missing = run_libra_command(&["add", "-N", "nonexist"], root);
    // M-ITA-ADD N4 says 128 (Git); Libra classifies an unmatched pathspec as a
    // usage error (129 / LBR-CLI-003) on every add path — deviation registered
    // in the card record.
    assert_eq!(
        missing.status.code(),
        Some(129),
        "N4 exit: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("pathspec 'nonexist' did not match any files"),
        "N4 message: {}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert!(
        index_entry_snapshot(root, "nonexist").is_none(),
        "N4 must not write an entry"
    );

    // N6/N7: staging the real content replaces the entry, clears the flag and
    // returns the index to v2 once every intent-to-add bit is gone.
    fs::write(root.join("new.txt"), "real\n").expect("rewrite new");
    assert_cli_success(
        &run_libra_command(&["add", "new.txt", "dir"], root),
        "add real content",
    );
    let staged = index_entry_snapshot(root, "new.txt").expect("staged entry");
    assert_eq!(staged.0, 0o100644, "N6 mode");
    assert_ne!(staged.1, EMPTY_BLOB, "N6 real blob replaces the empty blob");
    assert!(!staged.3, "N6 intent-to-add flag cleared");
    assert_eq!(
        index_version(root),
        2,
        "N7 back to v2 when all flags are clear"
    );
}

/// WT-01 (M-GUARD G8, issues/476): `add .` on a clean tree is a successful no-op.
#[test]
fn test_add_dot_on_clean_tree_guard() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    let before = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&before, "G8 ls-files before");
    let status_before = run_libra_command(&["status", "--porcelain"], root);
    assert_cli_success(&status_before, "G8 status before");
    assert!(
        String::from_utf8_lossy(&status_before.stdout)
            .trim()
            .is_empty(),
        "G8 fixture must start clean: {}",
        String::from_utf8_lossy(&status_before.stdout)
    );

    let add = run_libra_command(&["add", "."], root);
    assert_eq!(add.status.code(), Some(0), "G8 add . exit");
    assert_cli_success(&add, "G8 add .");

    let after = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&after, "G8 ls-files after");
    assert_eq!(
        after.stdout, before.stdout,
        "G8 add . must not change the index"
    );
    let status_after = run_libra_command(&["status", "--porcelain"], root);
    assert!(
        String::from_utf8_lossy(&status_after.stdout)
            .trim()
            .is_empty(),
        "G8 add . must leave the tree clean: {}",
        String::from_utf8_lossy(&status_after.stdout)
    );
}

/// TC-0010 `setup_sparse_entry` (t3705:10-25) through the real SW-07 CLI
/// entry points: `--force-remove` cleanup, stage, `--skip-worktree` mark,
/// `core.sparseCheckout=false`, empty HEAD commit. Returns the staged blob
/// OID. DEP-SW-03 substitution: the OID comes from `ls-files --stage`
/// because `rev-parse :<path>` (issues/479 RV-01) is not implemented yet.
fn setup_sparse_entry_tc0010(root: &std::path::Path, content: Option<&str>) -> String {
    // Idempotent cleanup: an unknown path is a no-op (M-FREMOVE R2).
    assert_cli_success(
        &run_libra_command(&["update-index", "--force-remove", "sparse_entry"], root),
        "setup: force-remove",
    );
    match content {
        Some(text) => fs::write(root.join("sparse_entry"), text).expect("write sparse_entry"),
        None => fs::write(root.join("sparse_entry"), "").expect("truncate sparse_entry"),
    }
    assert_cli_success(
        &run_libra_command(&["add", "sparse_entry"], root),
        "setup: add",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "sparse_entry"], root),
        "setup: mark skip-worktree",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "false"], root),
        "setup: core.sparseCheckout=false",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "--allow-empty",
                "-m",
                "ensure sparse_entry exists at HEAD",
                "--no-verify",
            ],
            root,
        ),
        "setup: empty commit",
    );
    let out = run_libra_command(&["ls-files", "--stage", "sparse_entry"], root);
    assert_cli_success(&out, "setup: ls-files --stage");
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .nth(1)
        .expect("staged blob oid")
        .to_string()
}

/// t3705 `test_sparse_entry_unchanged`: the stage-0 record still reads
/// `100644 <blob> 0<TAB>sparse_entry` with the skip-worktree bit set.
fn assert_sparse_entry_unchanged(root: &std::path::Path, blob: &str) {
    let out = run_libra_command(&["ls-files", "--stage", "sparse_entry"], root);
    assert_cli_success(&out, "ls-files --stage");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains(&format!("100644 {blob} 0\t")),
        "entry unchanged: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        super::skip_worktree_set(root, "sparse_entry"),
        "the skip-worktree bit must survive"
    );
}

/// t3705 `test_sparse_entry_unstaged`: `diff --staged -- sparse_entry` is
/// empty.
fn assert_sparse_entry_unstaged(root: &std::path::Path) {
    let staged = run_libra_command(&["diff", "--staged", "--", "sparse_entry"], root);
    assert_cli_success(&staged, "diff --staged");
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "sparse_entry must be unstaged: {}",
        String::from_utf8_lossy(&staged.stdout)
    );
}

/// SW-07 (M-CLI C6, plan issues/490): port of libra-testcases TC-0010 /
/// `t3705:140-147` — `add --dry-run --ignore-missing sparse_entry` fails with
/// the sparse diagnostic, leaves the index untouched, and the skip-worktree
/// bit survives. DEP-SW-03 substitution registered: `ls-files --stage`
/// provides the OID instead of `rev-parse :<path>`.
#[test]
fn test_add_dry_run_ignore_missing_sparse_path_tc0010() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    let blob = setup_sparse_entry_tc0010(root, Some("sparse content\n"));
    fs::remove_file(root.join("sparse_entry")).expect("delete the worktree copy");

    let out = run_libra_command(
        &["add", "--dry-run", "--ignore-missing", "sparse_entry"],
        root,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "TC-0010 expects exit 1: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("outside of your sparse-checkout definition")
            && stderr.contains("sparse_entry")
            && stderr.contains("--sparse"),
        "sparse diagnostic header, path and hint expected: {stderr}"
    );
    assert_sparse_entry_unstaged(root);
    assert_sparse_entry_unchanged(root, &blob);
}

/// SW-07 (M-CLI C7, plan issues/490): t3705:46-81 — `add` and `add -A` do not
/// remove sparse entries.
#[test]
fn test_t3705_add_does_not_remove_sparse_entries() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    // `git add does not remove sparse entries` (t3705:46-53).
    let blob = setup_sparse_entry_tc0010(root, None);
    fs::remove_file(root.join("sparse_entry")).expect("delete the worktree copy");
    let out = run_libra_command(&["add", "sparse_entry"], root);
    assert_eq!(
        out.status.code(),
        Some(1),
        "plain add on a missing sparse entry must fail: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_sparse_entry_unstaged(root);
    assert_sparse_entry_unchanged(root, &blob);

    // `git add -A does not remove sparse entries` (t3705:55-63).
    let blob = setup_sparse_entry_tc0010(root, None);
    fs::remove_file(root.join("sparse_entry")).expect("delete the worktree copy");
    fs::write(root.join(".gitignore"), "*\n!/sparse_entry\n").expect("write .gitignore");
    let out = run_libra_command(&["add", "-A"], root);
    assert_cli_success(&out, "add -A must succeed silently");
    assert!(
        String::from_utf8_lossy(&out.stderr).trim().is_empty(),
        "add -A must not warn: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_sparse_entry_unstaged(root);
    assert_sparse_entry_unchanged(root, &blob);
}

/// Issue #483 / upstream TC-0011: `add -n -u` reports candidates, changes no
/// index state, and writes no objects (the assertion `count-objects -v` is the
/// canonical "no objects written" check).
#[test]
#[serial_test::serial(cwd)]
fn test_add_dry_run_update_writes_no_objects_tc0011() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("check"), "base\n").unwrap();
    fs::write(p.join("top"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "check", "top"], p), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    fs::write(p.join("check"), "changed\n").unwrap();
    fs::remove_file(p.join("top")).unwrap();

    let before_index = run_libra_command(&["ls-files", "-s", "check", "top"], p).stdout;
    let before_objects = super::count_objects_snapshot(p);

    let out = run_libra_command(&["add", "-n", "-u"], p);
    assert_cli_success(&out, "add -n -u");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("check"),
        "reports check candidate: {stdout}"
    );
    assert!(
        stdout.contains("top"),
        "reports top removal candidate: {stdout}"
    );

    let after_index = run_libra_command(&["ls-files", "-s", "check", "top"], p).stdout;
    assert_eq!(
        String::from_utf8_lossy(&before_index),
        String::from_utf8_lossy(&after_index),
        "dry run must not change the index"
    );
    super::assert_no_objects_written(p, &before_objects, "add -n -u");
}

/// A pathspec dry-run over an untracked new file writes no objects either.
#[test]
#[serial_test::serial(cwd)]
fn test_add_dry_run_pathspec_writes_no_objects() {
    let repo = tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("tracked"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "tracked"], p), "add tracked");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("new.txt"), "new\n").unwrap();

    let before = super::count_objects_snapshot(p);
    let out = run_libra_command(&["add", "--dry-run", "new.txt"], p);
    assert_cli_success(&out, "add --dry-run new.txt");
    super::assert_no_objects_written(p, &before, "add --dry-run <pathspec>");
}

/// WT-07 / issue #476 M-ITA-WRITE W8: the public `-N/--intent-to-add` switch is
/// discoverable in `libra add --help` and its example list.
#[test]
fn test_add_intent_to_add_is_public_in_help() {
    let repo = tempdir().expect("tempdir");
    init_repo_via_cli(repo.path());
    let help = run_libra_command(&["add", "--help"], repo.path());
    assert_cli_success(&help, "add --help");
    let text = String::from_utf8_lossy(&help.stdout);
    assert!(
        text.contains("-N, --intent-to-add"),
        "W8 help must list -N: {text}"
    );
    assert!(
        text.contains("libra add -N new_file.txt"),
        "W8 examples must show -N: {text}"
    );
}

/// issues/479 DF-01 — TC-0021 port of `t/t3700-add.sh#25`
/// (`git add --refresh with pathspec`): stage foo/bar/baz, record the index
/// blob of `:foo`, remove foo from the worktree, write a stage-3 entry via
/// `--index-info`, make bar/baz stat-dirty, then `add --refresh bar` must
/// refresh only bar — `diff-files --name-only` exits 0 and lists baz (still
/// stat-dirty) and foo (stage-3), but NOT bar.
#[test]
fn test_add_refresh_with_pathspec_tc0021() {
    let repo = tempdir().unwrap();
    super::init_repo_via_cli(repo.path());
    let root = repo.path();
    super::configure_identity_via_cli(root);

    for name in ["foo", "bar", "baz"] {
        fs::write(root.join(name), "\n").expect("write fixture file");
    }
    super::assert_cli_success(
        &run_libra_command(&["add", "foo", "bar", "baz"], root),
        "stage foo bar baz",
    );
    let rev = run_libra_command(&["rev-parse", ":foo"], root);
    assert!(
        rev.status.success(),
        "rev-parse :foo failed: {}",
        String::from_utf8_lossy(&rev.stderr)
    );
    let oid = String::from_utf8_lossy(&rev.stdout).trim().to_string();
    assert_eq!(oid.len(), 40, "index blob oid for :foo");

    fs::remove_file(root.join("foo")).expect("rm -f foo");
    let info = format!("100644 {oid} 3\tfoo\n");
    let index_info = run_libra_command_with_stdin(&["update-index", "--index-info"], root, &info);
    assert!(
        index_info.status.success(),
        "--index-info stage-3 failed: {}",
        String::from_utf8_lossy(&index_info.stderr)
    );

    // Same bytes as the index, but an older mtime so the stat cache is dirty
    // even on a filesystem whose timestamp resolution would hide a rewrite.
    for name in ["bar", "baz"] {
        let file = fs::File::options()
            .write(true)
            .open(root.join(name))
            .expect("open fixture");
        file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .expect("backdate fixture");
    }

    let refresh = run_libra_command(&["add", "--refresh", "bar"], root);
    assert_eq!(
        refresh.status.code(),
        Some(0),
        "add --refresh bar must exit 0: {}",
        String::from_utf8_lossy(&refresh.stderr)
    );
    // Upstream asserts `test_must_be_empty actual` on stdout (#659).
    assert!(
        refresh.stdout.is_empty(),
        "add --refresh bar must print nothing on a pipe: {}",
        String::from_utf8_lossy(&refresh.stdout)
    );

    let names = run_libra_command(&["diff-files", "--name-only"], root);
    assert_eq!(
        names.status.code(),
        Some(0),
        "diff-files --name-only must exit 0: {}",
        String::from_utf8_lossy(&names.stderr)
    );
    let listed = String::from_utf8_lossy(&names.stdout);
    assert!(
        !listed.lines().any(|l| l == "bar"),
        "bar was refreshed and must not be listed: {listed}"
    );
    assert!(
        listed.lines().any(|l| l == "baz"),
        "stat-dirty baz must be listed: {listed}"
    );
    assert!(
        listed.lines().any(|l| l == "foo"),
        "stage-3 foo must be listed: {listed}"
    );
}

/// issues/484 + t3705#13 shape with a DIRECTORY pathspec: a skip-worktree
/// entry whose worktree copy is gone must be diagnosed as a sparse pathspec,
/// never staged as a deletion. Before this fix the deleted index entry landed
/// in the change candidates, the pathspec looked "matched", and `add` silently
/// reported `remove: sparse_entry/a` (or, in dry-run, staged nothing and exited
/// 0) instead of the sparse diagnostic.
#[test]
fn test_add_sparse_directory_pathspec_when_worktree_copy_deleted() {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir(root.join("sparse_entry")).expect("mkdir sparse_entry");
    fs::write(root.join("sparse_entry").join("a"), "sparse content\n").expect("write entry");
    fs::write(root.join("top.txt"), "top\n").expect("write top.txt");
    assert_cli_success(&run_libra_command(&["add", "."], root), "stage the tree");
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "sparse_entry/a"], root),
        "mark skip-worktree",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit",
    );
    fs::remove_dir_all(root.join("sparse_entry")).expect("delete the worktree copy");

    let dry = run_libra_command(
        &["add", "--dry-run", "--ignore-missing", "sparse_entry"],
        root,
    );
    let stderr = String::from_utf8_lossy(&dry.stderr).to_string();
    assert_eq!(
        dry.status.code(),
        Some(1),
        "t3705#13 expects a sparse-path failure: {stderr}"
    );
    assert!(
        stderr.contains("outside of your sparse-checkout definition")
            && stderr.contains("--sparse"),
        "the sparse diagnostic must be reported: {stderr}"
    );
    assert!(
        !String::from_utf8_lossy(&dry.stdout).contains("remove:"),
        "a sparse pathspec must never be reported as a removal: {}",
        String::from_utf8_lossy(&dry.stdout)
    );

    // A real (non-dry-run) invocation behaves the same and leaves the index
    // entry untouched.
    let real = run_libra_command(&["add", "sparse_entry"], root);
    assert_eq!(
        real.status.code(),
        Some(1),
        "plain add must also refuse a sparse pathspec: {}",
        String::from_utf8_lossy(&real.stderr)
    );
    assert!(
        super::skip_worktree_set(root, "sparse_entry/a"),
        "the skip-worktree bit must survive"
    );
    let staged = run_libra_command(&["diff", "--staged", "--", "sparse_entry"], root);
    assert!(
        String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
        "the sparse entry must stay unstaged: {}",
        String::from_utf8_lossy(&staged.stdout)
    );
}

/// Issue #493 N10 (`t2200-add-update.sh:165-201`): `add -u` resolves every
/// stage combination it is handed — 1+2+3, 1-only, 3-only — noticing removals
/// regardless of which stages the colliding entries sit in. This was the
/// plan's last `pending-external` row (it needed `update-index --index-info`,
/// delivered by issues/479 UI-01).
#[test]
fn test_t2200_n10_add_u_resolves_all_stage_combinations() {
    let repo = tempdir().unwrap();
    let root = repo.path();
    super::init_repo_via_cli(root);
    super::configure_identity_via_cli(root);
    fs::write(root.join("base.txt"), "base\n").expect("write base");
    super::assert_cli_success(&run_libra_command(&["add", "base.txt"], root), "stage base");
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], root),
        "commit base",
    );

    let blob = |body: &str| {
        let output = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], root, body);
        assert!(
            output.status.success(),
            "hash-object failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let one = blob("1\n");
    let two = blob("2\n");
    let three = blob("3\n");

    let mut info = String::new();
    for path in ["path1", "path2"] {
        info.push_str(&format!("100644 {one} 1\t{path}\n"));
        info.push_str(&format!("100644 {two} 2\t{path}\n"));
        info.push_str(&format!("100644 {three} 3\t{path}\n"));
    }
    info.push_str(&format!("100644 {one} 1\tpath3\n"));
    info.push_str(&format!("100644 {one} 1\tpath4\n"));
    info.push_str(&format!("100644 {one} 3\tpath5\n"));
    info.push_str(&format!("100644 {one} 3\tpath6\n"));
    let seeded = run_libra_command_with_stdin(&["update-index", "--index-info"], root, &info);
    assert!(
        seeded.status.success(),
        "update-index --index-info failed: {}",
        String::from_utf8_lossy(&seeded.stderr)
    );

    // Worktree: path1 carries `3`, path3/path5 carry `2`; path2/path4/path6 are
    // absent, so `add -u` must treat them as removals.
    fs::write(root.join("path1"), "3\n").expect("write path1");
    fs::write(root.join("path3"), "2\n").expect("write path3");
    fs::write(root.join("path5"), "2\n").expect("write path5");

    // Upstream asserts these two are refused: an explicitly removed path cannot
    // be resolved with `add` (only `add -u` notices removals).
    for path in ["path4", "path6"] {
        let refused = run_libra_command(&["add", "--no-all", path], root);
        assert!(
            !refused.status.success(),
            "add --no-all {path} must fail: {}",
            String::from_utf8_lossy(&refused.stdout)
        );
    }

    super::assert_cli_success(&run_libra_command(&["add", "-u"], root), "add -u");

    let listed = run_libra_command(
        &[
            "ls-files", "-s", "path1", "path2", "path3", "path4", "path5", "path6",
        ],
        root,
    );
    super::assert_cli_success(&listed, "ls-files -s");
    let expected =
        format!("100644 {three} 0\tpath1\n100644 {two} 0\tpath3\n100644 {two} 0\tpath5\n");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        expected,
        "only the three resolvable paths survive, at stage 0, with the worktree content"
    );
}

const I1270_UNMERGED_CASES: &[(&str, &[(u32, u8)])] = &[
    // Stage 2 wins over both a plain base and a plain theirs entry.
    ("file", &[(0o100644, 1), (0o100755, 2), (0o100644, 3)]),
    ("plain", &[(0o100755, 1), (0o100644, 2), (0o100755, 3)]),
    // Without stage 2, stage 1 wins over stage 3; a lone stage 3 is valid.
    ("stage1", &[(0o100755, 1), (0o100644, 3)]),
    ("stage1-only", &[(0o100755, 1)]),
    ("stage1-plain", &[(0o100644, 1), (0o100755, 3)]),
    ("stage3", &[(0o100755, 3)]),
    ("symlink", &[(0o100644, 1), (0o120000, 2), (0o100644, 3)]),
    ("symlink-stage1", &[(0o120000, 1), (0o100644, 3)]),
    ("symlink-stage3", &[(0o120000, 3)]),
];

fn i1270_sort_like_ls_files(lines: &mut [String]) {
    lines.sort_by_key(|line| {
        let (metadata, path) = line.split_once('\t').unwrap();
        let stage = metadata.rsplit_once(' ').unwrap().1.parse::<u8>().unwrap();
        (path.to_owned(), stage)
    });
}

fn i1270_seed_unmerged_modes(root: &std::path::Path) -> (String, String) {
    let blob = |body: &str| {
        let output = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], root, body);
        assert_cli_success(&output, "hash-object -w --stdin");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let old = blob("old\n");
    let new = blob("new\n");
    assert_ne!(old, new, "the fixture must distinguish old and new blobs");

    let mut info = String::new();
    for (path, stages) in I1270_UNMERGED_CASES {
        for (mode, stage) in *stages {
            info.push_str(&format!("{mode:o} {old} {stage}\t{path}\n"));
        }
    }
    // A normal stage-0 executable entry is a control for the existing helper.
    info.push_str(&format!("100755 {old} 0\tnormal-tracked\n"));
    let seeded = run_libra_command_with_stdin(&["update-index", "--index-info"], root, &info);
    assert_cli_success(&seeded, "seed real unmerged index stages");

    for path in I1270_UNMERGED_CASES
        .iter()
        .map(|(path, _)| *path)
        .chain(["normal-tracked", "normal-new"])
    {
        fs::write(root.join(path), "new\n").expect("write resolved worktree content");
    }

    let listed = run_libra_command(&["ls-files", "-s"], root);
    assert_cli_success(&listed, "list seeded stages");
    let mut before: Vec<_> = info.lines().map(str::to_owned).collect();
    i1270_sort_like_ls_files(&mut before);
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        format!("{}\n", before.join("\n")),
        "the fixture must contain the exact requested stages before add"
    );
    (old, new)
}

fn i1270_verify_mode_matrix(resolved: bool) {
    for file_mode in [false, true] {
        for symlinks_enabled in [false, true] {
            let repo = tempdir().unwrap();
            let root = repo.path();
            init_repo_via_cli(root);
            for (key, value) in [
                ("core.filemode", if file_mode { "true" } else { "false" }),
                (
                    "core.symlinks",
                    if symlinks_enabled { "true" } else { "false" },
                ),
            ] {
                assert_cli_success(
                    &run_libra_command(&["config", "set", key, value], root),
                    "set independent index-mode config",
                );
            }
            let (old, new) = i1270_seed_unmerged_modes(root);
            let output = if resolved {
                run_libra_command(&["add", "--resolved"], root)
            } else {
                run_libra_command(&["add", "."], root)
            };
            assert_cli_success(&output, "resolve exact unmerged mode matrix");

            let mut expected = Vec::new();
            for (path, stages) in I1270_UNMERGED_CASES {
                let selected = stages
                    .iter()
                    .find(|(_, stage)| *stage == 2)
                    .or_else(|| stages.iter().find(|(_, stage)| *stage == 1))
                    .or_else(|| stages.iter().find(|(_, stage)| *stage == 3))
                    .expect("every fixture has a selected stage")
                    .0;
                let mode = if selected & 0o170000 == 0o120000 {
                    if symlinks_enabled { 0o100644 } else { 0o120000 }
                } else if file_mode {
                    0o100644
                } else {
                    selected
                };
                expected.push(format!("{mode:o} {new} 0\t{path}"));
            }
            if resolved {
                // --resolved does not touch the ordinary tracked control and
                // does not stage the ordinary untracked control.
                expected.push(format!("100755 {old} 0\tnormal-tracked"));
            } else {
                let tracked_mode = if file_mode { 0o100644 } else { 0o100755 };
                expected.push(format!("{tracked_mode:o} {new} 0\tnormal-tracked"));
                expected.push(format!("100644 {new} 0\tnormal-new"));
            }
            i1270_sort_like_ls_files(&mut expected);

            let listed = run_libra_command(&["ls-files", "-s"], root);
            assert_cli_success(&listed, "list resolved stage-0 rows");
            assert_eq!(
                String::from_utf8_lossy(&listed.stdout),
                format!("{}\n", expected.join("\n")),
                "wrong mode/OID/stage for core.filemode={file_mode}, core.symlinks={symlinks_enabled}, resolved={resolved}"
            );
            assert_eq!(
                ls_unmerged(root, ""),
                "",
                "all conflict stages must be removed"
            );
            let staged = run_libra_command(&["cat-file", "-p", &new], root);
            assert_cli_success(&staged, "read the resolved worktree blob");
            assert_eq!(staged.stdout, b"new\n");

            for path in I1270_UNMERGED_CASES
                .iter()
                .map(|(path, _)| *path)
                .chain(["normal-tracked", "normal-new"])
            {
                let metadata = fs::symlink_metadata(root.join(path)).expect("worktree metadata");
                assert!(
                    metadata.file_type().is_file() && !metadata.file_type().is_symlink(),
                    "{path} must remain a regular worktree file"
                );
                assert_eq!(fs::read(root.join(path)).unwrap(), b"new\n");
            }
        }
    }
}

#[test]
fn test_i1270_unmerged_add_preserves_selected_modes() {
    i1270_verify_mode_matrix(false);
}

#[test]
fn test_i1270_resolved_preserves_selected_modes() {
    i1270_verify_mode_matrix(true);
}

#[test]
fn i1062_classification_attributes_only_change_restages_clean_content() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init"]);
    fs::write(repo.join(".gitattributes"), "*.ps1 -text\n").unwrap();
    fs::write(repo.join("probe.ps1"), b"one\r\ntwo\r\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    let before = fs::metadata(repo.join("probe.ps1"))
        .unwrap()
        .modified()
        .unwrap();
    fs::write(repo.join(".gitattributes"), "*.ps1 text eol=crlf\n").unwrap();
    i1062_ok(&repo, &["add", "probe.ps1"]);
    let oid = i1062_index_oid(&repo, "probe.ps1");
    assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &oid]), b"one\ntwo\n");
    assert_eq!(
        fs::metadata(repo.join("probe.ps1"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
    assert_eq!(fs::read(repo.join("probe.ps1")).unwrap(), b"one\r\ntwo\r\n");
}

pub(super) fn i861_repo(format: &str, attributes: &str) -> tempfile::TempDir {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir(&repo).unwrap();
    i1062_ok(&repo, &["init", "--object-format", format]);
    i1062_ok(&repo, &["config", "user.name", "Auto EOL"]);
    i1062_ok(&repo, &["config", "user.email", "auto@example.test"]);
    fs::write(repo.join(".gitattributes"), attributes).unwrap();
    temp
}

#[test]
fn i861_auto_new_index_and_binary_detection_in_both_formats() {
    for format in ["sha1", "sha256"] {
        let temp = i861_repo(format, "* text=auto\n");
        let repo = temp.path().join("repo");
        let cases: &[(&[u8], &[u8])] = &[
            (b"Hello\r\nWorld\r\n", b"Hello\nWorld\n"),
            (b"Hello\r\nWorld\n", b"Hello\nWorld\n"),
            (b"\0Hello\r\n", b"\0Hello\r\n"),
            (b"one\rtwo\r\n", b"one\rtwo\r\n"),
            (b"\x01Hello\r\n", b"\x01Hello\r\n"),
            (b"\x7fHello\r\n", b"\x7fHello\r\n"),
            (
                b"\x08\x09\x0c\x1b\xff\r\n\x1a",
                b"\x08\x09\x0c\x1b\xff\n\x1a",
            ),
        ];
        for (i, (raw, expected)) in cases.iter().enumerate() {
            let path = format!("case-{i}.txt");
            fs::write(repo.join(&path), raw).unwrap();
            i1062_ok(&repo, &["add", &path]);
            let oid = i1062_index_oid(&repo, &path);
            assert_eq!(
                i1062_ok(&repo, &["cat-file", "-p", &oid]),
                *expected,
                "{format}/{i}"
            );
            assert_eq!(fs::read(repo.join(&path)).unwrap(), *raw);
            i1062_ok(&repo, &["add", "--renormalize", &path]);
            assert_eq!(
                i1062_index_oid(&repo, &path),
                oid,
                "renormalize must still protect binary"
            );
        }
    }
}

#[test]
fn i861_auto_history_guard_and_explicit_renormalize() {
    for format in ["sha1", "sha256"] {
        for rule in ["text=auto", "text=auto eol=lf", "text=auto eol=crlf"] {
            let temp = i861_repo(format, "* -text\n");
            let repo = temp.path().join("repo");
            let raw = b"Hello\r\nWorld\r\n";
            fs::write(repo.join("history.txt"), raw).unwrap();
            i1062_ok(&repo, &["add", "."]);
            let historical = i1062_index_oid(&repo, "history.txt");
            fs::write(repo.join(".gitattributes"), format!("* {rule}\n")).unwrap();
            i1062_ok(&repo, &["add", "history.txt"]);
            assert_eq!(i1062_index_oid(&repo, "history.txt"), historical);
            i1062_ok(&repo, &["add", "--renormalize", "history.txt"]);
            let normalized = i1062_index_oid(&repo, "history.txt");
            assert_ne!(historical, normalized);
            assert_eq!(
                i1062_ok(&repo, &["cat-file", "-p", &normalized]),
                b"Hello\nWorld\n"
            );
            assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &historical]), raw);
            assert_eq!(fs::read(repo.join("history.txt")).unwrap(), raw);
        }
    }
}

pub(super) fn i861_damage_index_blob(repo: &std::path::Path, path: &str, corrupt: bool) {
    let oid = i1062_index_oid(repo, path);
    let object = repo.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);
    assert!(
        object.is_file(),
        "expected local loose index blob: {object:?}"
    );
    if corrupt {
        fs::write(object, b"corrupt object").unwrap();
    } else {
        fs::remove_file(object).unwrap();
    }
}

#[test]
fn i861_failure_missing_or_corrupt_index_keeps_staging_atomic() {
    for corrupt in [false, true] {
        let temp = i861_repo("sha256", "* text=auto\n");
        let repo = temp.path().join("repo");
        fs::write(repo.join("z.txt"), b"original\n").unwrap();
        i1062_ok(&repo, &["add", "."]);
        let before = fs::read(repo.join(".libra/index")).unwrap();
        i861_damage_index_blob(&repo, "z.txt", corrupt);
        fs::write(repo.join("a.txt"), b"new\r\n").unwrap();
        fs::write(repo.join("z.txt"), b"original\r\n").unwrap();
        let output = i1062_run(&repo, &["add", "a.txt", "z.txt"]);
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("index object"),
            "{output:?}"
        );
        assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
        assert_eq!(fs::read(repo.join("z.txt")).unwrap(), b"original\r\n");
        // An explicit renormalize can replace historical content without
        // rereading the missing/corrupt object. It does not repair that object.
        fs::write(repo.join("z.txt"), b"replacement\r\n").unwrap();
        i1062_ok(&repo, &["add", "--renormalize", "z.txt"]);
        let oid = i1062_index_oid(&repo, "z.txt");
        assert_eq!(i1062_ok(&repo, &["cat-file", "-p", &oid]), b"replacement\n");
    }
}

#[test]
fn i861_failure_index_deadline_is_bounded_and_does_not_save_index() {
    let temp = i861_repo("sha1", "* text=auto\n");
    let repo = temp.path().join("repo");
    fs::write(repo.join("probe.txt"), b"original\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    fs::write(repo.join("probe.txt"), b"original\r\n").unwrap();
    let before = fs::read(repo.join(".libra/index")).unwrap();
    let started = std::time::Instant::now();
    let output = i1062_command(&repo, &["add", "probe.txt"])
        .env("LIBRA_TEST", "1")
        .env("LIBRA_TEST_STATUS_IO_TIMEOUT_MS", "500")
        .env("LIBRA_TEST_SLOW_OBJECT_READ_MS", "30000")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("timed out"),
        "{output:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(15));
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
    i1062_ok(&repo, &["add", "probe.txt"]);
}

#[test]
fn i861_failure_oversized_index_evidence_refuses_without_rewriting() {
    let temp = i861_repo("sha1", "* -text\n");
    let repo = temp.path().join("repo");
    let mut large = vec![b'x'; 32 * 1024 * 1024];
    large.extend_from_slice(b"\r\n");
    fs::write(repo.join("large.txt"), &large).unwrap();
    i1062_ok(&repo, &["add", "."]);
    fs::write(repo.join(".gitattributes"), "* text=auto\n").unwrap();
    fs::write(repo.join("large.txt"), b"short\r\n").unwrap();
    let before = fs::read(repo.join(".libra/index")).unwrap();
    let output = i1062_run(&repo, &["add", "large.txt"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("32 MiB"),
        "{output:?}"
    );
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
    assert_eq!(fs::read(repo.join("large.txt")).unwrap(), b"short\r\n");
    i1062_ok(&repo, &["add", "--renormalize", "large.txt"]);
}

#[test]
fn i861_auto_conflict_stage_two_is_the_historical_guard() {
    let temp = i861_repo("sha1", "* -text\n");
    let repo = temp.path().join("repo");
    fs::write(repo.join("probe.txt"), b"history\r\n").unwrap();
    fs::write(repo.join("other.txt"), b"other\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    let historical = i1062_index_oid(&repo, "probe.txt");
    let other = i1062_index_oid(&repo, "other.txt");
    let info = format!(
        "0 {}\tprobe.txt\n100644 {other} 1\tprobe.txt\n100644 {historical} 2\tprobe.txt\n100644 {other} 3\tprobe.txt\n",
        "0".repeat(40)
    );
    let mut child = i1062_command(&repo, &["update-index", "--index-info"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(info.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    fs::write(repo.join(".gitattributes"), "* text=auto\n").unwrap();
    i1062_ok(&repo, &["add", "--resolved", "probe.txt"]);
    assert_eq!(i1062_index_oid(&repo, "probe.txt"), historical);
    let listing =
        String::from_utf8(i1062_ok(&repo, &["ls-files", "--stage", "probe.txt"])).unwrap();
    assert_eq!(listing.lines().count(), 1);
    assert!(listing.contains(" 0\tprobe.txt"), "{listing}");
}

#[test]
fn i861_auto_local_alternates_supply_typed_index_evidence() {
    let temp = i861_repo("sha256", "* -text\n");
    let repo = temp.path().join("repo");
    fs::write(repo.join("probe.txt"), b"history\r\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    let oid = i1062_index_oid(&repo, "probe.txt");
    let alternate = temp.path().join("alternate-objects");
    fs::create_dir_all(alternate.join(&oid[..2])).unwrap();
    let source = repo.join(".libra/objects").join(&oid[..2]).join(&oid[2..]);
    fs::rename(&source, alternate.join(&oid[..2]).join(&oid[2..])).unwrap();
    fs::create_dir_all(repo.join(".libra/objects/info")).unwrap();
    fs::write(
        repo.join(".libra/objects/info/alternates"),
        format!("{}\n", alternate.display()),
    )
    .unwrap();
    fs::write(repo.join(".gitattributes"), "* text=auto\n").unwrap();
    i1062_ok(&repo, &["diff", "--quiet", "--", "probe.txt"]);
    assert!(
        !source.exists(),
        "read-only evidence must not hydrate the primary store"
    );
    i1062_ok(&repo, &["add", "probe.txt"]);
    assert_eq!(i1062_index_oid(&repo, "probe.txt"), oid);
}

#[cfg(unix)]
#[test]
fn i861_failure_renormalize_unreadable_or_symlink_parent_never_stages_deletion() {
    use std::os::unix::fs::PermissionsExt;
    let temp = i861_repo("sha1", "* text=auto\n");
    let repo = temp.path().join("repo");
    let nested = repo.join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("probe.txt"), b"original\n").unwrap();
    i1062_ok(&repo, &["add", "."]);
    let before = fs::read(repo.join(".libra/index")).unwrap();
    let mode = fs::metadata(&nested).unwrap().permissions();
    fs::set_permissions(&nested, fs::Permissions::from_mode(0o0)).unwrap();
    let actual = i1062_run(&repo, &["add", "--renormalize", "nested/probe.txt"]);
    let dry = i1062_run(
        &repo,
        &["add", "--dry-run", "--renormalize", "nested/probe.txt"],
    );
    fs::set_permissions(&nested, mode).unwrap();
    for output in [actual, dry] {
        assert!(!output.status.success(), "{output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("nested/probe.txt"),
            "{output:?}"
        );
    }
    assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
    assert_eq!(fs::read(nested.join("probe.txt")).unwrap(), b"original\n");
    let saved = temp.path().join("saved-nested");
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::rename(&nested, &saved).unwrap();
    std::os::unix::fs::symlink(&outside, &nested).unwrap();
    for args in [
        vec!["add", "--renormalize", "nested/probe.txt"],
        vec!["add", "--dry-run", "--renormalize", "nested/probe.txt"],
    ] {
        let output = i1062_run(&repo, &args);
        assert!(!output.status.success(), "{args:?}: {output:?}");
        assert_eq!(fs::read(repo.join(".libra/index")).unwrap(), before);
    }
    assert_eq!(fs::read(saved.join("probe.txt")).unwrap(), b"original\n");
    assert!(fs::read_dir(&outside).unwrap().next().is_none());
}

fn sparse_chmod_fixture() -> tempfile::TempDir {
    let repo = tempdir().expect("repo");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    std::fs::write(p.join("sparse_entry"), "a").unwrap();
    std::fs::write(p.join("dense_entry"), "b").unwrap();
    assert_cli_success(&run_libra_command(&["add", "."], p), "add fixture");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit fixture",
    );
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "sparse_entry"], p),
        "skip-worktree",
    );
    repo
}

#[cfg(unix)]
fn file_mode(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

/// I667-01 AC1–AC8 (TC-0052): a sparse `--chmod` refusal leaves the index,
/// worktree mode and staged diff untouched.
#[test]
fn test_add_chmod_sparse_rejection_is_atomic_tc0052() {
    let repo = sparse_chmod_fixture();
    let p = repo.path();
    let before_stage =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-s"], p).stdout).to_string();
    let before_verbose =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-v"], p).stdout).to_string();
    #[cfg(unix)]
    let before_mode = file_mode(&p.join("sparse_entry"));

    let out = run_libra_command(&["add", "--chmod=+x", "sparse_entry"], p);
    assert_eq!(out.status.code(), Some(1), "AC1 rc=1");
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("matched paths that exist outside of your sparse-checkout definition"),
        "AC2 header"
    );
    assert!(stderr.contains("    sparse_entry"), "AC2 path line");
    assert!(
        stderr.contains("hint: use 'libra add --sparse <path>'"),
        "AC2 hint1"
    );
    assert!(
        stderr.contains("hint: or clear the skip-worktree bit"),
        "AC2 hint2"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-s"], p).stdout),
        before_stage,
        "AC3/AC4/AC5 mode+blob+stage unchanged"
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-v"], p).stdout),
        before_verbose,
        "AC6 skip-worktree stays S"
    );
    #[cfg(unix)]
    assert_eq!(
        file_mode(&p.join("sparse_entry")),
        before_mode,
        "AC7 mode 0644"
    );
    let diff = run_libra_command(&["diff", "--staged", "--", "sparse_entry"], p);
    assert_cli_success(&diff, "AC8 diff --staged");
    assert!(
        String::from_utf8_lossy(&diff.stdout).is_empty(),
        "AC8 empty"
    );
}

/// I667-01 AC9/AC10: explicit `--sparse` chmod and dense chmod still apply.
#[test]
fn test_add_sparse_chmod_opt_out_tc0052() {
    let repo = sparse_chmod_fixture();
    let p = repo.path();
    let blob_before =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-s", "sparse_entry"], p).stdout)
            .split_whitespace()
            .nth(1)
            .unwrap()
            .to_string();

    let out = run_libra_command(&["add", "--sparse", "--chmod=+x", "sparse_entry"], p);
    assert_cli_success(&out, "AC9 add --sparse --chmod");
    let staged =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-s", "sparse_entry"], p).stdout)
            .to_string();
    assert!(staged.starts_with("100755 "), "AC9 mode 100755: {staged}");
    assert_eq!(
        staged.split_whitespace().nth(1).unwrap(),
        blob_before,
        "AC9 blob unchanged"
    );
    assert!(staged.contains(" 0\tsparse_entry"), "AC9 stage 0");

    let dense = run_libra_command(&["add", "--chmod=+x", "dense_entry"], p);
    assert_cli_success(&dense, "AC10 dense chmod");
    let dense_stage =
        String::from_utf8_lossy(&run_libra_command(&["ls-files", "-s", "dense_entry"], p).stdout)
            .to_string();
    assert!(dense_stage.starts_with("100755 "), "AC10 dense mode");
}

#[test]
fn add_replays_object_index_markers_in_batches() {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["init"], p), "init repo");
    configure_identity_via_cli(p);
    for index in 0..200 {
        std::fs::write(p.join(format!("f{index}.txt")), format!("{index}\n")).unwrap();
    }
    let stats_dir = tempfile::tempdir().unwrap();
    let stats_path = stats_dir.path().join("stats");
    let out = run_libra_command_with_env(
        &["add", "."],
        p,
        &[(
            "LIBRA_TEST_OBJECT_INDEX_REPLAY_STATS_PATH",
            stats_path.to_str().unwrap(),
        )],
    );
    assert_cli_success(&out, "add 200 files");
    let markers = p.join(".libra/object-index-repair");
    let remaining = std::fs::read_dir(&markers)
        .map(|entries| entries.count())
        .unwrap_or(0);
    assert_eq!(remaining, 0, "batch markers must be replayed");
    let stats = std::fs::read_to_string(&stats_path)
        .expect("debug binary should emit object-index replay stats");
    assert_eq!(
        stats, "enqueued=0 replay_tx=2",
        "200 distinct blobs must replay in 2 batches with zero per-object enqueues"
    );
}

fn setup_psf_error_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().unwrap();
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);
    fs::write(p.join("a.txt"), "initial\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "stage base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );
    fs::write(p.join("unstaged.txt"), "pending\n").unwrap();
    fs::write(p.join("list.txt"), "unstaged.txt\n").unwrap();
    fs::write(p.join("empty.txt"), "").unwrap();
    repo
}

#[test]
fn pathspec_from_file_interactive_conflict_precedes_declined() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(
        &["add", "--pathspec-from-file=list.txt", "--interactive"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        ),
        "expected Git conflict diagnostic, got: {stderr}"
    );
}

#[test]
fn pathspec_from_file_patch_uses_git_conflict_name() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(
        &["add", "--pathspec-from-file=list.txt", "--patch"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together"
        ),
        "expected Git conflict diagnostic, got: {stderr}"
    );
}

#[test]
fn pathspec_from_file_edit_conflict_precedes_unknown() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(
        &["add", "--pathspec-from-file=list.txt", "--edit"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("options '--pathspec-from-file' and '--edit' cannot be used together"),
        "expected Git --edit conflict diagnostic, got: {stderr}"
    );
}

#[test]
fn pathspec_file_nul_requires_from_file_git_diagnostic() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(&["add", "--pathspec-file-nul"], repo.path());
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("the option '--pathspec-file-nul' requires '--pathspec-from-file'."),
        "expected Git requires diagnostic, got: {stderr}"
    );
}

#[test]
fn empty_pathspec_file_is_successful_diagnosed_noop() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(&["add", "--pathspec-from-file=empty.txt"], repo.path());
    assert_eq!(out.status.code(), Some(0));
    assert!(
        out.stdout.is_empty(),
        "stdout must be empty, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let normalized = stderr.replace("\r\n", "\n");
    assert_eq!(normalized, "Nothing specified, nothing added.\n");
}

#[test]
fn pathspec_from_file_positional_conflict_stays_stable() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(
        &["add", "--pathspec-from-file=list.txt", "unstaged.txt"],
        repo.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("'--pathspec-from-file' and pathspec arguments cannot be used together"),
        "expected positional conflict diagnostic, got: {stderr}"
    );
}

#[test]
fn standalone_interactive_fails_closed_before_execute() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(&["add", "--interactive"], repo.path());
    assert_eq!(out.status.code(), Some(128));
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-UNSUPPORTED-001");
}

#[test]
fn standalone_edit_fails_closed_before_execute() {
    let repo = setup_psf_error_repo();
    let out = run_libra_command(&["add", "--edit"], repo.path());
    assert_eq!(out.status.code(), Some(129));
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002");
}

#[test]
fn standalone_interactive_keeps_index_bytes_unchanged() {
    use sha2::{Digest, Sha256};

    let repo = setup_psf_error_repo();
    let index_path = repo.path().join(".libra/index");
    let before = fs::read(&index_path).expect("read index before");
    let before_sha = Sha256::digest(&before);

    let out = run_libra_command(&["add", "--interactive"], repo.path());
    assert!(!out.status.success());

    let after = fs::read(&index_path).expect("read index after");
    assert_eq!(before, after, "index bytes must not change");
    assert_eq!(before_sha, Sha256::digest(&after));
}

#[test]
fn standalone_edit_keeps_index_bytes_unchanged() {
    use sha2::{Digest, Sha256};

    let repo = setup_psf_error_repo();
    let index_path = repo.path().join(".libra/index");
    let before = fs::read(&index_path).expect("read index before");
    let before_sha = Sha256::digest(&before);

    let out = run_libra_command(&["add", "--edit"], repo.path());
    assert!(!out.status.success());

    let after = fs::read(&index_path).expect("read index after");
    assert_eq!(before, after, "index bytes must not change");
    assert_eq!(before_sha, Sha256::digest(&after));
}

#[test]
fn i662_empty_repo_root_pathspecs_succeed_silently_without_writing_index() {
    // AC1–AC30: 6 empty-repo root / whole-tree invocations at repo root.
    let cases: &[&[&str]] = &[
        &["add", "-A", "."],
        &["add", "-A", "--", "."],
        &["add", "--all", "."],
        &["add", "."],
        &["add", ":/"],
        &["add", "-A"],
    ];
    for argv in cases {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let index_path = repo.path().join(".libra/index");
        let before = fs::read(&index_path).ok();

        let out = run_libra_command(argv, repo.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "{argv:?} must exit 0, stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            out.stdout.is_empty(),
            "{argv:?} stdout must be 0 bytes, got {:?}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            out.stderr.is_empty(),
            "{argv:?} stderr must be 0 bytes, got {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(&index_path).ok(),
            before,
            "{argv:?} must not create or modify .libra/index"
        );
        let ls = run_libra_command(&["ls-files"], repo.path());
        assert_cli_success(&ls, "ls-files");
        assert!(
            ls.stdout.is_empty(),
            "{argv:?} must leave ls-files empty, got {:?}",
            String::from_utf8_lossy(&ls.stdout)
        );
    }

    // AC31–AC35: `add ..` from a direct subdirectory resolves to the repo root.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let sub = repo.path().join("sub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        let index_path = repo.path().join(".libra/index");
        let before = fs::read(&index_path).ok();

        let out = run_libra_command(&["add", ".."], &sub);
        assert_eq!(out.status.code(), Some(0));
        assert!(out.stdout.is_empty());
        assert!(out.stderr.is_empty());
        assert_eq!(fs::read(&index_path).ok(), before);
        let ls = run_libra_command(&["ls-files"], &sub);
        assert_cli_success(&ls, "ls-files in sub");
        assert!(ls.stdout.is_empty());
    }
}

#[test]
fn i662_empty_repo_nonroot_and_mixed_pathspecs_fail_with_literal() {
    // AC36–AC44: non-root and mixed inputs report LBR-CLI-003 and the unmatched literal.
    for argv in [
        &["add", "nonexistent"][..],
        &["add", ".", "nonexistent"][..],
        &["add", ":/", "nonexistent"][..],
    ] {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let out = run_libra_command(argv, repo.path());
        assert!(!out.status.success(), "{argv:?} must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-003"),
            "{argv:?} must report LBR-CLI-003, stderr:\n{stderr}"
        );
        assert!(
            stderr.contains("nonexistent"),
            "{argv:?} must name 'nonexistent', stderr:\n{stderr}"
        );
    }

    // AC45–AC46: `add .` from a subdirectory resolves to `sub`, not repo root.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let sub = repo.path().join("sub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        let out = run_libra_command(&["add", "."], &sub);
        assert!(!out.status.success(), "subdir `add .` must fail");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-003"),
            "subdir `add .` must report LBR-CLI-003, stderr:\n{stderr}"
        );
    }
}

#[test]
fn i662_nonempty_and_committed_empty_index_repos_preserve_semantics() {
    // AC47–AC50: committed repo still rejects nonexistent and stages new worktree files.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        configure_identity_via_cli(repo.path());
        fs::write(repo.path().join("init.txt"), "init\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "init.txt"], repo.path()),
            "add init.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], repo.path()),
            "commit init",
        );

        let err = run_libra_command(&["add", "nonexistent"], repo.path());
        assert!(!err.status.success());
        assert!(String::from_utf8_lossy(&err.stderr).contains("LBR-CLI-003"));

        fs::write(repo.path().join("f"), "x\n").unwrap();
        let ok = run_libra_command(&["add", "-A", "."], repo.path());
        assert_cli_success(&ok, "nonempty add -A .");
        let ls = run_libra_command(&["ls-files"], repo.path());
        assert_cli_success(&ls, "ls-files");
        let listed = String::from_utf8_lossy(&ls.stdout);
        assert!(
            listed.lines().any(|line| line == "f"),
            "ls-files:\n{listed}"
        );
    }

    // AC55–AC56: committed HEAD with an empty index must NOT take the empty-repo shortcut.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        configure_identity_via_cli(repo.path());
        fs::write(repo.path().join("init.txt"), "init\n").unwrap();
        assert_cli_success(
            &run_libra_command(&["add", "init.txt"], repo.path()),
            "add init.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "init", "--no-verify"], repo.path()),
            "commit init",
        );
        assert_cli_success(
            &run_libra_command(&["rm", "init.txt"], repo.path()),
            "rm init.txt",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "empty", "--no-verify"], repo.path()),
            "commit empty",
        );
        let ls = run_libra_command(&["ls-files"], repo.path());
        assert_cli_success(&ls, "ls-files empty");
        assert!(ls.stdout.is_empty());

        let err = run_libra_command(&["add", "."], repo.path());
        assert!(!err.status.success(), "HEAD+empty index `add .` must fail");
        assert!(
            String::from_utf8_lossy(&err.stderr).contains("LBR-CLI-003"),
            "stderr:\n{}",
            String::from_utf8_lossy(&err.stderr)
        );
    }
}

#[test]
fn i662_special_modes_and_long_magic_boundaries() {
    // Modes that must NOT allow the empty-repo root shortcut:
    // AC53–AC54 (-N), AC59–AC60 (--refresh), AC64–AC65 (--renormalize),
    // AC67–AC68 (--sparse), AC69 (--update).
    for (argv, expect_lbr_cli_003) in [
        (&["add", "-N", "."][..], true),
        (&["add", "--refresh", "."][..], true),
        (&["add", "--renormalize", "."][..], true),
        (&["add", "--sparse", "."][..], true),
        (&["add", "--update", "."][..], true),
    ] {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let out = run_libra_command(argv, repo.path());
        assert!(!out.status.success(), "{argv:?} must fail in empty repo");
        if expect_lbr_cli_003 {
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(
                stderr.contains("LBR-CLI-003"),
                "{argv:?} must report LBR-CLI-003, stderr:\n{stderr}"
            );
        }
    }

    // AC70: `--dry-run --ignore-missing .` keeps the existing ignore-missing
    // warning path rather than being silently swallowed by the empty-repo shortcut.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let out = run_libra_command(&["add", "--dry-run", "--ignore-missing", "."], repo.path());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--ignore-missing"),
            "expected --ignore-missing warning to be preserved, rc={:?}, stderr:\n{stderr}",
            out.status.code()
        );
    }

    // AC76–AC79: long-form positive magic specs are rejected in empty repos.
    for spec in [":(top).", ":(literal).", ":(glob).", ":(icase)."] {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let out = run_libra_command(&["add", spec], repo.path());
        assert!(
            !out.status.success(),
            "long magic {spec:?} must fail in empty repo"
        );
    }

    // AC80–AC81: exclude-only `:(exclude).` keeps exit 0 AND still runs `save_index`.
    {
        let repo = tempdir().expect("tempdir");
        init_repo_via_cli(repo.path());
        let index_path = repo.path().join(".libra/index");
        assert!(
            !index_path.exists(),
            "freshly initialized repo must not have .libra/index yet"
        );
        let out = run_libra_command(&["add", ":(exclude)."], repo.path());
        assert_eq!(
            out.status.code(),
            Some(0),
            "AC80: `add :(exclude).` must keep exit 0, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            index_path.exists(),
            "AC81: `add :(exclude).` must still execute save_index"
        );
    }
}

// ============================================================================
// I659-02 (issues/659.md): `add --refresh` TTY/pipe silence & stderr contract
// ============================================================================

fn i659_add_committed_repo(stat_dirty: bool) -> tempfile::TempDir {
    let repo = tempdir().expect("tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    super::configure_identity_via_cli(root);
    fs::write(root.join("f"), "a\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "one", "--no-verify"], root),
        "commit one",
    );
    if stat_dirty {
        let file = fs::File::options()
            .write(true)
            .open(root.join("f"))
            .expect("open f");
        file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
            .expect("backdate f");
    }
    repo
}

#[test]
fn refresh_success_stderr_empty() {
    let repo = i659_add_committed_repo(true);
    let out = run_libra_command(&["add", "--refresh", "f"], repo.path());
    assert_cli_success(&out, "add --refresh f");
    assert!(
        out.stdout.is_empty(),
        "stdout={:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn refresh_tty_without_verbose_is_silent() {
    let repo = i659_add_committed_repo(true);
    let out = run_libra_command_with_env(
        &["add", "--refresh", "f"],
        repo.path(),
        &[("LIBRA_ADD_TTY", "1")],
    );
    assert_cli_success(&out, "add --refresh f (TTY)");
    assert!(
        out.stdout.is_empty(),
        "pure refresh on TTY must stay silent, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn refresh_verbose_prints_summary() {
    let repo = i659_add_committed_repo(true);
    let out = run_libra_command(&["add", "--refresh", "--verbose", "f"], repo.path());
    assert_cli_success(&out, "add --refresh --verbose f");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refreshed: f\nrefreshed 1 file\n"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn refresh_noop_tty_is_silent() {
    let repo = i659_add_committed_repo(false);
    let out = run_libra_command_with_env(
        &["add", "--refresh", "f"],
        repo.path(),
        &[("LIBRA_ADD_TTY", "1")],
    );
    assert_cli_success(&out, "add --refresh f no-op (TTY)");
    assert!(
        out.stdout.is_empty(),
        "no-op refresh on TTY must stay silent, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn refresh_dry_run_suppressed() {
    let repo = i659_add_committed_repo(true);
    let out = run_libra_command_with_env(
        &["add", "--refresh", "--dry-run", "f"],
        repo.path(),
        &[("LIBRA_ADD_TTY", "1")],
    );
    assert_cli_success(&out, "add --refresh --dry-run f (TTY)");
    assert!(
        out.stdout.is_empty(),
        "pure refresh --dry-run on TTY must stay silent, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn plain_dry_run_still_reports() {
    let repo = i659_add_committed_repo(false);
    fs::write(repo.path().join("g"), "b\n").expect("write g");
    let out = run_libra_command_with_env(
        &["add", "--dry-run", "g"],
        repo.path(),
        &[("LIBRA_ADD_TTY", "1")],
    );
    assert_cli_success(&out, "add --dry-run g (TTY)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("add: g") && stdout.contains("(dry run, no files were staged)"),
        "plain add --dry-run must still report preview, got: {stdout:?}"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn plain_add_tty_summary_unchanged() {
    let repo = i659_add_committed_repo(false);
    fs::write(repo.path().join("g"), "b\n").expect("write g");
    let out = run_libra_command_with_env(&["add", "g"], repo.path(), &[("LIBRA_ADD_TTY", "1")]);
    assert_cli_success(&out, "add g (TTY)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.trim().is_empty(),
        "plain add on TTY must keep its summary, got empty stdout"
    );
    assert!(
        out.stderr.is_empty(),
        "stderr={:?}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #1041 I1041-04: index epoch publisher & add resolve-undo journal
// ---------------------------------------------------------------------------

fn setup_issue1041_conflict_repo(with_initial_commit: bool) -> tempfile::TempDir {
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

    if with_initial_commit {
        fs::write(p.join("keep.txt"), "keep\n").expect("write keep.txt");
        assert_cli_success(&run_libra_command(&["add", "keep.txt"], p), "add keep.txt");
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "initial", "--no-verify"], p),
            "commit initial",
        );
    }

    let hash_blob = |content: &str| -> git_internal::hash::ObjectHash {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, content);
        assert_cli_success(&out, "hash-object -w");
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse()
            .expect("parse blob hash")
    };

    let index_path = p.join(".libra/index");
    let mut index = if index_path.exists() {
        git_internal::internal::index::Index::load(&index_path).expect("load index")
    } else {
        git_internal::internal::index::Index::new()
    };

    for (stage, payload) in [(1u8, "base\n"), (2u8, "ours\n"), (3u8, "theirs\n")] {
        let oid = hash_blob(payload);
        let mut entry = git_internal::internal::index::IndexEntry::new_from_blob(
            "conflict.txt".to_string(),
            oid,
            u32::try_from(payload.len()).expect("len fits u32"),
        );
        entry.flags.stage = stage;
        index.add(entry);
    }
    index.save(&index_path).expect("save conflicted index");
    fs::write(p.join("conflict.txt"), "resolved\n").expect("write resolved worktree file");
    repo
}

#[test]
fn add_issue1041_same_bytes_bump_epoch() {
    let repo = setup_issue1041_conflict_repo(true);
    let index_path = repo.path().join(".libra/index");

    let index = git_internal::internal::index::Index::load(&index_path).expect("load index");
    let state1 = libra::utils::index_tx::publish(&index, &index_path).expect("first publish");
    let bytes1 = fs::read(&index_path).expect("read index bytes after first publish");

    let state2 = libra::utils::index_tx::publish(&index, &index_path).expect("second publish");
    let bytes2 = fs::read(&index_path).expect("read index bytes after second publish");

    assert_eq!(
        bytes1, bytes2,
        "two publishes must write identical index bytes"
    );
    assert_eq!(
        state2.epoch,
        state1.epoch + 1,
        "publishing identical index bytes must still bump epoch"
    );

    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let persisted: libra::utils::index_tx::EpochState =
        serde_json::from_slice(&fs::read(&epoch_file).expect("read epoch file"))
            .expect("parse epoch file");
    assert_eq!(persisted.epoch, state2.epoch);
}

#[test]
fn add_issue1041_preview_leaves_real_journal() {
    let repo = setup_issue1041_conflict_repo(true);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "add conflict.txt",
    );

    let index_path = p.join(".libra/index");
    let journal_file = libra::utils::index_tx::journal_path(&index_path);
    let before = fs::read(&journal_file).expect("real resolve-undo journal must exist");

    // Modify another tracked file and run `commit --dry-run -a`, which writes a
    // preview index in `.libra/`.
    fs::write(p.join("keep.txt"), "modified keep\n").expect("modify keep.txt");
    let dry_run = run_libra_command(&["commit", "--dry-run", "-a", "-m", "preview"], p);
    assert_cli_success(&dry_run, "commit --dry-run -a");

    let after = fs::read(&journal_file).expect("real resolve-undo journal still exists");
    assert_eq!(
        before, after,
        "preview index from `commit --dry-run -a` must not alter real `.resolve-undo` bytes"
    );
}

#[test]
fn add_issue1041_publish_failure_keeps_journal() {
    let repo = setup_issue1041_conflict_repo(true);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "initial add conflict.txt",
    );

    let index_path = p.join(".libra/index");
    let journal_file = libra::utils::index_tx::journal_path(&index_path);
    let before_journal = fs::read(&journal_file).expect("read journal before failure");

    fs::write(p.join("extra.txt"), "extra\n").expect("write extra.txt");
    let failed = run_libra_command_with_env(
        &["add", "extra.txt"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_INDEX_TX_FAIL", "before-replace"),
        ],
    );
    assert!(
        !failed.status.success(),
        "add with before-replace failpoint must fail"
    );

    let after_journal = fs::read(&journal_file).expect("read journal after failure");
    assert_eq!(
        before_journal, after_journal,
        "publish failure before replacing final index must leave old journal bytes unchanged"
    );
}

#[test]
fn add_issue1041_epoch_file_failure_is_not_valid() {
    let repo = setup_issue1041_conflict_repo(true);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "initial add conflict.txt",
    );

    let index_path = p.join(".libra/index");
    let epoch_file = libra::utils::index_tx::epoch_path(&index_path);
    let epoch_before = fs::read(&epoch_file).expect("read epoch file before failure");

    fs::write(p.join("newfile.txt"), "brand new\n").expect("write newfile.txt");
    let failed = run_libra_command_with_env(
        &["add", "newfile.txt"],
        p,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_INDEX_TX_FAIL", "epoch-file"),
        ],
    );
    assert!(
        !failed.status.success(),
        "add with LIBRA_TEST_INDEX_TX_FAIL=epoch-file must fail"
    );

    // AC4: final index was already replaced and contains newfile.txt.
    let updated_index =
        git_internal::internal::index::Index::load(&index_path).expect("load replaced index");
    assert!(
        updated_index.tracked("newfile.txt", 0),
        "final index must already be replaced when epoch-file write fails"
    );

    // AC5: epoch file retains pre-failure bytes.
    let epoch_after = fs::read(&epoch_file).expect("read epoch file after failure");
    assert_eq!(
        epoch_before, epoch_after,
        "epoch file must retain pre-failure bytes after epoch-file failure"
    );

    // AC6: index_tx validity check reports invalid.
    assert!(
        !libra::utils::index_tx::is_valid(&index_path).expect("is_valid lock"),
        "index_tx validity must report false when epoch file was not updated"
    );
}

#[test]
fn add_issue1041_oversize_journal_ignored() {
    let repo = setup_issue1041_conflict_repo(true);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "initial add conflict.txt",
    );

    let index_path = p.join(".libra/index");
    let journal_file = libra::utils::index_tx::journal_path(&index_path);

    // Write > 16 MiB (16_777_216 + 1 bytes) to `.resolve-undo`.
    let oversized = vec![b' '; (libra::utils::index_tx::MAX_JOURNAL_BYTES as usize) + 1];
    fs::write(&journal_file, &oversized).expect("write oversized journal");

    let loaded = libra::utils::index_tx::load_valid_journal(&index_path)
        .expect("load_valid_journal succeeds");
    assert!(
        loaded.is_none(),
        "journal exceeding 16777216 bytes must be treated as no records"
    );

    // Subsequent `add` still succeeds cleanly and replaces the oversized journal.
    fs::write(p.join("ok.txt"), "ok\n").expect("write ok.txt");
    assert_cli_success(&run_libra_command(&["add", "ok.txt"], p), "add ok.txt");
    assert!(
        fs::metadata(&journal_file).expect("journal metadata").len()
            <= libra::utils::index_tx::MAX_JOURNAL_BYTES
    );
}

#[test]
fn add_issue1041_unborn_head_zero_oid() {
    let repo = setup_issue1041_conflict_repo(false);
    let p = repo.path();
    assert_cli_success(
        &run_libra_command(&["add", "conflict.txt"], p),
        "add conflict.txt on unborn HEAD",
    );

    let index_path = p.join(".libra/index");
    let journal = libra::utils::index_tx::load_valid_journal(&index_path)
        .expect("load_valid_journal")
        .expect("journal must be valid after add");
    let record = journal
        .records
        .get("conflict.txt")
        .expect("resolve-undo record for conflict.txt must exist");
    assert_eq!(
        record.head,
        "0".repeat(40),
        "unborn HEAD must record all-zero OID matching repo hash width"
    );
    assert!(record.stage1.is_some());
    assert!(record.stage2.is_some());
    assert!(record.stage3.is_some());
}

/// IN-06 (M-SLATER L11): index chmod failure in a shared repository surfaces `LBR-IO-002` from `libra add`
/// without publishing or mutating the live `.libra/index`.
#[cfg(unix)]
#[test]
fn test_shared_repo_index_chmod_failure_is_io_error() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo_l11");
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false", "--shared=group"], &repo),
        "init group repo",
    );
    fs::write(repo.join("a.txt"), "hello\n").unwrap();

    // 1. Fresh repo with no live index yet: chmod failure must not publish `.libra/index`.
    let out = super::run_libra_command_with_env(
        &["add", "a.txt"],
        &repo,
        &[("LIBRA_TEST_SHARED_PERM_FAIL", "index-chmod")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "expected exit 128 on index chmod failure, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = super::parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-IO-002");
    assert!(
        report.message.contains("shared permissions"),
        "expected index chmod path context, got: {}",
        report.message
    );
    assert!(
        !repo.join(".libra/index").exists(),
        "live .libra/index must not be published when index chmod fails"
    );

    // 2. Existing live index: chmod failure on a subsequent `add` must leave the live index intact.
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo), "add a.txt");
    let index_before = fs::read(repo.join(".libra/index")).unwrap();
    fs::write(repo.join("b.txt"), "second\n").unwrap();
    let out2 = super::run_libra_command_with_env(
        &["add", "b.txt"],
        &repo,
        &[("LIBRA_TEST_SHARED_PERM_FAIL", "index-chmod")],
    );
    assert_eq!(
        out2.status.code(),
        Some(128),
        "expected exit 128 on second index chmod failure, stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(
        fs::read(repo.join(".libra/index")).unwrap(),
        index_before,
        "existing .libra/index must remain unchanged when index chmod fails"
    );
}

// ============================================================================
// I660-26 (issues/660.md): `add` refresh I/O failure reports path, says
// "index is not updated", exits non-zero, and preserves on-disk index bytes.
// ============================================================================

fn setup_i660_26_refresh_io_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);
    fs::create_dir_all(root.join("sub")).expect("mkdir sub");
    fs::write(root.join("sub/tracked.txt"), "unchanged-body\n").expect("write tracked file");
    assert_cli_success(
        &run_libra_command(&["add", "sub/tracked.txt"], root),
        "stage tracked file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit tracked file",
    );
    // Stage-candidate companion file so `add .` enters the normal staging + refresh path
    // and would otherwise rewrite `.libra/index` unless refresh fails closed before save.
    fs::write(root.join("new.txt"), "pending-content\n").expect("write pending file");
    repo
}

#[test]
fn add_refresh_io_error_reports_path() {
    let repo = setup_i660_26_refresh_io_repo();
    let root = repo.path();
    let out = super::run_libra_command_with_env(
        &["add", "."],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("sub/tracked.txt"),
        "AC1: expected failing repo-relative path 'sub/tracked.txt' in stderr, got:\n{stderr}"
    );
    assert!(
        !stderr.contains(&root.display().to_string()),
        "security: error message must not leak absolute repo path '{}', got:\n{stderr}",
        root.display()
    );
}

#[test]
fn add_refresh_io_error_says_index_not_updated() {
    let repo = setup_i660_26_refresh_io_repo();
    let out = super::run_libra_command_with_env(
        &["add", "."],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("index is not updated"),
        "AC2: expected 'index is not updated' in stderr, got:\n{stderr}"
    );
}

#[test]
fn add_refresh_io_error_nonzero_exit() {
    let repo = setup_i660_26_refresh_io_repo();
    let out = super::run_libra_command_with_env(
        &["add", "."],
        repo.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    assert!(
        !out.status.success(),
        "AC3: expected non-zero exit status, got {:?}, stderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn add_refresh_io_error_preserves_index() {
    let repo = setup_i660_26_refresh_io_repo();
    let root = repo.path();
    let index_path = root.join(".libra/index");
    let before = fs::read(&index_path).expect("read .libra/index before add");

    let out = super::run_libra_command_with_env(
        &["add", "."],
        root,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_RESET_FAIL_STAT_REFRESH", "stat"),
        ],
    );
    assert!(
        !out.status.success(),
        "precondition: add must fail on refresh I/O error"
    );

    let after = fs::read(&index_path).expect("read .libra/index after add");
    assert_eq!(
        before, after,
        "AC4: .libra/index bytes must remain unchanged when refresh fails with an I/O error"
    );
}

// ============================================================================
// I660-11: `add -u` / `add --refresh` symlink stat refresh regression
// ============================================================================

#[cfg(unix)]
fn backdate_symlink_nofollow(path: &Path) {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let c_path = CString::new(path.as_os_str().as_bytes()).expect("valid C path");
    let ts = libc::timespec {
        tv_sec: 1_600_000_000,
        tv_nsec: 0,
    };
    let times = [ts, ts];
    // SAFETY: `c_path` is NUL-terminated and `times` holds two valid `timespec` structs.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(
        rc,
        0,
        "utimensat(AT_SYMLINK_NOFOLLOW) failed on {}: {}",
        path.display(),
        std::io::Error::last_os_error()
    );
}

#[cfg(unix)]
fn setup_i660_11_symlink_repo() -> tempfile::TempDir {
    let repo = tempdir().expect("create tempdir");
    let root = repo.path();
    super::init_repo_via_cli(root);
    super::configure_identity_via_cli(root);
    fs::write(root.join("target.txt"), "target content\n").expect("write target");
    std::os::unix::fs::symlink("target.txt", root.join("link")).expect("create symlink");
    super::assert_cli_success(
        &run_libra_command(&["add", "target.txt", "link"], root),
        "stage target and link",
    );
    super::assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], root),
        "commit initial",
    );

    // Backdate both `target.txt` and `link` to a past timestamp so `link` is
    // stat-dirty relative to the index while its target bytes are unchanged,
    // and strictly older than `.libra/index` once refreshed.
    backdate_symlink_nofollow(&root.join("target.txt"));
    backdate_symlink_nofollow(&root.join("link"));

    let pre = run_libra_command(&["diff-files", "--name-only"], root);
    super::assert_cli_success(&pre, "pre diff-files");
    assert!(
        String::from_utf8_lossy(&pre.stdout)
            .lines()
            .any(|line| line == "link"),
        "precondition: stat-dirty symlink 'link' must appear in diff-files before refresh, got:\n{}",
        String::from_utf8_lossy(&pre.stdout)
    );
    repo
}

#[cfg(unix)]
#[test]
fn add_update_symlink_clears_diff_files() {
    let repo = setup_i660_11_symlink_repo();
    let root = repo.path();

    let out = run_libra_command(&["add", "-u"], root);
    super::assert_cli_success(&out, "add -u");

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    super::assert_cli_success(&diff, "diff-files --name-only after add -u");
    assert!(
        String::from_utf8_lossy(&diff.stdout).trim().is_empty(),
        "AC4: diff-files --name-only must be empty after `add -u` refreshes unchanged symlink, got:\n{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[cfg(unix)]
#[test]
fn add_refresh_symlink_clears_diff_files() {
    let repo = setup_i660_11_symlink_repo();
    let root = repo.path();

    let out = run_libra_command(&["add", "--refresh", "."], root);
    super::assert_cli_success(&out, "add --refresh .");

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    super::assert_cli_success(&diff, "diff-files --name-only after add --refresh");
    assert!(
        String::from_utf8_lossy(&diff.stdout).trim().is_empty(),
        "AC5: diff-files --name-only must be empty after `add --refresh` refreshes unchanged symlink, got:\n{}",
        String::from_utf8_lossy(&diff.stdout)
    );
}

#[cfg(unix)]
#[test]
fn add_refresh_symlink_reports_real_change() {
    let repo = setup_i660_11_symlink_repo();
    let root = repo.path();

    // Replace symlink with a different target so the real change must remain reported.
    fs::remove_file(root.join("link")).expect("remove original symlink");
    std::os::unix::fs::symlink("other-target.txt", root.join("link"))
        .expect("recreate symlink with new target");
    backdate_symlink_nofollow(&root.join("link"));

    let out = run_libra_command(&["add", "--refresh", "."], root);
    super::assert_cli_success(&out, "add --refresh . with changed symlink target");

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    super::assert_cli_success(&diff, "diff-files --name-only");
    let lines: Vec<&str> = std::str::from_utf8(&diff.stdout)
        .expect("utf8 diff-files")
        .lines()
        .collect();
    assert!(
        lines.contains(&"link"),
        "AC6: real symlink target change must still be reported by diff-files --name-only, got: {lines:?}"
    );
}

#[cfg(unix)]
#[test]
fn add_refresh_symlink_reports_type_change() {
    let repo = setup_i660_11_symlink_repo();
    let root = repo.path();

    // Replace symlink `link` with a regular file holding the same bytes as the
    // original symlink target, and replace regular file `target.txt` with a symlink.
    fs::remove_file(root.join("link")).expect("remove symlink");
    fs::write(root.join("link"), "target.txt").expect("write regular file at symlink path");
    backdate_symlink_nofollow(&root.join("link"));

    fs::remove_file(root.join("target.txt")).expect("remove regular file");
    std::os::unix::fs::symlink("link", root.join("target.txt"))
        .expect("replace regular file with symlink");
    backdate_symlink_nofollow(&root.join("target.txt"));

    let out = run_libra_command(&["add", "--refresh", "."], root);
    super::assert_cli_success(&out, "add --refresh . with type changes");

    let diff = run_libra_command(&["diff-files", "--name-only"], root);
    super::assert_cli_success(&diff, "diff-files --name-only");
    let lines: Vec<&str> = std::str::from_utf8(&diff.stdout)
        .expect("utf8 diff-files")
        .lines()
        .collect();
    assert!(
        lines.contains(&"link"),
        "AC7: symlink replaced by regular file must be reported by diff-files --name-only, got: {lines:?}"
    );
    assert!(
        lines.contains(&"target.txt"),
        "AC7: regular file replaced by symlink must be reported by diff-files --name-only, got: {lines:?}"
    );
}

#[cfg(unix)]
fn in01_setup_loop_repo() -> tempfile::TempDir {
    use std::os::unix::fs::symlink;

    let repo = tempdir().expect("create IN-01 add tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    symlink("loop2", root.join("loop1")).expect("create loop1 -> loop2");
    symlink("loop1", root.join("loop2")).expect("create loop2 -> loop1");
    repo
}

#[cfg(unix)]
fn in01_ls_files_stage0(root: &Path, path: &str) -> (String, String) {
    let out = run_libra_command(&["ls-files", "-s", "--", path], root);
    super::assert_cli_success(&out, &format!("ls-files -s -- {path}"));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout
        .lines()
        .next()
        .unwrap_or_else(|| panic!("expected stage-0 entry for {path}, got empty output"));
    let parts: Vec<&str> = line.split_whitespace().collect();
    assert!(
        parts.len() >= 4,
        "unexpected ls-files -s line for {path}: {line}"
    );
    (parts[0].to_string(), parts[1].to_string())
}

#[cfg(unix)]
#[test]
fn in01_add_loop() {
    let repo = in01_setup_loop_repo();
    let out = run_libra_command(&["add", "loop1", "loop2"], repo.path());
    super::assert_cli_success(&out, "add loop1 loop2 with mutual symlink cycle");
    println!("IN01_BODY_REACHED=command::add_test::in01_add_loop");
}

#[cfg(unix)]
#[test]
fn in01_index_mode() {
    let repo = in01_setup_loop_repo();
    super::assert_cli_success(
        &run_libra_command(&["add", "loop1", "loop2"], repo.path()),
        "add loop1 loop2",
    );
    let (mode, _oid) = in01_ls_files_stage0(repo.path(), "loop1");
    assert_eq!(mode, "120000", "loop1 index mode must be 120000");
    println!("IN01_BODY_REACHED=command::add_test::in01_index_mode");
}

#[cfg(unix)]
#[test]
fn in01_index_blob() {
    let repo = in01_setup_loop_repo();
    super::assert_cli_success(
        &run_libra_command(&["add", "loop1", "loop2"], repo.path()),
        "add loop1 loop2",
    );
    let (_mode, oid) = in01_ls_files_stage0(repo.path(), "loop1");
    let cat = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    super::assert_cli_success(&cat, "cat-file -p loop1 blob");
    assert_eq!(cat.stdout, b"loop2", "loop1 blob content must be 'loop2'");
    println!("IN01_BODY_REACHED=command::add_test::in01_index_blob");
}

#[cfg(unix)]
#[test]
fn in01_add_plain_with_loop() {
    let repo = in01_setup_loop_repo();
    fs::write(repo.path().join("plain"), b"plain").expect("write plain file");
    super::assert_cli_success(
        &run_libra_command(&["add", "plain"], repo.path()),
        "add plain alongside symlink loop",
    );
    let (mode, oid) = in01_ls_files_stage0(repo.path(), "plain");
    assert_eq!(mode, "100644", "plain index mode must be 100644");
    let cat = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    super::assert_cli_success(&cat, "cat-file -p plain blob");
    assert_eq!(
        cat.stdout, b"plain",
        "plain blob content must match 'plain'"
    );
    println!("IN01_BODY_REACHED=command::add_test::in01_add_plain_with_loop");
}

#[cfg(unix)]
#[test]
fn in01_add_dangle_with_loop() {
    use std::os::unix::fs::symlink;

    let repo = in01_setup_loop_repo();
    symlink("missing", repo.path().join("dangle")).expect("create dangle -> missing");
    super::assert_cli_success(
        &run_libra_command(&["add", "dangle"], repo.path()),
        "add dangle alongside symlink loop",
    );
    let (mode, oid) = in01_ls_files_stage0(repo.path(), "dangle");
    assert_eq!(mode, "120000", "dangle index mode must be 120000");
    let cat = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    super::assert_cli_success(&cat, "cat-file -p dangle blob");
    assert_eq!(
        cat.stdout, b"missing",
        "dangle blob content must be 'missing'"
    );
    println!("IN01_BODY_REACHED=command::add_test::in01_add_dangle_with_loop");
}

#[cfg(unix)]
#[test]
fn in01_loop2_index_mode() {
    let repo = in01_setup_loop_repo();
    super::assert_cli_success(
        &run_libra_command(&["add", "loop1", "loop2"], repo.path()),
        "add loop1 loop2",
    );
    let (mode, _oid) = in01_ls_files_stage0(repo.path(), "loop2");
    assert_eq!(mode, "120000", "loop2 index mode must be 120000");
    println!("IN01_BODY_REACHED=command::add_test::in01_loop2_index_mode");
}

#[cfg(unix)]
#[test]
fn in01_loop2_index_blob() {
    let repo = in01_setup_loop_repo();
    super::assert_cli_success(
        &run_libra_command(&["add", "loop1", "loop2"], repo.path()),
        "add loop1 loop2",
    );
    let (_mode, oid) = in01_ls_files_stage0(repo.path(), "loop2");
    let cat = run_libra_command(&["cat-file", "-p", &oid], repo.path());
    super::assert_cli_success(&cat, "cat-file -p loop2 blob");
    assert_eq!(cat.stdout, b"loop1", "loop2 blob content must be 'loop1'");
    println!("IN01_BODY_REACHED=command::add_test::in01_loop2_index_blob");
}

#[test]
fn lf08a_icase_conservative_regression() {
    let repo = tempdir().expect("create lf08a add tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    configure_identity_via_cli(root);

    fs::create_dir_all(root.join("fOo")).expect("mkdir fOo");
    fs::create_dir_all(root.join("foo")).expect("mkdir foo");
    fs::write(root.join(".libraignore"), "fOo/*.ign\n").expect("write .libraignore");
    fs::write(root.join("fOo/BAR.txt"), "mixed\n").expect("write fOo/BAR.txt");
    fs::write(root.join("foo/BAR.txt"), "lower\n").expect("write foo/BAR.txt");

    let sub = root.join("fOo");
    // Adding :(icase)bar.txt from fOo stages fOo/BAR.txt and does not stage foo/BAR.txt.
    let add_out = run_libra_command(&["add", ":(icase)bar.txt"], &sub);
    super::assert_cli_success(&add_out, "add :(icase)bar.txt from fOo");

    let tracked = run_libra_command(&["ls-files"], root);
    super::assert_cli_success(&tracked, "ls-files after add");
    let lines: Vec<&str> = std::str::from_utf8(&tracked.stdout)
        .expect("utf8 ls-files")
        .lines()
        .collect();
    assert_eq!(
        lines,
        vec!["fOo/BAR.txt"],
        "add :(icase)bar.txt from fOo must stage only fOo/BAR.txt"
    );

    // Conservative ignore classification via positive_spec_match_path under literal cwd:
    // fOo/missing.ign is ignored by fOo/*.ign and must be reported as ignored rather than missing.
    let ignore_missing = run_libra_command(
        &[
            "add",
            "--dry-run",
            "--ignore-missing",
            ":(icase)missing.ign",
        ],
        &sub,
    );
    assert!(
        !ignore_missing.status.success(),
        "ignored missing :(icase) spec under literal cwd must fail with ignored-path diagnostic"
    );
    let stderr = String::from_utf8_lossy(&ignore_missing.stderr);
    assert!(
        stderr.contains("ignored") && stderr.contains("missing.ign"),
        "expected ignored diagnostic for :(icase)missing.ign, got:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// Issue #557 (CO-32): `add` core.fileMode `-c` override acceptance
// ---------------------------------------------------------------------------

#[test]
fn cfg32_add_mode() {
    let repo = create_committed_repo_via_cli();
    let root = repo.path();

    // Invalid core.fileMode override fails closed before staging.
    std::fs::write(root.join("bad.txt"), "bad\n").expect("write bad.txt");
    let invalid = run_libra_command(&["-c", "core.fileMode=notabool", "add", "bad.txt"], root);
    assert_eq!(
        invalid.status.code(),
        Some(129),
        "invalid core.fileMode must fail closed; stderr={}",
        String::from_utf8_lossy(&invalid.stderr)
    );
    assert!(
        String::from_utf8_lossy(&invalid.stderr)
            .contains("bad boolean config value 'notabool' for 'core.filemode'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&invalid.stderr)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // 1. New executable file staged under `-c core.fileMode=false` becomes 100644.
        let exec_new = root.join("exec_new.sh");
        std::fs::write(&exec_new, "#!/bin/sh\necho hi\n").expect("write exec_new.sh");
        std::fs::set_permissions(&exec_new, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_cli_success(
            &run_libra_command(&["-c", "core.fileMode=false", "add", "exec_new.sh"], root),
            "-c core.fileMode=false add exec_new.sh",
        );
        let stage_false = run_libra_command(&["ls-files", "--stage", "exec_new.sh"], root);
        assert_cli_success(&stage_false, "ls-files --stage exec_new.sh");
        assert!(
            String::from_utf8_lossy(&stage_false.stdout).starts_with("100644 "),
            "expected 100644 with -c core.fileMode=false, got: {}",
            String::from_utf8_lossy(&stage_false.stdout)
        );

        // 2. Explicit `--chmod=+x` takes precedence over `-c core.fileMode=false`.
        assert_cli_success(
            &run_libra_command(
                &[
                    "-c",
                    "core.fileMode=false",
                    "add",
                    "--chmod=+x",
                    "exec_new.sh",
                ],
                root,
            ),
            "-c core.fileMode=false add --chmod=+x",
        );
        let stage_chmod = run_libra_command(&["ls-files", "--stage", "exec_new.sh"], root);
        assert_cli_success(&stage_chmod, "ls-files --stage after --chmod=+x");
        assert!(
            String::from_utf8_lossy(&stage_chmod.stdout).starts_with("100755 "),
            "explicit --chmod=+x must override -c core.fileMode=false, got: {}",
            String::from_utf8_lossy(&stage_chmod.stdout)
        );

        // 3. Persisted core.fileMode=false is overridden by `-c core.filemode=true`.
        assert_cli_success(
            &run_libra_command(&["config", "set", "core.fileMode", "false"], root),
            "persist core.fileMode=false",
        );
        let exec_true = root.join("exec_true.sh");
        std::fs::write(&exec_true, "#!/bin/sh\necho two\n").expect("write exec_true.sh");
        std::fs::set_permissions(&exec_true, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 755");
        assert_cli_success(
            &run_libra_command(&["-c", "core.filemode=true", "add", "exec_true.sh"], root),
            "-c core.filemode=true add exec_true.sh",
        );
        let stage_true = run_libra_command(&["ls-files", "--stage", "exec_true.sh"], root);
        assert_cli_success(&stage_true, "ls-files --stage exec_true.sh");
        assert!(
            String::from_utf8_lossy(&stage_true.stdout).starts_with("100755 "),
            "expected 100755 with -c core.filemode=true, got: {}",
            String::from_utf8_lossy(&stage_true.stdout)
        );
        // Persisted setting stays `false`.
        let persisted = run_libra_command(&["config", "--local", "get", "core.fileMode"], root);
        assert_cli_success(&persisted, "check persisted core.fileMode");
        assert_eq!(String::from_utf8_lossy(&persisted.stdout).trim(), "false");
    }
}

/// CSR2-01 AC4 (#551 / `t3705#16` TC-0034): `libra add`, `add --chmod=+x`, and
/// `add --renormalize` enforce active `.libra/info/sparse-checkout` rules for
/// untracked paths outside the sparse definition unless `--sparse` is passed,
/// and `add --sparse --renormalize` preserves absent `skip-worktree` entries.
#[test]
fn csr2_01_t3705_add_sparse_rules_enforcement() {
    let repo = tempdir().expect("tempdir");
    let p = repo.path();
    init_repo_via_cli(p);
    configure_identity_via_cli(p);

    fs::write(p.join("a"), "in-sparse\n").expect("write a");
    fs::write(p.join("c"), "tracked-sparse\n").expect("write c");
    assert_cli_success(&run_libra_command(&["add", "a", "c"], p), "add a c");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], p),
        "commit base",
    );

    // Non-cone sparse checkout including only `a`.
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], p),
        "core.sparseCheckout=true",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckoutCone", "false"], p),
        "core.sparseCheckoutCone=false",
    );
    fs::create_dir_all(p.join(".libra/info")).expect("mkdir .libra/info");
    fs::write(p.join(".libra/info/sparse-checkout"), "a\n").expect("write sparse-checkout");
    assert_cli_success(
        &run_libra_command(&["update-index", "--skip-worktree", "c"], p),
        "mark c skip-worktree",
    );
    fs::remove_file(p.join("c")).expect("prune c");

    // Create untracked file `b` outside the sparse definition.
    fs::write(p.join("b"), "outside\n").expect("write b");

    for argv in [
        &["add", "b"][..],
        &["add", "--chmod=+x", "b"][..],
        &["add", "--renormalize", "c"][..],
    ] {
        let out = run_libra_command(argv, p);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{argv:?} outside sparse definition must exit 1; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("outside of your sparse-checkout definition")
                && stderr.contains("--sparse"),
            "{argv:?} expected sparse diagnostic: {stderr}"
        );
        let staged = run_libra_command(&["ls-files", "b"], p);
        assert!(
            String::from_utf8_lossy(&staged.stdout).trim().is_empty(),
            "{argv:?} must not stage b"
        );
    }

    // With `--sparse`, staging and `--chmod=+x` both succeed.
    assert_cli_success(
        &run_libra_command(&["add", "--sparse", "b"], p),
        "add --sparse b",
    );
    assert_cli_success(
        &run_libra_command(&["add", "--sparse", "--chmod=+x", "b"], p),
        "add --sparse --chmod=+x b",
    );
    let stage_b = run_libra_command(&["ls-files", "--stage", "b"], p);
    assert_cli_success(&stage_b, "ls-files --stage b");
    assert!(
        String::from_utf8_lossy(&stage_b.stdout).starts_with("100755 "),
        "expected executable mode for b: {}",
        String::from_utf8_lossy(&stage_b.stdout)
    );

    // `add --sparse --renormalize .` must NOT remove absent skip-worktree entry `c`.
    assert_cli_success(
        &run_libra_command(&["add", "--sparse", "--renormalize", "."], p),
        "add --sparse --renormalize .",
    );
    assert!(
        super::skip_worktree_set(p, "c"),
        "skip-worktree entry c must survive add --sparse --renormalize"
    );
}

#[test]
fn add_commit_and_lfs_track_work_in_a_long_repo_root() {
    let temp = tempdir().unwrap();
    let mut repo = temp.path().join("long-repo");
    while repo.to_string_lossy().len() < 195 {
        repo.push("windows-long-repository-root");
    }
    fs::create_dir_all(&repo).unwrap();
    assert!(
        repo.to_string_lossy().len() >= 195,
        "test repository root must be at least 195 characters: {}",
        repo.display()
    );

    i1062_ok(&repo, &["init"]);
    i1062_ok(&repo, &["config", "user.name", "Long Path Tester"]);
    i1062_ok(&repo, &["config", "user.email", "long-path@example.test"]);
    i1062_ok(&repo, &["lfs", "track", "*.bin"]);

    fs::create_dir_all(repo.join("nested")).unwrap();
    fs::write(repo.join("nested/file.txt"), "long path payload\n").unwrap();
    i1062_ok(&repo, &["add", ".libra_attributes", "nested/file.txt"]);
    i1062_ok(&repo, &["commit", "--no-verify", "-m", "long path commit"]);

    let status = i1062_ok(&repo, &["status", "--porcelain"]);
    assert!(
        status.is_empty(),
        "long-path repository must be clean after commit: {}",
        String::from_utf8_lossy(&status)
    );
}
