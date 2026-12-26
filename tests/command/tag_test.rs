//! Tests tag creation and listing flows for lightweight and annotated tags.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::collections::HashSet;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use clap::Parser;
#[cfg(feature = "storage-sqlite")]
use libra::internal::{db::get_db_conn_instance, model::reference};
#[cfg(unix)]
use libra::utils::path;
use libra::{
    command::tag::{self, TagArgs},
    internal::{branch::Branch, config::ConfigKv, tag as internal_tag},
    utils::{
        error::StableErrorCode,
        output::OutputConfig,
        test::{ChangeDirGuard, setup_with_new_libra_in},
    },
};
#[cfg(feature = "storage-sqlite")]
use sea_orm::{ActiveModelTrait, Set};
use serde_json::json;
use serial_test::serial;
use tempfile::tempdir;

use super::*;

// Test helpers and utilities for tag tests.
// These helpers work with the internal tag API (`internal::tag`) rather than the CLI
// because some tests need to create tags directly and inspect internal objects.

async fn setup_user_identity() {
    // Configure a predictable user identity for annotated tag creation
    ConfigKv::set("user.name", "Test User", false)
        .await
        .unwrap();
    ConfigKv::set("user.email", "test@example.com", false)
        .await
        .unwrap();
}

#[test]
fn test_tag_json_create_output_keeps_lightweight_message_null() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["--json", "tag", "v1.0"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "tag");
    assert_eq!(json["data"]["action"], "create");
    assert_eq!(json["data"]["name"], "v1.0");
    assert!(json["data"]["hash"].as_str().is_some());
    assert!(
        json["data"]["message"].is_null(),
        "expected lightweight create message to stay null, got: {json}"
    );
}

#[test]
fn test_tag_json_list_keeps_lightweight_message_null() {
    let repo = create_committed_repo_via_cli();

    let create_lightweight = run_libra_command(&["tag", "v1.0"], repo.path());
    assert_cli_success(&create_lightweight, "tag v1.0");

    let create_annotated = run_libra_command(&["tag", "-m", "Release v1.1", "v1.1"], repo.path());
    assert_cli_success(&create_annotated, "tag -m Release v1.1 v1.1");

    let output = run_libra_command(&["--json", "tag", "-l", "-n1"], repo.path());
    assert_cli_success(&output, "tag --json -l -n1");

    let json = parse_json_stdout(&output);
    let tags = json["data"]["tags"]
        .as_array()
        .expect("expected tags array");
    let lightweight = tags
        .iter()
        .find(|entry| entry["name"] == "v1.0")
        .expect("expected lightweight tag entry");
    let annotated = tags
        .iter()
        .find(|entry| entry["name"] == "v1.1")
        .expect("expected annotated tag entry");

    assert!(
        lightweight["message"].is_null(),
        "unexpected lightweight tag: {lightweight}"
    );
    assert_eq!(annotated["message"], "Release v1.1");
}

#[test]
fn test_tag_list_filters_by_glob_pattern() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "v1.0"], repo.path()),
        "tag v1.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v2.0"], repo.path()),
        "tag v2.0",
    );

    let output = run_libra_command(&["--json", "tag", "-l", "v1*"], repo.path());
    assert_cli_success(&output, "tag --json -l v1*");
    let json = parse_json_stdout(&output);
    let names: Vec<String> = json["data"]["tags"]
        .as_array()
        .expect("expected tags array")
        .iter()
        .map(|entry| entry["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        names.iter().any(|candidate| candidate.as_str() == "v1.0"),
        "v1.0 should match the glob 'v1*': {names:?}"
    );
    assert!(
        !names.iter().any(|candidate| candidate.as_str() == "v2.0"),
        "v2.0 should NOT match the glob 'v1*': {names:?}"
    );
}

#[test]
fn test_tag_contains_filter() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    std::fs::write(p.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], p), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], p),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], p), "tag v1");

    std::fs::write(p.join("b.txt"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], p), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], p),
        "commit c2",
    );
    assert_cli_success(&run_libra_command(&["tag", "v2"], p), "tag v2");

    let head = run_libra_command(&["rev-parse", "HEAD"], p);
    let c2 = String::from_utf8_lossy(&head.stdout).trim().to_string();

    // Only v2 (at c2) contains c2; v1 (at c1) does not.
    let out = run_libra_command(&["--json", "tag", "--contains", &c2], p);
    assert_cli_success(&out, "tag --contains c2");
    let json = parse_json_stdout(&out);
    let names: Vec<String> = json["data"]["tags"]
        .as_array()
        .expect("expected tags array")
        .iter()
        .map(|entry| entry["name"].as_str().unwrap_or("").to_string())
        .collect();
    assert!(
        names.iter().any(|candidate| candidate.as_str() == "v2"),
        "v2 should contain c2: {names:?}"
    );
    assert!(
        !names.iter().any(|candidate| candidate.as_str() == "v1"),
        "v1 should NOT contain c2: {names:?}"
    );
}

#[test]
fn test_tag_sign_embeds_pgp_signature() {
    let repo = create_committed_repo_via_cli();

    let out = run_libra_command(&["tag", "-s", "-m", "signed release", "v1.0"], repo.path());
    assert_cli_success(&out, "tag -s -m 'signed release' v1.0");

    // The signed annotated tag object must embed the armored PGP signature
    // after the message.
    let show = run_libra_command(&["cat-file", "-p", "v1.0"], repo.path());
    assert_cli_success(&show, "cat-file -p v1.0");
    let body = String::from_utf8_lossy(&show.stdout);
    assert!(
        body.contains("-----BEGIN PGP SIGNATURE-----"),
        "tag -s should embed a PGP signature block: {body}"
    );
    assert!(
        body.contains("signed release"),
        "tag message should precede the signature: {body}"
    );
}

#[test]
fn test_tag_verify_accepts_own_signature() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "signed release", "v1.0"], repo.path()),
        "tag -s -m signed v1.0",
    );

    let out = run_libra_command(&["tag", "-v", "v1.0"], repo.path());
    assert_cli_success(&out, "tag -v v1.0");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Good signature for tag 'v1.0'"),
        "tag -v should accept the signature it produced: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn test_tag_verify_accepts_imported_key_signature() {
    let repo = create_committed_repo_via_cli();

    // Import a protected secret key. `import-gpg-key` stores the rebuilt
    // unprotected certificate and flips `vault.gpg.source` to `imported`, which
    // is what routes signing/verification through the imported key. A fresh repo
    // already carries a generated active key, so the import must replace it
    // (the replaced public key is archived to `vault.gpg.history`).
    let secret = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/data/fake-gpg/protected-secret.asc"
    );
    let passfile = repo.path().join("gpg-pass.txt");
    std::fs::write(&passfile, "libra-test-fixture-passphrase").unwrap();
    let passfile_s = passfile.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "import-gpg-key",
                "--file",
                secret,
                "--passphrase-file",
                &passfile_s,
                "--replace",
            ],
            repo.path(),
        ),
        "config import-gpg-key --file --replace",
    );
    let source = run_libra_command(&["config", "get", "vault.gpg.source"], repo.path());
    assert_eq!(
        String::from_utf8_lossy(&source.stdout).trim(),
        "imported",
        "import must activate the imported key"
    );

    // `tag -s` dispatches by `source`, so this signature comes from the
    // imported key rather than a generated one.
    assert_cli_success(
        &run_libra_command(
            &["tag", "-s", "-m", "imported release", "v1.0"],
            repo.path(),
        ),
        "tag -s with an imported key",
    );
    let show = run_libra_command(&["cat-file", "-p", "v1.0"], repo.path());
    assert_cli_success(&show, "cat-file -p v1.0");
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("-----BEGIN PGP SIGNATURE-----"),
        "tag -s must embed a PGP signature block"
    );

    // Verification resolves the imported key through the active allowlist.
    let out = run_libra_command(&["tag", "-v", "v1.0"], repo.path());
    assert_cli_success(&out, "tag -v with an imported key");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("Good signature for tag 'v1.0'"),
        "tag -v should accept the imported key's signature: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn test_tag_verify_rejects_unsigned_tag() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "plain annotated", "v1.0"], repo.path()),
        "tag -m plain v1.0",
    );

    // An annotated-but-unsigned tag has no signature to verify.
    let out = run_libra_command(&["tag", "-v", "v1.0"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(1),
        "tag -v on an unsigned tag should fail with exit 1, stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("error: tag 'v1.0' is not signed"),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_tag_create_outputs_concise_confirmation() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["tag", "v1.0"], repo.path());
    assert_cli_success(&output, "tag v1.0");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Created lightweight tag 'v1.0' at "),
        "unexpected stdout: {stdout}"
    );
}

#[test]
fn test_annotated_tag_create_outputs_concise_confirmation() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["tag", "-m", "Release v1.1", "v1.1"], repo.path());
    assert_cli_success(&output, "tag -m Release v1.1 v1.1");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Created annotated tag 'v1.1' at "),
        "unexpected stdout: {stdout}"
    );
}

#[test]
fn test_tag_json_delete_output_includes_deleted_hash() {
    let repo = create_committed_repo_via_cli();

    let create_output = run_libra_command(&["tag", "v1.0"], repo.path());
    assert_cli_success(&create_output, "tag v1.0");

    let output = run_libra_command(&["--json", "tag", "-d", "v1.0"], repo.path());
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "tag");
    assert_eq!(json["data"]["action"], "delete");
    assert_eq!(json["data"]["name"], "v1.0");
    assert!(json["data"]["hash"].as_str().is_some());
    assert_eq!(
        json["data"]["tags"],
        serde_json::json!([{
            "name": "v1.0",
            "hash": json["data"]["hash"],
        }])
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_tag_json_delete_missing_target_emits_null_hash() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    insert_broken_tag_ref("missing-target", None).await;

    let output = run_libra_command(&["--json", "tag", "-d", "missing-target"], repo.path());
    assert_cli_success(&output, "json tag delete should remove ref without target");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "tag");
    assert_eq!(json["data"]["action"], "delete");
    assert_eq!(json["data"]["name"], "missing-target");
    assert!(
        json["data"]["hash"].is_null(),
        "expected null hash for missing target, got: {json}"
    );
    assert!(
        internal_tag::find_tag_ref("missing-target")
            .await
            .expect("lookup missing-target tag ref")
            .is_none(),
        "tag ref should be deleted"
    );
}

#[test]
fn test_tag_missing_name_action_flags_return_usage_errors() {
    let repo = create_committed_repo_via_cli();
    let cases = [
        (vec!["tag", "-f"], "tag name is required for --force"),
        (
            vec!["tag", "-m", "annotated release"],
            "tag name is required when using --message",
        ),
    ];

    for (args, expected_message) in cases {
        let output = run_libra_command(&args, repo.path());
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);

        assert_eq!(output.status.code(), Some(129), "args: {:?}", args);
        assert_eq!(report.error_code, "LBR-CLI-002", "args: {:?}", args);
        assert!(
            stderr.contains(expected_message),
            "expected stderr to contain '{expected_message}', got: {stderr}"
        );
    }
}

#[test]
fn test_tag_missing_name_usage_outranks_repo_not_found_outside_repo() {
    let cwd = tempdir().expect("failed to create non-repo directory");

    let output = run_libra_command(&["tag", "-f"], cwd.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-002");
    assert!(
        stderr.contains("tag name is required for --force"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        !stderr.contains("not a Libra repository"),
        "usage error should outrank repo precondition, got: {stderr}"
    );
}

#[test]
fn test_tag_json_missing_name_action_flags_return_usage_errors() {
    let repo = create_committed_repo_via_cli();
    let cases = [
        (
            vec!["--json", "tag", "-f"],
            "tag name is required for --force",
        ),
        (
            vec!["--json", "tag", "-m", "annotated release"],
            "tag name is required when using --message",
        ),
    ];

    for (args, expected_message) in cases {
        let output = run_libra_command(&args, repo.path());
        let stderr = String::from_utf8_lossy(&output.stderr);
        let report: serde_json::Value =
            serde_json::from_slice(&output.stderr).expect("expected stderr JSON in --json mode");

        assert_eq!(output.status.code(), Some(129), "args: {:?}", args);
        assert!(
            output.stdout.is_empty(),
            "json error should keep stdout empty, args: {:?}, stdout: {}",
            args,
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(report["error_code"], "LBR-CLI-002", "args: {:?}", args);
        assert!(
            stderr.contains(expected_message),
            "expected stderr to contain '{expected_message}', got: {stderr}"
        );
    }
}

#[test]
fn test_tag_quiet_delete_suppresses_stdout() {
    let repo = create_committed_repo_via_cli();

    let create_output = run_libra_command(&["tag", "v1.0"], repo.path());
    assert_cli_success(&create_output, "tag v1.0");

    let delete_output = run_libra_command(&["--quiet", "tag", "-d", "v1.0"], repo.path());
    assert_cli_success(&delete_output, "quiet tag delete");
    assert!(
        delete_output.stdout.is_empty(),
        "quiet delete should keep stdout empty, got: {}",
        String::from_utf8_lossy(&delete_output.stdout)
    );

    let list_output = run_libra_command(&["tag", "-l"], repo.path());
    assert_cli_success(&list_output, "tag -l");
    let stdout = String::from_utf8_lossy(&list_output.stdout);
    assert!(
        !stdout.lines().any(|line| line.trim() == "v1.0"),
        "deleted tag should not be listed, got: {stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_tag_delete_allows_invalid_target_hash() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    insert_broken_tag_ref("broken", Some("not-a-valid-object-id")).await;

    let output = run_libra_command(&["tag", "-d", "broken"], repo.path());
    assert_cli_success(&output, "tag delete should remove broken ref");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Deleted tag 'broken'"),
        "unexpected stdout: {stdout}"
    );
    assert!(
        stdout.contains("(was not-a-v"),
        "delete output should include abbreviated target hash, got: {stdout}"
    );
    assert!(
        internal_tag::find_tag_ref("broken")
            .await
            .expect("lookup broken tag ref")
            .is_none(),
        "broken tag ref should be deleted"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd)]
async fn test_tag_json_delete_allows_invalid_target_hash() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    insert_broken_tag_ref("broken-json", Some("not-a-valid-object-id")).await;

    let output = run_libra_command(&["--json", "tag", "-d", "broken-json"], repo.path());
    assert_cli_success(&output, "json tag delete should remove broken ref");
    assert!(
        output.stderr.is_empty(),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "tag");
    assert_eq!(json["data"]["action"], "delete");
    assert_eq!(json["data"]["name"], "broken-json");
    assert_eq!(json["data"]["hash"], "not-a-valid-object-id");
    assert!(
        internal_tag::find_tag_ref("broken-json")
            .await
            .expect("lookup broken json tag ref")
            .is_none(),
        "broken tag ref should be deleted"
    );
}

/// Return the full ref name for a tag (e.g. "refs/tags/v1.0").
fn ref_name(tag: &str) -> String {
    format!("refs/tags/{tag}")
}

/// List tag names returned by `internal_tag::list()`.
/// `internal_tag::list()` returns bare tag names (without the "refs/tags/" prefix).
async fn list_tag_refs() -> Vec<String> {
    internal_tag::list()
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|t| t.name)
        .collect()
}

/// Find a tag by name.
/// Accepts either a full ref ("refs/tags/<name>") or a bare name ("<name>").
async fn get_tag_by_name(full_ref: &str) -> Option<internal_tag::Tag> {
    // Support both full ref (refs/tags/...) and bare tag name
    let search = full_ref.strip_prefix("refs/tags/").unwrap_or(full_ref);
    internal_tag::list()
        .await
        .ok()?
        .into_iter()
        .find(|t| t.name == search)
}

/// Returns true if a tag with the given bare name exists.
async fn tag_exists(name: &str) -> bool {
    let full = ref_name(name);
    get_tag_by_name(&full).await.is_some()
}

#[cfg(feature = "storage-sqlite")]
async fn insert_broken_tag_ref(name: &str, target: Option<&str>) {
    let db = get_db_conn_instance().await;
    let row = reference::ActiveModel {
        name: Set(Some(ref_name(name))),
        kind: Set(reference::ConfigKind::Tag),
        commit: Set(target.map(str::to_string)),
        remote: Set(None),
        ..Default::default()
    };
    row.insert(&db)
        .await
        .expect("failed to insert broken tag reference");
}

/// Read the object id the tag points to (as a string), if present.
async fn read_tag_oid(name: &str) -> Option<String> {
    let full = ref_name(name);
    let tag = get_tag_by_name(&full).await?;

    match &tag.object {
        internal_tag::TagObject::Commit(c) => Some(c.id.to_string()),
        internal_tag::TagObject::Tag(t) => Some(t.object_hash.to_string()),
        internal_tag::TagObject::Tree(tr) => Some(tr.id.to_string()),
        internal_tag::TagObject::Blob(b) => Some(b.id.to_string()),
    }
}

/// Return a set of bare tag names currently present (no refs/tags/ prefix).
async fn list_tag_names() -> HashSet<String> {
    list_tag_refs().await.into_iter().collect()
}

/// Assert the tag exists; provide helpful failure message.
async fn assert_tag_exists(name: &str) {
    assert!(tag_exists(name).await, "Tag does not exist: {}", name);
}

/// Assert the tag is absent; provide helpful failure message.
async fn assert_tag_absent(name: &str) {
    assert!(!tag_exists(name).await, "Tag still exists: {}", name);
}

#[cfg(unix)]
fn collect_directory_modes(path: &std::path::Path, modes: &mut Vec<(std::path::PathBuf, u32)>) {
    let metadata = std::fs::metadata(path).expect("failed to stat path");
    modes.push((path.to_path_buf(), metadata.permissions().mode()));
    for entry in std::fs::read_dir(path).expect("failed to read directory") {
        let entry = entry.expect("failed to read directory entry");
        let child = entry.path();
        if child.is_dir() {
            collect_directory_modes(&child, modes);
        }
    }
}

#[cfg(unix)]
fn set_directory_mode_recursive(path: &std::path::Path, mode: u32) {
    let mut modes = Vec::new();
    collect_directory_modes(path, &mut modes);
    for (dir, _) in modes {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(mode))
            .expect("failed to update directory permissions");
    }
}

#[cfg(unix)]
fn restore_directory_modes(modes: &[(std::path::PathBuf, u32)]) {
    for (dir, mode) in modes.iter().rev() {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(*mode))
            .expect("failed to restore directory permissions");
    }
}

// --- Shared setup helpers ---

/// Create a new temporary repo, set it as current dir, set up identity, add a file and commit.
/// Returns the TempDir and a ChangeDirGuard so the caller can keep the guard alive for test duration.
async fn setup_repo_with_commit() -> (tempfile::TempDir, ChangeDirGuard) {
    setup_repo_with_commit_with("content", "Initial commit").await
}

/// Same as `setup_repo_with_commit` but allows specifying file content and commit message.
async fn setup_repo_with_commit_with(
    content: &str,
    commit_msg: &str,
) -> (tempfile::TempDir, ChangeDirGuard) {
    let temp = tempdir().unwrap();
    // Switch working dir to the temp repo; keep the tempdir alive by returning it along with the guard.
    let guard = ChangeDirGuard::new(temp.path());
    setup_with_new_libra_in(temp.path()).await;
    setup_user_identity().await;

    std::fs::write("file.txt", content).unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".into()],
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
        message: Some(commit_msg.into()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: true,
        author: None,
        ..Default::default()
    })
    .await;

    (temp, guard)
}

#[test]
fn test_tag_cli_duplicate_tag_returns_conflict_exit_code_without_stdout() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["tag", "v1"], repo.path());
    assert_cli_success(&output, "failed to create initial tag");

    let output = run_libra_command(&["tag", "v1"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stdout.trim().is_empty(), "unexpected stdout: {stdout}");
    assert!(stderr.contains("fatal: tag 'v1' already exists"));
    assert!(stderr.contains("Error-Code: LBR-CONFLICT-002"));
}

fn create_annotated_target(repo: &Path) {
    let output = run_libra_command(&["tag", "-m", "annotated target", "annotated"], repo);
    assert_cli_success(&output, "failed to create annotated target");
    assert!(
        output.stderr.is_empty(),
        "non-tag target emitted unexpected advice: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn create_nested_tag_via_cli(repo: &Path, name: &str) -> Output {
    run_libra_command(&["tag", "-m", "nested message", name, "annotated"], repo)
}

fn nested_tag_advice(name: &str, target: &str, show_disable: bool) -> String {
    let mut advice = format!(
        concat!(
            "hint: You have created a nested tag. The object referred to by your new tag is\n",
            "hint: already a tag. If you meant to tag the object that it points to, use:\n",
            "hint:\n",
            "hint: \tgit tag -f {} {}^{{}}\n"
        ),
        name, target
    );
    if show_disable {
        advice.push_str(
            "hint: Disable this message with \"git config set advice.nestedTag false\"\n",
        );
    }
    advice
}

#[test]
fn tag_nested_advice_default_matches_git() {
    let repo = create_committed_repo_via_cli();
    create_annotated_target(repo.path());

    let output = create_nested_tag_via_cli(repo.path(), "nested");
    assert_cli_success(&output, "failed to create default nested tag");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("Created annotated tag 'nested' at ") && stdout.ends_with('\n'),
        "existing success confirmation changed: {stdout}"
    );
    assert_eq!(stdout.lines().count(), 1, "unexpected stdout: {stdout}");
    let expected = nested_tag_advice("nested", "annotated", true);
    assert_eq!(output.stderr.as_slice(), expected.as_bytes());
}

#[test]
fn tag_nested_advice_persistent_true_and_false() {
    let repo = create_committed_repo_via_cli();
    create_annotated_target(repo.path());

    let configured = run_libra_command(&["config", "set", "advice.nestedTag", "true"], repo.path());
    assert_cli_success(&configured, "failed to enable nested-tag advice");
    let enabled = create_nested_tag_via_cli(repo.path(), "persistent_true");
    assert_cli_success(&enabled, "failed to create persistent-true nested tag");
    let expected = nested_tag_advice("persistent_true", "annotated", false);
    assert_eq!(enabled.stderr.as_slice(), expected.as_bytes());

    let configured =
        run_libra_command(&["config", "set", "advice.nestedTag", "false"], repo.path());
    assert_cli_success(&configured, "failed to disable nested-tag advice");
    let disabled = create_nested_tag_via_cli(repo.path(), "persistent_false");
    assert_cli_success(&disabled, "failed to create persistent-false nested tag");
    assert!(
        disabled.stderr.is_empty(),
        "persistent false emitted advice: {}",
        String::from_utf8_lossy(&disabled.stderr)
    );
}

#[test]
fn tag_nested_advice_cli_config_and_precedence() {
    let repo = create_committed_repo_via_cli();
    create_annotated_target(repo.path());

    let cli_true = run_libra_command(
        &[
            "-c",
            "advice.nestedTag=true",
            "tag",
            "-m",
            "nested message",
            "cli_true",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&cli_true, "failed to create CLI-true nested tag");
    let expected = nested_tag_advice("cli_true", "annotated", false);
    assert_eq!(cli_true.stderr.as_slice(), expected.as_bytes());

    let cli_false = run_libra_command(
        &[
            "-c",
            "advice.nestedTag=false",
            "tag",
            "-m",
            "nested message",
            "cli_false",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&cli_false, "failed to create CLI-false nested tag");
    assert!(cli_false.stderr.is_empty(), "CLI false emitted advice");

    let configured =
        run_libra_command(&["config", "set", "advice.nestedTag", "false"], repo.path());
    assert_cli_success(&configured, "failed to persist nested-tag false");
    let override_true = run_libra_command(
        &[
            "-c",
            "advice.nestedTag=true",
            "tag",
            "-m",
            "nested message",
            "override_true",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&override_true, "failed to override persistent false");
    let expected = nested_tag_advice("override_true", "annotated", false);
    assert_eq!(override_true.stderr.as_slice(), expected.as_bytes());

    let configured = run_libra_command(&["config", "set", "advice.nestedTag", "true"], repo.path());
    assert_cli_success(&configured, "failed to persist nested-tag true");
    let override_false = run_libra_command(
        &[
            "-c",
            "advice.nestedTag=false",
            "tag",
            "-m",
            "nested message",
            "override_false",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&override_false, "failed to override persistent true");
    assert!(
        override_false.stderr.is_empty(),
        "CLI false did not override persistent true: {}",
        String::from_utf8_lossy(&override_false.stderr)
    );
}

#[test]
fn tag_nested_advice_silent_targets_json_quiet_and_failure() {
    let repo = create_committed_repo_via_cli();

    let non_tag = run_libra_command(
        &["tag", "-m", "non-tag target", "non_tag", "HEAD"],
        repo.path(),
    );
    assert_cli_success(&non_tag, "failed to create non-tag-target tag");
    assert!(non_tag.stderr.is_empty(), "non-tag target emitted advice");

    create_annotated_target(repo.path());

    let peeled = run_libra_command(
        &["tag", "-m", "peeled target", "peeled", "annotated^{}"],
        repo.path(),
    );
    assert_cli_success(&peeled, "failed to create peeled-target tag");
    assert!(peeled.stderr.is_empty(), "peeled target emitted advice");

    let lightweight = run_libra_command(&["tag", "lightweight", "annotated"], repo.path());
    assert_cli_success(&lightweight, "failed to create lightweight nested tag");
    assert!(
        lightweight.stderr.is_empty(),
        "lightweight nested tag emitted advice"
    );

    let json = run_libra_command(
        &[
            "--json",
            "tag",
            "-m",
            "nested message",
            "json_nested",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&json, "failed to create JSON nested tag");
    assert!(json.stderr.is_empty(), "JSON mode emitted advice");
    let json = parse_json_stdout(&json);
    assert_eq!(json["data"]["action"], "create");
    assert!(
        json["data"].get("nested_target").is_none(),
        "internal nested state leaked into JSON: {json}"
    );

    let quiet = run_libra_command(
        &[
            "--quiet",
            "tag",
            "-m",
            "nested message",
            "quiet_nested",
            "annotated",
        ],
        repo.path(),
    );
    assert_cli_success(&quiet, "failed to create quiet nested tag");
    assert!(quiet.stdout.is_empty(), "quiet mode emitted stdout");
    assert!(quiet.stderr.is_empty(), "quiet mode emitted advice");

    let created = create_nested_tag_via_cli(repo.path(), "duplicate");
    assert_cli_success(&created, "failed to create initial duplicate tag");
    let duplicate = create_nested_tag_via_cli(repo.path(), "duplicate");
    assert_eq!(duplicate.status.code(), Some(128));
    assert!(
        duplicate.stdout.is_empty(),
        "failed creation emitted stdout"
    );
    let stderr = String::from_utf8_lossy(&duplicate.stderr);
    assert!(stderr.contains("fatal: tag 'duplicate' already exists"));
    assert!(stderr.contains("Error-Code: LBR-CONFLICT-002"));
    assert!(
        !stderr.contains("hint: You have created a nested tag.")
            && !stderr.contains("hint: \tgit tag -f duplicate annotated^{}")
            && !stderr.contains("hint: Disable this message with"),
        "failed creation emitted success advice: {stderr}"
    );
}

#[test]
fn test_tag_cli_unborn_head_returns_repo_state_error() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["tag", "v1"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stdout.trim().is_empty(), "unexpected stdout: {stdout}");
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert_eq!(report.category, "repo");
    assert!(
        stderr.contains("fatal: Cannot create tag: HEAD does not point to a commit"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint == "create a commit first before tagging HEAD."),
        "expected repo-state hint, got: {:?}",
        report.hints
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_tag_cli_corrupt_head_storage_returns_repo_corrupt() {
    let repo = create_committed_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    Branch::update_branch("main", "not-a-valid-hash", None)
        .await
        .unwrap();

    let output = run_libra_command(&["tag", "v1"], repo.path());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert!(stdout.trim().is_empty(), "unexpected stdout: {stdout}");
    assert_eq!(report.error_code, "LBR-REPO-002");
    assert_eq!(report.category, "repo");
    assert!(
        stderr.contains("failed to resolve HEAD commit"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        stderr.contains("stored branch reference 'main' is corrupt"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn test_tag_json_unborn_head_returns_repo_state_error() {
    let repo = tempdir().expect("failed to create repository root");
    init_repo_via_cli(repo.path());

    let output = run_libra_command(&["--json", "tag", "v1"], repo.path());
    let report: serde_json::Value =
        serde_json::from_slice(&output.stderr).expect("expected stderr JSON in --json mode");

    assert_eq!(output.status.code(), Some(128));
    assert!(
        output.stdout.is_empty(),
        "json error should keep stdout empty, got: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert_eq!(report["error_code"], "LBR-REPO-003");
    assert_eq!(report["category"], "repo");
    assert_eq!(
        report["message"],
        "Cannot create tag: HEAD does not point to a commit"
    );
}

// Test cases

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_basic_tag_creation() {
    // Create an isolated temporary repository and ensure a commit exists.
    let (_temp, _guard) = setup_repo_with_commit().await;

    // Create a lightweight tag that points to HEAD commit.
    internal_tag::create("v1.0.0", None, false, false)
        .await
        .unwrap();

    // Verify tag presence and that we can read the pointed object id.
    assert_tag_exists("v1.0.0").await;
    assert!(
        read_tag_oid("v1.0.0").await.is_some(),
        "Should be able to read tag OID"
    );
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_tag_with_message() {
    // Create a tag with an annotation message (annotated tag) and verify presence.
    let (_temp, _guard) = setup_repo_with_commit_with("content", "Commit with message").await;

    // Annotated tag creation (includes tagger and message fields internally).
    internal_tag::create("v1.0.1", Some("Release v1.0.1".into()), false, false)
        .await
        .unwrap();

    assert_tag_exists("v1.0.1").await;
    assert!(read_tag_oid("v1.0.1").await.is_some());

    // Verify the annotated tag object contains the expected message.
    let result = internal_tag::find_tag_and_commit("v1.0.1").await;
    assert!(
        result.is_ok(),
        "find_tag_and_commit failed: {:?}",
        result.err()
    );
    let opt = result.unwrap();
    let (object, _commit) = opt.expect("Annotated tag not found");
    if let internal_tag::TagObject::Tag(tag_object) = object {
        assert_eq!(tag_object.message, "Release v1.0.1");
    } else {
        panic!("Expected annotated Tag object");
    }
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_force_tag() {
    // Verify that forcing a tag replaces the ref target.
    let (_temp, _guard) = setup_repo_with_commit_with("v1", "First").await;

    internal_tag::create("v1.0", Some("Initial".into()), false, false)
        .await
        .unwrap();
    assert_tag_exists("v1.0").await;
    let before = read_tag_oid("v1.0").await;

    // Make second commit with updated content
    std::fs::write("file.txt", "v2").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".into()],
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
        message: Some("Second".into()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: true,
        author: None,
        ..Default::default()
    })
    .await;

    // Use CLI path for force update to exercise both CLI and internal logic.
    tag::execute(TagArgs {
        args: vec!["v1.0".into()],
        file: None,
        edit: false,
        annotate: false,
        list: 0,
        delete: false,
        message: Some("Updated".into()),
        force: true,
        n_lines: None,
        ignore_case: false,
        points_at: Vec::new(),
        contains: None,
        no_contains: None,
        merged: None,
        no_merged: None,
        sort: Vec::new(),
        no_sort: false,
        column: None,
        sign: false,
        local_user: None,
        no_sign: false,
        no_column: false,
        verify: false,
        trailer: Vec::new(),
        format: None,
        omit_empty: false,
        create_reflog: false,
        no_create_reflog: false,
    })
    .await;
    let after = read_tag_oid("v1.0").await;
    assert!(
        before.is_some() && after.is_some() && before != after,
        "force update should change OID (before: {:?}, after: {:?})",
        before,
        after
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_force_tag_store_failure_preserves_existing_ref() {
    if skip_permission_denied_test_if_root("test_force_tag_store_failure_preserves_existing_ref") {
        return;
    }

    let (_temp, _guard) = setup_repo_with_commit_with("content", "Base").await;

    internal_tag::create("v1.0", Some("Initial".into()), false, false)
        .await
        .unwrap();
    let (before_object, _) = internal_tag::find_tag_and_commit("v1.0")
        .await
        .unwrap()
        .expect("tag should exist before failed force update");
    let before_message = match before_object {
        internal_tag::TagObject::Tag(tag_object) => tag_object.message,
        other => panic!("expected annotated tag before update, got {other:?}"),
    };

    let objects_dir = path::objects();
    let mut original_modes = Vec::new();
    collect_directory_modes(&objects_dir, &mut original_modes);
    set_directory_mode_recursive(&objects_dir, 0o555);

    let result = internal_tag::create("v1.0", Some("Updated".into()), true, false).await;

    restore_directory_modes(&original_modes);

    assert!(
        matches!(result, Err(internal_tag::CreateTagError::StoreObject(_))),
        "expected store failure, got: {result:?}"
    );

    let (after_object, _) = internal_tag::find_tag_and_commit("v1.0")
        .await
        .unwrap()
        .expect("original tag should remain after failed force update");
    match after_object {
        internal_tag::TagObject::Tag(tag_object) => {
            assert_eq!(tag_object.message, before_message);
        }
        other => panic!("expected annotated tag after failed update, got {other:?}"),
    }
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_internal_create_returns_metadata_for_annotated_tag() {
    let (_temp, _guard) = setup_repo_with_commit_with("content", "Base").await;

    let created = internal_tag::create("v1.0", Some("Release v1.0".into()), false, false)
        .await
        .unwrap();

    assert_eq!(created.name, "v1.0");
    assert!(created.annotated);
    assert_eq!(created.message.as_deref(), Some("Release v1.0"));

    let tag = get_tag_by_name("v1.0")
        .await
        .expect("created tag should exist");
    let stored_hash = match tag.object {
        internal_tag::TagObject::Tag(tag_object) => tag_object.id.to_string(),
        other => panic!("expected annotated tag object, got {other:?}"),
    };
    assert_eq!(created.target.to_string(), stored_hash);
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_list_tags() {
    // Verify listing returns created tag names.
    let (_temp, _guard) = setup_repo_with_commit_with("content", "Base").await;

    internal_tag::create("v1.0.0", None, false, false)
        .await
        .unwrap();
    internal_tag::create("v2.0.0", None, false, false)
        .await
        .unwrap();

    let names = list_tag_names().await;
    assert!(names.contains("v1.0.0"));
    assert!(names.contains("v2.0.0"));
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_delete_tag() {
    // Verify delete removes the tag ref.
    let (_temp, _guard) = setup_repo_with_commit_with("content", "Delete base").await;

    internal_tag::create("to-delete", None, false, false)
        .await
        .unwrap();
    assert_tag_exists("to-delete").await;

    tag::execute(TagArgs {
        args: vec!["to-delete".into()],
        file: None,
        edit: false,
        annotate: false,
        list: 0,
        delete: true,
        message: None,
        force: false,
        n_lines: None,
        ignore_case: false,
        points_at: Vec::new(),
        contains: None,
        no_contains: None,
        merged: None,
        no_merged: None,
        sort: Vec::new(),
        no_sort: false,
        column: None,
        sign: false,
        local_user: None,
        no_sign: false,
        no_column: false,
        verify: false,
        trailer: Vec::new(),
        format: None,
        omit_empty: false,
        create_reflog: false,
        no_create_reflog: false,
    })
    .await;
    assert_tag_absent("to-delete").await;
}

#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_annotation_lines_tag() {
    let (_temp, _guard) = setup_repo_with_commit_with("lightweight-tag", "First").await;

    // lightweight tag creation
    internal_tag::create("v1.0.0", None, false, false)
        .await
        .unwrap();

    // Make second commit with updated content
    std::fs::write("file.txt", "annotation-tag").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".into()],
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
        message: Some("Second".into()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: true,
        author: None,
        ..Default::default()
    })
    .await;

    // Make second tag with single line annotation
    tag::execute(TagArgs {
        args: vec!["v1.0.1".into()],
        file: None,
        edit: false,
        annotate: false,
        list: 0,
        delete: false,
        message: Some("Single line annotation message".into()),
        force: false,
        n_lines: None,
        ignore_case: false,
        points_at: Vec::new(),
        contains: None,
        no_contains: None,
        merged: None,
        no_merged: None,
        sort: Vec::new(),
        no_sort: false,
        column: None,
        sign: false,
        local_user: None,
        no_sign: false,
        no_column: false,
        verify: false,
        trailer: Vec::new(),
        format: None,
        omit_empty: false,
        create_reflog: false,
        no_create_reflog: false,
    })
    .await;

    std::fs::write("file.txt", "annotation-multi-line-tag").unwrap();
    add::execute(AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: vec!["file.txt".into()],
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
        message: Some("Third".into()),
        file: None,
        allow_empty: false,
        conventional: false,
        no_edit: false,
        amend: false,
        signoff: false,
        disable_pre: false,
        all: false,
        no_verify: true,
        author: None,
        ..Default::default()
    })
    .await;

    // Make third tag with multi line annotation
    tag::execute(TagArgs {
        args: vec!["v1.0.3".into()],
        file: None,
        edit: false,
        annotate: false,
        list: 0,
        delete: false,
        message: Some("multi\nline\nannotation\ntag".into()),
        force: false,
        n_lines: None,
        ignore_case: false,
        points_at: Vec::new(),
        contains: None,
        no_contains: None,
        merged: None,
        no_merged: None,
        sort: Vec::new(),
        no_sort: false,
        column: None,
        sign: false,
        local_user: None,
        no_sign: false,
        no_column: false,
        verify: false,
        trailer: Vec::new(),
        format: None,
        omit_empty: false,
        create_reflog: false,
        no_create_reflog: false,
    })
    .await;

    let output1 = tag::render_tags(4).await.unwrap();

    // Split the output into lines
    let output_lines1: Vec<&str> = output1
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();

    // v1.0.0 (lightweight tag)
    assert!(output_lines1.contains(&"v1.0.0          First"));

    // v1.0.1 (single line tag)
    assert!(output_lines1.contains(&"v1.0.1          Single line annotation message"));

    // v1.0.3 (multi line tag)
    assert!(output_lines1.contains(&"v1.0.3          multi"));
    assert!(output_lines1.contains(&"line"));
    assert!(output_lines1.contains(&"annotation"));
    assert!(output_lines1.contains(&"tag"));

    let output2 = tag::render_tags(2).await.unwrap();

    // Split the output into lines
    let output_lines2: Vec<&str> = output2
        .lines()
        .map(|line| line.trim())
        .filter(|line| !line.is_empty())
        .collect();

    // v1.0.0 (lightweight tag)
    assert!(output_lines2.contains(&"v1.0.0          First"));

    // v1.0.1 (single line tag)
    assert!(output_lines2.contains(&"v1.0.1          Single line annotation message"));

    // v1.0.3 (multi line tag)
    assert!(output_lines2.contains(&"v1.0.3          multi"));
    assert!(output_lines2.contains(&"line"));
    assert!(!output_lines2.contains(&"annotation"));
    assert!(!output_lines2.contains(&"tag"));
}

/// `libra rev-parse <rev>` → trimmed OID string (panics on failure).
fn tag_rev_parse(repo: &std::path::Path, rev: &str) -> String {
    let out = run_libra_command(&["rev-parse", rev], repo);
    assert_cli_success(&out, "rev-parse");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Collect the `name` field of every tag in a `--json tag` list envelope.
fn tag_list_names(output: &std::process::Output) -> HashSet<String> {
    let json = parse_json_stdout(output);
    json["data"]["tags"]
        .as_array()
        .expect("expected tags array")
        .iter()
        .map(|entry| {
            entry["name"]
                .as_str()
                .expect("tag entry missing name")
                .to_string()
        })
        .collect()
}

/// `--points-at <object>` peels each tag to its commit and keeps only those
/// resolving to the requested object. A lightweight tag points straight at a
/// commit; an annotated tag peels through its tag object to the same commit,
/// so both surface when the second commit is requested.
#[test]
fn test_tag_points_at_filters_to_matching_commit() {
    let repo = create_committed_repo_via_cli();

    // The base commit already exists; tag it lightweight.
    let base = tag_rev_parse(repo.path(), "HEAD");
    assert_cli_success(
        &run_libra_command(&["tag", "v-base"], repo.path()),
        "tag v-base",
    );

    // Add a second commit; tag it both lightweight and annotated.
    std::fs::write(repo.path().join("second.txt"), "second\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], repo.path()),
        "add second",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "commit second",
    );
    let second = tag_rev_parse(repo.path(), "HEAD");
    assert_cli_success(
        &run_libra_command(&["tag", "v-second"], repo.path()),
        "tag v-second",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "annotated second", "a-second"], repo.path()),
        "tag a-second",
    );

    // --points-at <base>: only the lightweight tag on the base commit.
    let out = run_libra_command(&["--json", "tag", "--points-at", &base], repo.path());
    assert_cli_success(&out, "tag --points-at base");
    assert_eq!(tag_list_names(&out), HashSet::from(["v-base".to_string()]));

    // --points-at <second>: lightweight v-second AND annotated a-second
    // (the annotated tag peels through its tag object to the second commit).
    let out = run_libra_command(&["--json", "tag", "--points-at", &second], repo.path());
    assert_cli_success(&out, "tag --points-at second");
    assert_eq!(
        tag_list_names(&out),
        HashSet::from(["v-second".to_string(), "a-second".to_string()]),
    );
}

/// An unresolvable `--points-at` revision fails with a `malformed object name`
/// message (matching Git's `git tag --points-at`) rather than a raw resolver error.
#[test]
fn test_tag_points_at_invalid_object_errors() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["tag", "--points-at", "definitely-not-a-ref"], repo.path());
    assert!(
        !out.status.success(),
        "expected failure for invalid --points-at object",
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("malformed object name 'definitely-not-a-ref'"),
        "expected 'malformed object name' in stderr, got: {stderr}",
    );
}

#[test]
fn test_tag_sort_by_refname() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["tag", "v3.0"], repo.path()),
        "tag v3.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v1.0"], repo.path()),
        "tag v1.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v2.0"], repo.path()),
        "tag v2.0",
    );

    let out = run_libra_command(&["tag", "--sort=refname"], repo.path());
    assert_cli_success(&out, "tag --sort=refname");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = stdout.lines().collect();
    assert_eq!(names, vec!["v1.0", "v2.0", "v3.0"]);

    let out = run_libra_command(&["tag", "--sort=-refname"], repo.path());
    assert_cli_success(&out, "tag --sort=-refname");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let names: Vec<&str> = stdout.lines().collect();
    assert_eq!(names, vec!["v3.0", "v2.0", "v1.0"]);
}

#[test]
fn test_tag_sort_invalid_key_errors() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["tag", "--sort=bogus"], repo.path());
    assert!(
        !out.status.success(),
        "expected failure for invalid sort key"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unsupported tag sort key"),
        "expected sort key error in stderr, got: {stderr}",
    );
}

#[test]
fn test_tag_merged_filters_reachable_tags() {
    let repo = create_committed_repo_via_cli();

    // Tag the current HEAD
    assert_cli_success(
        &run_libra_command(&["tag", "v-base"], repo.path()),
        "tag v-base",
    );

    // Make a second commit and tag it
    std::fs::write(repo.path().join("new.txt"), "new\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "new.txt"], repo.path()),
        "add new.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path()),
        "commit second",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "v-second"], repo.path()),
        "tag v-second",
    );

    // --merged HEAD: both tags should be reachable from HEAD
    let out = run_libra_command(&["tag", "--merged", "HEAD"], repo.path());
    assert_cli_success(&out, "tag --merged HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("v-base"),
        "v-base should be merged: {stdout}"
    );
    assert!(
        stdout.contains("v-second"),
        "v-second should be merged: {stdout}"
    );

    // --no-merged HEAD: no tags should be unreachable from HEAD
    let out = run_libra_command(&["tag", "--no-merged", "HEAD"], repo.path());
    assert_cli_success(&out, "tag --no-merged HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("v-base"),
        "v-base should not be in no-merged: {stdout}"
    );
    assert!(
        !stdout.contains("v-second"),
        "v-second should not be in no-merged: {stdout}"
    );
}

#[test]
fn test_tag_dash_f_reads_message_from_file_and_stdin() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `-F <file>` creates an annotated tag carrying the file's content.
    std::fs::write(p.join("tagmsg.txt"), "annotated from file\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["tag", "-F", "tagmsg.txt", "v-file"], p),
        "tag -F file",
    );
    let shown = run_libra_command(&["cat-file", "-p", "v-file"], p);
    assert_cli_success(&shown, "cat-file -p v-file");
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("annotated from file"),
        "annotated message from file: {}",
        String::from_utf8_lossy(&shown.stdout)
    );

    // Windows UTF-8 BOM + CRLF message files are normalized before object storage.
    std::fs::write(
        p.join("tagbom.txt"),
        b"\xEF\xBB\xBFline one\r\nline two\r\n",
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["tag", "-F", "tagbom.txt", "v-bom"], p),
        "tag -F BOM/CRLF file",
    );
    let shown_bom = run_libra_command(&["cat-file", "-p", "v-bom"], p);
    assert_cli_success(&shown_bom, "cat-file -p v-bom");
    let shown_bom_text = String::from_utf8_lossy(&shown_bom.stdout);
    assert!(
        !shown_bom_text.contains('\u{feff}') && !shown_bom_text.contains('\r'),
        "BOM/CRLF must be normalized in tag object: {shown_bom_text:?}"
    );
    assert!(
        shown_bom_text.contains("line one\nline two"),
        "normalized tag message missing: {shown_bom_text:?}"
    );

    // `-F -` reads the message from standard input.
    let out = run_libra_command_with_stdin(&["tag", "-F", "-", "v-stdin"], p, "from stdin\n");
    assert_cli_success(&out, "tag -F -");
    let shown2 = run_libra_command(&["cat-file", "-p", "v-stdin"], p);
    assert_cli_success(&shown2, "cat-file -p v-stdin");
    assert!(
        String::from_utf8_lossy(&shown2.stdout).contains("from stdin"),
        "annotated message from stdin: {}",
        String::from_utf8_lossy(&shown2.stdout)
    );

    // `-F` conflicts with `-m`.
    let both = run_libra_command(&["tag", "-F", "tagmsg.txt", "-m", "x", "v-both"], p);
    assert!(!both.status.success(), "-F conflicts with -m");
}

#[test]
fn test_tag_dash_f_read_error_and_create_only_validation() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // A missing `-F` file fails with the stable read-error code and creates no tag.
    let out = run_libra_command(&["--json", "tag", "-F", "nope.txt", "v-missing"], p);
    assert!(!out.status.success(), "missing -F file should fail");
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        combined.contains("LBR-IO-001"),
        "stable read-error code expected: {combined}"
    );
    let tags = run_libra_command(&["tag", "-l"], p);
    assert!(
        !String::from_utf8_lossy(&tags.stdout).contains("v-missing"),
        "no tag should be created on a read error"
    );

    // `-m`/`-F` are create-only: rejected when combined with delete/list modes.
    std::fs::write(p.join("m.txt"), "x\n").unwrap();
    for combo in [
        vec!["tag", "-d", "-F", "m.txt", "v1"],
        vec!["tag", "-l", "-F", "m.txt", "v1"],
        vec!["tag", "-d", "-m", "x", "v1"],
    ] {
        let r = run_libra_command(&combo, p);
        assert!(
            !r.status.success(),
            "{combo:?} should be a create-only usage error"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_tag_create_only_validation_blocks_programmatic_entry() {
    // The cli.rs preflight is not the only guard: the programmatic
    // `execute_safe` entry must also reject a message source combined with a
    // non-create mode. Run OUTSIDE a repository so the error TYPE pins the
    // regression: the create-only validation fires before `require_repo`, so a
    // working guard returns the usage error (CliInvalidArguments). Without it,
    // delete-mode would reach `require_repo` and return repo-not-found instead.
    let temp = tempdir().unwrap();
    let _guard = ChangeDirGuard::new(temp.path()); // bare dir, no `.libra`

    let args = TagArgs::try_parse_from(["tag", "-d", "-F", "msg.txt", "v-keep"])
        .expect("clap should parse -d -F (the conflict is semantic, not clap-level)");
    let err = tag::execute_safe(args, &OutputConfig::default())
        .await
        .expect_err("delete + --file must be rejected before any repo/delete work");
    assert_eq!(
        err.stable_code(),
        StableErrorCode::CliInvalidArguments,
        "expected the create-only usage error, not repo-not-found: {}",
        err.message()
    );

    let args_msg = TagArgs::try_parse_from(["tag", "-d", "-m", "x", "v-keep"]).expect("clap parse");
    let err_msg = tag::execute_safe(args_msg, &OutputConfig::default())
        .await
        .expect_err("delete + --message must also be rejected");
    assert_eq!(
        err_msg.stable_code(),
        StableErrorCode::CliInvalidArguments,
        "expected the create-only usage error for -m too: {}",
        err_msg.message()
    );
}

#[test]
fn tag_column_lays_out_in_column_major_order() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    for t in ["v1", "v2", "v3", "v4"] {
        assert_cli_success(&run_libra_command(&["tag", t], p), t);
    }

    // COLUMNS=10, col_width = 2 + 2 = 4. The most columns whose total is strictly
    // < 10 is 2 (2*4 = 8 < 10; 3*4 = 12 too wide). rows = ceil(4/2) = 2.
    // Column-major (fill down then across), matching `git tag --column`:
    //   v1  v3
    //   v2  v4
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(p)
        .env("COLUMNS", "10")
        .args(["tag", "--column=always"])
        .output()
        .expect("run tag --column=always");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec!["v1  v3", "v2  v4"],
        "column-major layout: {stdout:?}"
    );

    // `--column=row` fills left-to-right instead (same 2x2 grid):
    //   v1  v2
    //   v3  v4
    let row = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(p)
        .env("COLUMNS", "10")
        .args(["tag", "--column=always,row"])
        .output()
        .expect("run tag --column=always,row");
    let row_out = String::from_utf8_lossy(&row.stdout);
    assert_eq!(
        row_out.lines().collect::<Vec<_>>(),
        vec!["v1  v2", "v3  v4"],
        "row-major layout: {row_out:?}"
    );

    // `never` falls back to one tag per line.
    let never = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(p)
        .env("COLUMNS", "8")
        .args(["tag", "--column=never"])
        .output()
        .expect("run tag --column=never");
    let never_out = String::from_utf8_lossy(&never.stdout);
    let never_lines: Vec<&str> = never_out.lines().collect();
    assert_eq!(
        never_lines,
        vec!["v1", "v2", "v3", "v4"],
        "never = one per line"
    );

    // An unknown mode is a usage error.
    let bogus = run_libra_command(&["tag", "--column=bogus"], p);
    assert!(!bogus.status.success(), "unknown --column mode must error");

    // The mode is validated up front, so it also errors under --json, where the
    // human column renderer is skipped entirely.
    let bogus_json = run_libra_command(&["--json", "tag", "--column=bogus"], p);
    assert!(
        !bogus_json.status.success(),
        "unknown --column mode must error even with --json (upfront validation)"
    );

    // `-m` (create) combined with `-l` (list mode) is a usage error; after TG-05,
    // `--column=always` alone does not imply list mode.
    let create_conflict =
        run_libra_command(&["tag", "-m", "msg", "-l", "--column=always", "vX"], p);
    assert!(
        !create_conflict.status.success(),
        "-m with -l --column must be a usage error"
    );

    // --column cannot be combined with -n.
    let conflict = run_libra_command(&["tag", "--column", "-n", "1"], p);
    assert!(!conflict.status.success(), "--column conflicts with -n");
}

#[test]
fn tag_no_sign_countermands_sign() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // `--no-sign` alone creates an unsigned tag (the default).
    let out = run_libra_command(&["tag", "--no-sign", "v-nosign"], p);
    assert_cli_success(&out, "tag --no-sign v-nosign");

    // `-s --no-sign` (last wins) countermands `-s`: an UNSIGNED annotated tag is
    // created, so there is no vault-signing attempt/error.
    let out2 = run_libra_command(&["tag", "-s", "--no-sign", "-m", "msg", "v-override"], p);
    assert_cli_success(&out2, "tag -s --no-sign -m msg v-override");

    let tags = run_libra_command(&["tag"], p);
    let listed = String::from_utf8_lossy(&tags.stdout);
    assert!(
        listed.contains("v-nosign") && listed.contains("v-override"),
        "both tags created: {listed}"
    );
}

#[test]
fn tag_no_column_countermands_column() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    run_libra_command(&["tag", "v1aaaa"], p);
    run_libra_command(&["tag", "v2bbbb"], p);

    // `--no-column` alone lists one tag per line (the default).
    let plain = run_libra_command(&["tag", "--no-column"], p);
    assert_cli_success(&plain, "tag --no-column");
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain_out.contains("v1aaaa\n"), "one per line: {plain_out}");

    // `--column=always --no-column` (last wins) countermands `--column`, so the
    // listing is one-per-line, NOT columnar (no two names share a line).
    let out = run_libra_command(&["tag", "--column=always", "--no-column"], p);
    assert_cli_success(&out, "tag --column=always --no-column");
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        !listed
            .lines()
            .any(|l| l.contains("v1aaaa") && l.contains("v2bbbb")),
        "--no-column countermands --column (one per line): {listed}"
    );
}

/// End-to-end `tag -e`/`--edit`: a scripted editor composes an annotated-tag
/// message (comments stripped); with `-m` the editor is pre-filled and a no-op
/// editor keeps that seed; a comment-only buffer aborts with "no tag message".
#[cfg(unix)]
#[test]
fn tag_edit_composes_seeds_and_aborts_via_editor() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Write a scripted editor that overwrites the buffer ($1) with `body`.
    let overwrite_editor = |name: &str, body: &str| -> String {
        let path = p.join(name);
        std::fs::write(&path, format!("#!/bin/sh\nprintf '%s' '{body}' > \"$1\"\n")).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path.to_string_lossy().into_owned()
    };

    // 1) `-e` alone composes an annotated tag from the editor; comments stripped.
    let compose = overwrite_editor("compose.sh", "composed via editor\n# ignored comment\n");
    let out = run_libra_command_with_stdin_and_env(
        &["tag", "-e", "v-edit"],
        p,
        "",
        &[("GIT_EDITOR", compose.as_str())],
    );
    assert_cli_success(&out, "tag -e compose");
    let listed = run_libra_command(&["tag", "-n1", "v-edit"], p);
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("composed via editor"),
        "annotated message composed in editor: {}",
        String::from_utf8_lossy(&listed.stdout)
    );

    // 2) `-e -m "seed"` pre-fills the editor; a no-op editor keeps the seed.
    let noop_path = p.join("noop.sh");
    std::fs::write(&noop_path, "#!/bin/sh\nexit 0\n").unwrap();
    let mut perms = std::fs::metadata(&noop_path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&noop_path, perms).unwrap();
    let out = run_libra_command_with_stdin_and_env(
        &["tag", "-e", "-m", "seeded body", "v-seed"],
        p,
        "",
        &[("GIT_EDITOR", noop_path.to_string_lossy().as_ref())],
    );
    assert_cli_success(&out, "tag -e -m seed");
    let listed = run_libra_command(&["tag", "-n1", "v-seed"], p);
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("seeded body"),
        "the -m seed survives an unedited editor buffer: {}",
        String::from_utf8_lossy(&listed.stdout)
    );

    // 3) A comment-only buffer cleans to empty and aborts (exit 128).
    let empty = overwrite_editor("empty.sh", "# only a comment\n");
    let out = run_libra_command_with_stdin_and_env(
        &["tag", "-e", "v-empty"],
        p,
        "",
        &[("GIT_EDITOR", empty.as_str())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "empty edited message aborts: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("no tag message given"),
        "abort message: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// `-e`/`--edit` is a create-only mode: it requires a tag name and is rejected
/// when combined with list/delete. These guards fire before the editor opens,
/// so no scripted editor is needed.
#[test]
fn tag_edit_rejected_outside_create_mode() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Bare `-e` with no name must not silently fall into list mode.
    let no_name = run_libra_command(&["tag", "-e"], p);
    assert!(!no_name.status.success(), "bare `tag -e` requires a name");
    assert!(
        String::from_utf8_lossy(&no_name.stderr).contains("tag name is required"),
        "missing-name hint: {}",
        String::from_utf8_lossy(&no_name.stderr)
    );

    // `-e` with a listing flag (and a name, so the missing-name guard passes
    // first) is a usage error (not a silent list).
    let with_list = run_libra_command(&["tag", "-e", "-l", "v1"], p);
    assert!(
        !with_list.status.success(),
        "`tag -e -l` is rejected as a non-create mode"
    );
    assert!(
        String::from_utf8_lossy(&with_list.stderr).contains("only valid when creating a tag"),
        "create-only hint: {}",
        String::from_utf8_lossy(&with_list.stderr)
    );

    // `-e` with delete must not silently delete while ignoring the editor.
    let with_delete = run_libra_command(&["tag", "-e", "-d", "whatever"], p);
    assert!(
        !with_delete.status.success(),
        "`tag -e -d` is rejected as a non-create mode"
    );
}

/// M-TAG G1–G7 (HF-11): `-a/--annotate` creates annotated tags, opens the
/// editor when used alone, and is a usage error with list/delete.
#[cfg(unix)]
#[test]
fn test_tag_annotate_flag_matrix() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let object_type = |name: &str| -> String {
        let out = run_libra_command(&["cat-file", "-t", name], p);
        assert_cli_success(&out, &format!("cat-file -t {name}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // G1: `tag -a -m x v1` → annotated (`cat-file -t` is `tag`).
    let g1 = run_libra_command(&["tag", "-a", "-m", "x", "v1"], p);
    assert_cli_success(&g1, "tag -a -m x v1");
    assert_eq!(object_type("v1"), "tag", "G1 must be an annotated tag");

    // G2: `tag -a -F <file> v2` → annotated.
    std::fs::write(p.join("tagmsg.txt"), "from file\n").unwrap();
    let g2 = run_libra_command(&["tag", "-a", "-F", "tagmsg.txt", "v2"], p);
    assert_cli_success(&g2, "tag -a -F tagmsg.txt v2");
    assert_eq!(object_type("v2"), "tag", "G2 must be an annotated tag");
    let shown = run_libra_command(&["cat-file", "-p", "v2"], p);
    assert!(
        String::from_utf8_lossy(&shown.stdout).contains("from file"),
        "G2 message: {}",
        String::from_utf8_lossy(&shown.stdout)
    );

    // G3: `tag -a -e -m pre v3` with `GIT_EDITOR=true` keeps the seed message.
    let g3 = run_libra_command_with_stdin_and_env(
        &["tag", "-a", "-e", "-m", "pre", "v3"],
        p,
        "",
        &[("GIT_EDITOR", "true")],
    );
    assert_cli_success(&g3, "tag -a -e -m pre v3");
    assert_eq!(object_type("v3"), "tag", "G3 must be an annotated tag");
    let listed = run_libra_command(&["tag", "-n1", "v3"], p);
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("pre"),
        "G3 message pre: {}",
        String::from_utf8_lossy(&listed.stdout)
    );

    // G4: `tag -a v4` with an empty editor aborts and writes no ref.
    let before = run_libra_command(&["tag", "-l"], p);
    let g4 = run_libra_command_with_stdin_and_env(
        &["tag", "-a", "v4"],
        p,
        "",
        &[("GIT_EDITOR", "true")],
    );
    assert_ne!(
        g4.status.code(),
        Some(0),
        "G4 must abort: {}",
        String::from_utf8_lossy(&g4.stderr)
    );
    assert!(
        String::from_utf8_lossy(&g4.stderr).contains("no tag message given"),
        "G4 abort message: {}",
        String::from_utf8_lossy(&g4.stderr)
    );
    let after = run_libra_command(&["tag", "-l"], p);
    assert_eq!(
        String::from_utf8_lossy(&before.stdout),
        String::from_utf8_lossy(&after.stdout),
        "G4 must not create a ref"
    );
    let missing = run_libra_command(&["cat-file", "-t", "v4"], p);
    assert!(!missing.status.success(), "G4 must not write v4");

    // G5: `-a` with delete/list is a usage error (129).
    let g5d = run_libra_command(&["tag", "-a", "-d", "x"], p);
    assert_eq!(
        g5d.status.code(),
        Some(129),
        "G5 -a -d: {}",
        String::from_utf8_lossy(&g5d.stderr)
    );
    let g5l = run_libra_command(&["tag", "-a", "-l"], p);
    assert_eq!(
        g5l.status.code(),
        Some(129),
        "G5 -a -l: {}",
        String::from_utf8_lossy(&g5l.stderr)
    );

    // G6: `tag -a -s -m x v5` is a signed annotated tag.
    let g6 = run_libra_command(&["tag", "-a", "-s", "-m", "x", "v5"], p);
    assert_cli_success(&g6, "tag -a -s -m x v5");
    assert_eq!(object_type("v5"), "tag", "G6 must be an annotated tag");
    let signed = run_libra_command(&["cat-file", "-p", "v5"], p);
    assert_cli_success(&signed, "cat-file -p v5");
    let body = String::from_utf8_lossy(&signed.stdout);
    assert!(
        body.contains("-----BEGIN PGP SIGNATURE-----"),
        "G6 signed tag: {body}"
    );

    // G7: existing list/create flags still work after `-a` is public.
    assert_cli_success(
        &run_libra_command(&["tag", "--points-at", "HEAD"], p),
        "G7 --points-at",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "--contains", "HEAD"], p),
        "G7 --contains",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "--no-contains", "HEAD"], p),
        "G7 --no-contains",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "--merged", "HEAD"], p),
        "G7 --merged",
    );
    let n1 = run_libra_command(&["tag", "-l", "-n1"], p);
    assert_cli_success(&n1, "G7 -l -n1");
    assert!(
        String::from_utf8_lossy(&n1.stdout).contains("v1"),
        "G7 -l -n1 lists v1: {}",
        String::from_utf8_lossy(&n1.stdout)
    );
    std::fs::write(p.join("g7msg.txt"), "force-file\n").unwrap();
    let g7f = run_libra_command(&["tag", "-F", "g7msg.txt", "v-file"], p);
    assert_cli_success(&g7f, "G7 -F");
    assert_eq!(object_type("v-file"), "tag");
    let g7force = run_libra_command(&["tag", "-f", "-m", "overwritten", "v1"], p);
    assert_cli_success(&g7force, "G7 -f");
    let g7e = run_libra_command_with_stdin_and_env(
        &["tag", "-e", "-m", "edited", "v-edit-g7"],
        p,
        "",
        &[("GIT_EDITOR", "true")],
    );
    assert_cli_success(&g7e, "G7 -e");
    assert_eq!(object_type("v-edit-g7"), "tag");
}

/// Helper: run `tag -l --sort=refname --column=<spec>` at a fixed COLUMNS width
/// and return the output lines.
fn tag_column_lines(p: &std::path::Path, spec: &str, columns: &str) -> Vec<String> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
        .current_dir(p)
        .env("COLUMNS", columns)
        .args(["tag", "-l", "--sort=refname", &format!("--column={spec}")])
        .output()
        .expect("run tag --column");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn tag_column_dense_row_and_boundaries_match_git() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Widest name is "longtag-xyz" (11) → column width 13.
    for t in [
        "v1.0",
        "v1.1",
        "v1.2",
        "v2.0",
        "v2.1",
        "v10.0",
        "alpha",
        "beta",
        "rc-1",
        "longtag-xyz",
    ] {
        assert_cli_success(&run_libra_command(&["tag", t], p), t);
    }
    let entries = |lines: &[String]| -> Vec<usize> {
        lines.iter().map(|l| l.split_whitespace().count()).collect()
    };

    // NODENSE column-major at COLUMNS=80: floor((80-1)/13)=6 columns fit, but
    // column-major recomputes cols=ceil(10/2)=5 to drop the empty trailing slot.
    let cols80 = tag_column_lines(p, "always", "80");
    assert_eq!(
        entries(&cols80),
        vec![5, 5],
        "column,nodense w=80 → 5 cols: {cols80:?}"
    );
    // First row is the heads of each (top-to-bottom) column.
    assert_eq!(
        cols80[0].split_whitespace().collect::<Vec<_>>(),
        vec!["alpha", "longtag-xyz", "v1.0", "v1.2", "v2.0"],
        "column-major fills down each column"
    );

    // NODENSE row-major at COLUMNS=80: keeps the fitted 6 columns (Git does NOT
    // recompute for row-major), filled left-to-right.
    let row80 = tag_column_lines(p, "always,row", "80");
    assert_eq!(
        entries(&row80),
        vec![6, 4],
        "row,nodense w=80 → 6 cols: {row80:?}"
    );
    assert_eq!(
        row80[0].split_whitespace().collect::<Vec<_>>(),
        vec!["alpha", "beta", "longtag-xyz", "rc-1", "v1.0", "v1.1"],
        "row-major fills left-to-right"
    );

    // Strict-`<` width boundary: 6 columns need 6*13=78, which is NOT < 78, so
    // width 78 yields 5 columns but width 79 yields 6 (row-major, no recompute).
    assert_eq!(
        entries(&tag_column_lines(p, "always,row", "78")),
        vec![5, 5]
    );
    assert_eq!(
        entries(&tag_column_lines(p, "always,row", "79")),
        vec![6, 4]
    );

    // DENSE packs more columns by sizing each to its own widest entry.
    let dense37 = tag_column_lines(p, "always,dense", "37");
    assert_eq!(
        entries(&dense37),
        vec![4, 3, 3],
        "dense w=37 → 4 cols: {dense37:?}"
    );
    // Exact padding (dense per-column widths 13/6/7): locks byte fidelity.
    assert_eq!(dense37[0], "alpha        rc-1  v1.2   v2.1");

    // `plain` is one entry per line regardless of width.
    assert_eq!(tag_column_lines(p, "plain", "200").len(), 10);
    assert_eq!(tag_column_lines(p, "always,plain", "200").len(), 10);

    // Space-separated tokens parse like comma-separated.
    assert_eq!(tag_column_lines(p, "always row", "80"), row80);

    // Later token of a kind wins: `always,never` disables columns.
    let off = tag_column_lines(p, "always,never", "80");
    assert_eq!(off.len(), 10, "never (last) disables columns: {off:?}");
}

#[test]
fn tag_column_unknown_option_is_usage_error() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["tag", "-l", "--column=always,bogus"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "unknown column option → usage error"
    );
}

#[test]
fn tag_column_uses_display_width_for_cjk() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // Wide CJK names: "中文" is 2 chars / display width 4; "条目目录" is 4 chars /
    // display width 8. Column width is the widest DISPLAY width + 2 = 10.
    for t in ["aa", "bb", "中文", "条目目录"] {
        assert_cli_success(&run_libra_command(&["tag", t], p), t);
    }

    // COLUMNS=22: display-width sizing fits 2 columns (2*10=20 < 22). A
    // character-count implementation would size columns at 4+2=6 and wrongly fit
    // 3 columns, so this exact output locks display-width layout AND padding.
    let cols = tag_column_lines(p, "always", "22");
    assert_eq!(
        cols,
        vec![
            "aa        中文".to_string(),
            "bb        条目目录".to_string(),
        ],
        "CJK columns are laid out and padded by display width: {cols:?}"
    );

    // COLUMNS=20: the width-8 entry forces a single column (matching git).
    assert_eq!(tag_column_lines(p, "always", "20").len(), 4);
}

/// G55: a list-mode invocation is `ReadOnly`, but `validate_cli_args` still
/// rejects it with LBR-CLI-002 before the operation boundary.
#[test]
fn tag_validate_cli_args_stable_code_unchanged_under_read_only() {
    let repo = create_committed_repo_via_cli();
    let cases = [
        (
            vec!["tag", "--column=bogus"],
            "unsupported --column mode 'bogus'",
        ),
        (
            vec!["tag", "-l", "-m", "msg"],
            "-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag",
        ),
        (
            vec!["tag", "--contains", "HEAD", "-m", "msg", "v1"],
            "-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag",
        ),
    ];

    let before = tag_op_total(repo.path());
    for (args, expected_message) in cases {
        let output = run_libra_command(&args, repo.path());
        let (stderr, report) = parse_cli_error_stderr(&output.stderr);
        assert_eq!(output.status.code(), Some(129), "args: {args:?}");
        assert_eq!(report.error_code, "LBR-CLI-002", "args: {args:?}");
        assert!(
            stderr.contains(expected_message),
            "expected stderr to contain '{expected_message}', got: {stderr}"
        );
    }
    assert_eq!(
        tag_op_total(repo.path()),
        before,
        "read-only validation failures must not record a tag operation"
    );
}

fn tag_op_total(repo: &std::path::Path) -> u64 {
    let output = run_libra_command(
        &["--json", "op", "log", "-n", "5", "--command", "tag"],
        repo,
    );
    assert_cli_success(&output, "op log --command tag");
    parse_json_stdout(&output)["data"]["total"]
        .as_u64()
        .expect("tag op total")
}

// ---------------------------------------------------------------------------
// issues/498 TT-05: tag list filters peel the whole tag chain and exclude
// tree / blob endpoints (gate family G1–G26, G31–G34; G27–G29 live in
// `src/utils/util.rs`, G30 is a zero-hit guard).
// ---------------------------------------------------------------------------

/// Object id that no fixture ever writes (F5′ points `outer` at it).
const TAG_CHAIN_MISSING_OBJECT: &str = "0123456789abcdef0123456789abcdef01234567";
const TAG_CHAIN_TAGGER: &str = "Test User <test@example.com> 1767225600 +0000";

/// F5: `A` (`base`) ← `B` with `old` → A, `lw` → B and the annotated `ann` → B,
/// plus refs injected straight into the tag table: `outer` → a tag object of
/// `ann` (nested tag), `atree` / `ablob` → annotated tags of B's tree and of
/// `file.txt`'s blob, `ttree` / `tblob` → that tree and blob directly. F5′
/// (`broken_outer`) points `outer`'s tag object at a missing object instead.
struct TagChainFixture {
    repo: tempfile::TempDir,
    a: String,
    b: String,
}

fn write_tag_object(repo: &Path, body: &str) -> String {
    let output =
        run_libra_command_with_stdin(&["hash-object", "-t", "tag", "-w", "--stdin"], repo, body);
    assert_cli_success(&output, "hash-object -t tag");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Insert `refs/tags/<name>` → `target` straight into the fixture database:
/// the CLI never creates tags of trees, blobs or raw tag objects.
fn inject_tag_ref(repo: &Path, name: &str, target: &str) {
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_write,
    };

    let storage_dir = repo.join(".libra");
    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    runtime.block_on(async {
        let store = open_git_store_read_write(&storage_dir)
            .await
            .expect("failed to open fixture git store");
        store
            .update_ref_cas(
                &RefKey::Tag {
                    name: ref_name(name),
                },
                None,
                Some(&RefTarget::Direct(target.to_string())),
                &[],
            )
            .await
            .expect("failed to inject tag reference");
    });
}

fn tag_chain_fixture(broken_outer: bool) -> TagChainFixture {
    let repo = create_committed_repo_via_cli();
    let path = repo.path();
    let a = tag_rev_parse(path, "HEAD");
    assert_cli_success(&run_libra_command(&["tag", "old"], path), "tag old");
    fs::write(path.join("file.txt"), "b\n").expect("failed to write file.txt");
    assert_cli_success(
        &run_libra_command(&["add", "file.txt"], path),
        "add file.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], path),
        "commit B",
    );
    let b = tag_rev_parse(path, "HEAD");
    assert_cli_success(&run_libra_command(&["tag", "lw"], path), "tag lw");
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "ann msg", "ann"], path),
        "tag -m ann",
    );
    let ann = tag_rev_parse(path, "ann");
    let tree = tag_rev_parse(path, "HEAD^{tree}");
    let blob = tag_rev_parse(path, "HEAD:file.txt");
    let (outer_object, outer_type) = if broken_outer {
        (TAG_CHAIN_MISSING_OBJECT, "commit")
    } else {
        (ann.as_str(), "tag")
    };
    let outer = write_tag_object(
        path,
        &format!(
            "object {outer_object}\ntype {outer_type}\ntag outer\ntagger {TAG_CHAIN_TAGGER}\n\nouter msg\n"
        ),
    );
    let atree = write_tag_object(
        path,
        &format!("object {tree}\ntype tree\ntag atree\ntagger {TAG_CHAIN_TAGGER}\n\natree msg\n"),
    );
    let ablob = write_tag_object(
        path,
        &format!("object {blob}\ntype blob\ntag ablob\ntagger {TAG_CHAIN_TAGGER}\n\nablob msg\n"),
    );
    for (name, target) in [
        ("outer", outer.as_str()),
        ("atree", atree.as_str()),
        ("ablob", ablob.as_str()),
        ("ttree", tree.as_str()),
        ("tblob", blob.as_str()),
    ] {
        inject_tag_ref(path, name, target);
    }
    TagChainFixture { repo, a, b }
}

/// Ordered `data.tags[].name` list of a `--json` / `--machine` tag envelope.
fn tag_envelope_names(stdout: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(stdout);
    let envelope: Value = serde_json::from_str(text.trim()).expect("expected a JSON envelope");
    envelope["data"]["tags"]
        .as_array()
        .expect("expected tags array")
        .iter()
        .map(|entry| {
            entry["name"]
                .as_str()
                .expect("tag entry missing name")
                .to_string()
        })
        .collect()
}

/// `(error_code, exit_code, message)` of a structured CLI error report.
fn error_triple(stderr: &[u8]) -> (String, i32, String) {
    let (_, report) = parse_cli_error_stderr(stderr);
    (report.error_code, report.exit_code, report.message)
}

/// Human block of a CLI error, with the trailing newline the CLI prints.
fn error_human(stderr: &[u8]) -> String {
    let (human, _) = parse_cli_error_stderr(stderr);
    format!("{human}\n")
}

fn run_tag_filter(
    repo: &Path,
    output_flag: Option<&str>,
    filter: &str,
    commit: &str,
    env: &[(&str, &str)],
) -> Output {
    let mut args: Vec<&str> = output_flag.into_iter().collect();
    args.extend(["tag", filter, commit]);
    run_libra_command_with_env(&args, repo, env)
}

const NO_ENV: &[(&str, &str)] = &[];
const CHAIN_READ_FAILPOINT: &[(&str, &str)] = &[("LIBRA_TEST_TAG_FAIL_CHAIN_READ", "ann")];

// G1–G4: `tag --points-at <B>` on F5.
#[test]
fn tag_filter_points_at_chain_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--points-at", &fx.b, NO_ENV);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ann\nlw\nouter\n");
}

#[test]
fn tag_filter_points_at_chain_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), Some("--json"), "--points-at", &fx.b, NO_ENV);
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_points_at_chain_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--points-at",
        &fx.b,
        NO_ENV,
    );
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_points_at_chain_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--points-at", &fx.b, NO_ENV);
    assert_eq!(output.status.code(), Some(0));
}

// G5–G8: `tag --contains <B>` on F5.
#[test]
fn tag_filter_contains_chain_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--contains", &fx.b, NO_ENV);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ann\nlw\nouter\n");
}

#[test]
fn tag_filter_contains_chain_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), Some("--json"), "--contains", &fx.b, NO_ENV);
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_contains_chain_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--contains",
        &fx.b,
        NO_ENV,
    );
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_contains_chain_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--contains", &fx.b, NO_ENV);
    assert_eq!(output.status.code(), Some(0));
}

// G9–G12: `tag --no-contains <B>` on F5.
#[test]
fn tag_filter_no_contains_chain_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--no-contains", &fx.b, NO_ENV);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "old\n");
}

#[test]
fn tag_filter_no_contains_chain_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--json"),
        "--no-contains",
        &fx.b,
        NO_ENV,
    );
    assert_eq!(tag_envelope_names(&output.stdout), vec!["old"]);
}

#[test]
fn tag_filter_no_contains_chain_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--no-contains",
        &fx.b,
        NO_ENV,
    );
    assert_eq!(tag_envelope_names(&output.stdout), vec!["old"]);
}

#[test]
fn tag_filter_no_contains_chain_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--no-contains", &fx.b, NO_ENV);
    assert_eq!(output.status.code(), Some(0));
}

// G13–G16: `tag --merged <B>` on F5.
#[test]
fn tag_filter_merged_chain_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--merged", &fx.b, NO_ENV);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ann\nlw\nold\nouter\n"
    );
}

#[test]
fn tag_filter_merged_chain_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), Some("--json"), "--merged", &fx.b, NO_ENV);
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "old", "outer"]
    );
}

#[test]
fn tag_filter_merged_chain_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), Some("--machine"), "--merged", &fx.b, NO_ENV);
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "old", "outer"]
    );
}

#[test]
fn tag_filter_merged_chain_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--merged", &fx.b, NO_ENV);
    assert_eq!(output.status.code(), Some(0));
}

// G17–G20: `tag --no-merged <A>` on F5.
#[test]
fn tag_filter_no_merged_chain_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--no-merged", &fx.a, NO_ENV);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "ann\nlw\nouter\n");
}

#[test]
fn tag_filter_no_merged_chain_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), Some("--json"), "--no-merged", &fx.a, NO_ENV);
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_no_merged_chain_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--no-merged",
        &fx.a,
        NO_ENV,
    );
    assert_eq!(
        tag_envelope_names(&output.stdout),
        vec!["ann", "lw", "outer"]
    );
}

#[test]
fn tag_filter_no_merged_chain_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(fx.repo.path(), None, "--no-merged", &fx.a, NO_ENV);
    assert_eq!(output.status.code(), Some(0));
}

// G21–G24: `tag --contains <B>` on F5′.
#[test]
fn tag_filter_broken_chain_human() {
    let fx = tag_chain_fixture(true);
    let output = run_tag_filter(fx.repo.path(), None, "--contains", &fx.b, NO_ENV);
    assert_eq!(
        error_human(&output.stderr),
        "fatal: tag 'outer' cannot be peeled to a commit: its tag chain is broken\nError-Code: LBR-REPO-002\n\nHint: run 'libra fsck' to inspect missing objects.\n"
    );
}

#[test]
fn tag_filter_broken_chain_json() {
    let fx = tag_chain_fixture(true);
    let output = run_tag_filter(fx.repo.path(), Some("--json"), "--contains", &fx.b, NO_ENV);
    assert_eq!(
        error_triple(&output.stderr),
        (
            "LBR-REPO-002".to_string(),
            128,
            "tag 'outer' cannot be peeled to a commit: its tag chain is broken".to_string()
        )
    );
}

#[test]
fn tag_filter_broken_chain_machine() {
    let fx = tag_chain_fixture(true);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--contains",
        &fx.b,
        NO_ENV,
    );
    assert_eq!(
        error_triple(&output.stderr),
        (
            "LBR-REPO-002".to_string(),
            128,
            "tag 'outer' cannot be peeled to a commit: its tag chain is broken".to_string()
        )
    );
}

#[test]
fn tag_filter_broken_chain_exit_code() {
    let fx = tag_chain_fixture(true);
    let output = run_tag_filter(fx.repo.path(), None, "--contains", &fx.b, NO_ENV);
    assert_eq!(output.status.code(), Some(128));
}

// G31–G34: `tag --contains <B>` on F5 with the chain-read failpoint.
#[test]
fn tag_filter_chain_read_failure_human() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        None,
        "--contains",
        &fx.b,
        CHAIN_READ_FAILPOINT,
    );
    assert_eq!(
        error_human(&output.stderr),
        "fatal: failed to read the tag chain of 'ann'\nError-Code: LBR-IO-001\n\nHint: check that the repository is readable and retry.\n"
    );
}

#[test]
fn tag_filter_chain_read_failure_json() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--json"),
        "--contains",
        &fx.b,
        CHAIN_READ_FAILPOINT,
    );
    assert_eq!(
        error_triple(&output.stderr),
        (
            "LBR-IO-001".to_string(),
            128,
            "failed to read the tag chain of 'ann'".to_string()
        )
    );
}

#[test]
fn tag_filter_chain_read_failure_machine() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        Some("--machine"),
        "--contains",
        &fx.b,
        CHAIN_READ_FAILPOINT,
    );
    assert_eq!(
        error_triple(&output.stderr),
        (
            "LBR-IO-001".to_string(),
            128,
            "failed to read the tag chain of 'ann'".to_string()
        )
    );
}

#[test]
fn tag_filter_chain_read_failure_exit_code() {
    let fx = tag_chain_fixture(false);
    let output = run_tag_filter(
        fx.repo.path(),
        None,
        "--contains",
        &fx.b,
        CHAIN_READ_FAILPOINT,
    );
    assert_eq!(output.status.code(), Some(128));
}

// G25–G26: a filterless list does no deep peel and is unchanged.
#[test]
fn tag_list_without_filters_unchanged_with_chain_fixture() {
    let fx = tag_chain_fixture(false);
    let output = run_libra_command(&["tag", "-l"], fx.repo.path());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "ablob\nann\natree\nlw\nold\nouter\ntblob\nttree\n"
    );
}

#[test]
fn tag_list_without_filters_exit_code_with_chain_fixture() {
    let fx = tag_chain_fixture(false);
    let output = run_libra_command(&["tag", "-l"], fx.repo.path());
    assert_eq!(output.status.code(), Some(0));
}

// ---------------------------------------------------------------------------
// issues/498 TT-02: `libra tag <name> <commit>` tags an explicit target
// (gate family G1–G108).
// ---------------------------------------------------------------------------

/// M0: a full-length object id that no F2 repository contains.
const TAG_TARGET_MISSING_OBJECT: &str = TAG_CHAIN_MISSING_OBJECT;
const TARGET_READ_FAILPOINT: &[(&str, &str)] = &[("LIBRA_TEST_TAG_FAIL_TARGET_READ", "1")];

/// F2: `A` (`base`) ← `C` on `main` (`file.txt` = "c\n") and `A` ← `B` on
/// `side` (`side.txt`); annotated `ann` → C; two blobs whose ids share the
/// prefix `5978`; raw tag objects `X_tree` (→ C's tree) and `X_broken`
/// (→ a missing commit).
struct TagTargetFixture {
    repo: tempfile::TempDir,
    b: String,
    c: String,
    ann: String,
    x_tree: String,
    x_broken: String,
}

fn tag_target_fixture() -> TagTargetFixture {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "branch side");
    assert_cli_success(&run_libra_command(&["switch", "side"], p), "switch side");
    fs::write(p.join("side.txt"), "side\n").expect("failed to write side.txt");
    assert_cli_success(&run_libra_command(&["add", "side.txt"], p), "add side.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B", "--no-verify"], p),
        "commit B",
    );
    let b = tag_rev_parse(p, "HEAD");
    assert_cli_success(&run_libra_command(&["switch", "main"], p), "switch main");
    fs::write(p.join("file.txt"), "c\n").expect("failed to write file.txt");
    assert_cli_success(&run_libra_command(&["add", "file.txt"], p), "add file.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "C", "--no-verify"], p),
        "commit C",
    );
    let c = tag_rev_parse(p, "HEAD");
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "ann msg", "ann"], p),
        "tag -m ann",
    );
    let ann = tag_rev_parse(p, "ann");
    for body in ["ambiguous-16\n", "ambiguous-272\n"] {
        let out = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], p, body);
        assert_cli_success(&out, "hash-object -w --stdin");
    }
    let tree = tag_rev_parse(p, "HEAD^{tree}");
    let x_tree = write_tag_object(
        p,
        &format!("object {tree}\ntype tree\ntag xtree\ntagger {TAG_CHAIN_TAGGER}\n\nx\n"),
    );
    let x_broken = write_tag_object(
        p,
        &format!(
            "object {TAG_TARGET_MISSING_OBJECT}\ntype commit\ntag xbroken\ntagger {TAG_CHAIN_TAGGER}\n\nx\n"
        ),
    );
    TagTargetFixture {
        repo,
        b,
        c,
        ann,
        x_tree,
        x_broken,
    }
}

/// GC-TT-02 tag write snapshot: every tag ref with its value, plus every tag
/// object in the object store.
fn tag_write_snapshot(repo: &Path) -> (String, Vec<String>) {
    let refs = run_libra_command(&["show-ref", "--tags"], repo);
    assert_cli_success(&refs, "show-ref --tags");
    let objects = run_libra_command(&["cat-file", "--batch-check", "--batch-all-objects"], repo);
    assert_cli_success(&objects, "cat-file --batch-check --batch-all-objects");
    let tag_objects = String::from_utf8_lossy(&objects.stdout)
        .lines()
        .filter(|line| line.split(' ').nth(1) == Some("tag"))
        .map(str::to_string)
        .collect();
    (
        String::from_utf8_lossy(&refs.stdout).into_owned(),
        tag_objects,
    )
}

/// `object <id>\ntype <kind>`: the first two lines of `libra cat-file -p <name>`.
fn tag_object_header(repo: &Path, name: &str) -> String {
    let out = run_libra_command(&["cat-file", "-p", name], repo);
    assert_cli_success(&out, "cat-file -p");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .take(2)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The message of tag object `<name>`: everything after the header's blank line.
fn tag_message_body(repo: &Path, name: &str) -> String {
    let out = run_libra_command(&["cat-file", "-p", name], repo);
    assert_cli_success(&out, "cat-file -p");
    String::from_utf8_lossy(&out.stdout)
        .split_once("\n\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

/// `data` of a `--json` / `--machine` success envelope.
fn envelope_data(stdout: &[u8]) -> Value {
    let text = String::from_utf8_lossy(stdout);
    let envelope: Value = serde_json::from_str(text.trim()).expect("expected a JSON envelope");
    envelope["data"].clone()
}

/// An executable `#!/bin/sh` editor script in `dir` running `body`.
#[cfg(unix)]
fn write_editor_script(dir: &Path, name: &str, body: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}")).expect("failed to write editor script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
        .expect("failed to make the editor script executable");
    path.to_string_lossy().into_owned()
}

// G1–G13: lightweight tags on an explicit target (#498 repro, DEFER-13 short-name
// merge, a tag object as target, unborn HEAD, `-f`).
#[test]
fn tag_target_lightweight_branch_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "vside", "side"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_lightweight_branch_ref_value() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let _out = run_libra_command(&["tag", "vside", "side"], p);
    assert_eq!(tag_rev_parse(p, "vside"), fx.b);
}

#[test]
fn tag_target_lightweight_create_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "vside", "side"], p);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Created lightweight tag 'vside' at {}\n", &fx.b[..7])
    );
}

#[test]
fn tag_target_lightweight_create_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "vside", "side"], p);
    assert_eq!(
        envelope_data(&out.stdout),
        json!({"action": "create", "name": "vside", "hash": fx.b, "tag_type": "lightweight", "message": null})
    );
}

#[test]
fn tag_target_lightweight_create_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "vside", "side"], p);
    assert_eq!(
        envelope_data(&out.stdout),
        json!({"action": "create", "name": "vside", "hash": fx.b, "tag_type": "lightweight", "message": null})
    );
}

#[test]
fn tag_target_merge_short_name_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "vside", "side"], p),
        "tag vside side",
    );
    let out = run_libra_command(&["merge", "vside"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_merge_short_name_second_parent() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "vside", "side"], p),
        "tag vside side",
    );
    let _out = run_libra_command(&["merge", "vside"], p);
    assert_eq!(tag_rev_parse(p, "HEAD^2"), fx.b);
}

#[test]
fn tag_target_lightweight_tag_object_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "vlw", "ann"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_lightweight_tag_object_ref_value() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let _out = run_libra_command(&["tag", "vlw", "ann"], p);
    assert_eq!(tag_rev_parse(p, "vlw"), fx.ann);
}

#[test]
fn tag_target_unborn_head_target_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let out = run_libra_command(&["tag", "t", "main"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_unborn_head_target_ref_value() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let _out = run_libra_command(&["tag", "t", "main"], p);
    assert_eq!(tag_rev_parse(p, "t"), fx.c);
}

#[test]
fn tag_target_force_lightweight_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "t"], p), "tag t");
    let out = run_libra_command(&["tag", "-f", "t", "side"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_force_lightweight_ref_value() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "t"], p), "tag t");
    let _out = run_libra_command(&["tag", "-f", "t", "side"], p);
    assert_eq!(tag_rev_parse(p, "t"), fx.b);
}

// G14–G22: annotated tags on an explicit target (DEFER-13 full-ref merge, `-f`).
#[test]
fn tag_target_annotated_commit_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "-m", "msg", "vann", "side"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_annotated_commit_header() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let _out = run_libra_command(&["tag", "-m", "msg", "vann", "side"], p);
    assert_eq!(
        tag_object_header(p, "vann"),
        format!("object {}\ntype commit", fx.b)
    );
}

#[test]
fn tag_target_annotated_create_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "-m", "msg", "vann", "side"], p);
    let vann = tag_rev_parse(p, "vann");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Created annotated tag 'vann' at {}\n", &vann[..7])
    );
}

#[test]
fn tag_target_annotated_create_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "-m", "msg", "vann", "side"], p);
    let vann = tag_rev_parse(p, "vann");
    assert_eq!(
        envelope_data(&out.stdout),
        json!({"action": "create", "name": "vann", "hash": vann, "tag_type": "annotated", "message": "msg"})
    );
}

#[test]
fn tag_target_annotated_create_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "-m", "msg", "vann", "side"], p);
    let vann = tag_rev_parse(p, "vann");
    assert_eq!(
        envelope_data(&out.stdout),
        json!({"action": "create", "name": "vann", "hash": vann, "tag_type": "annotated", "message": "msg"})
    );
}

#[test]
fn tag_target_merge_full_ref_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "msg", "vann", "side"], p),
        "tag -m msg vann side",
    );
    let out = run_libra_command(&["merge", "refs/tags/vann"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_merge_full_ref_second_parent() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "msg", "vann", "side"], p),
        "tag -m msg vann side",
    );
    let _out = run_libra_command(&["merge", "refs/tags/vann"], p);
    assert_eq!(tag_rev_parse(p, "HEAD^2"), fx.b);
}

#[test]
fn tag_target_force_annotated_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "msg", "vann", "side"], p),
        "tag -m msg vann side",
    );
    let out = run_libra_command(&["tag", "-f", "-m", "again", "vann", "main"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_force_annotated_header() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "msg", "vann", "side"], p),
        "tag -m msg vann side",
    );
    let _out = run_libra_command(&["tag", "-f", "-m", "again", "vann", "main"], p);
    assert_eq!(
        tag_object_header(p, "vann"),
        format!("object {}\ntype commit", fx.c)
    );
}

// G23–G38: nested tags, `t7004` points-at, signed and `-F` tags of a tag, editor
// creation, and an invalid target that must not open the editor.
/// G23 — `t5305-include-tag.sh:71`: a nested tag records the inner tag object.
#[test]
fn tag_target_nested_tag_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "inner", "inner", "HEAD"], p),
        "tag -m inner inner HEAD",
    );
    let out = run_libra_command(&["tag", "-m", "outer", "outer", "inner"], p);
    assert_eq!(out.status.code(), Some(0));
}

/// G24 — `t5305-include-tag.sh:71`: the outer tag keeps the deleted inner tag object.
#[test]
fn tag_target_nested_tag_create_hidden_inner_tag() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "inner", "inner", "HEAD"], p),
        "tag -m inner inner HEAD",
    );
    let inner = tag_rev_parse(p, "inner");
    let _out = run_libra_command(&["tag", "-m", "outer", "outer", "inner"], p);
    assert_cli_success(
        &run_libra_command(&["tag", "-d", "inner"], p),
        "tag -d inner",
    );
    assert_eq!(
        tag_object_header(p, "outer"),
        format!("object {inner}\ntype tag")
    );
}

#[test]
fn tag_target_annotated_of_lightweight_tag_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "v4.0"], p), "tag v4.0");
    let out = run_libra_command(
        &["tag", "-m", "v4.0, annotated", "annotated-v4.0", "v4.0"],
        p,
    );
    assert_eq!(out.status.code(), Some(0));
}

/// G26 — `t7004-tag.sh:1866`: `--points-at` finds an annotated tag of a lightweight-tagged commit.
#[test]
fn tag_target_points_at_finds_annotated_tag_of_commit() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "v4.0"], p), "tag v4.0");
    let _out = run_libra_command(
        &["tag", "-m", "v4.0, annotated", "annotated-v4.0", "v4.0"],
        p,
    );
    let out = run_libra_command(&["tag", "-l", "--points-at", "v4.0", "annotated*"], p);
    assert_eq!(String::from_utf8_lossy(&out.stdout), "annotated-v4.0\n");
}

#[test]
fn tag_target_signed_tag_of_tag_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "-s", "-m", "signed", "vst", "ann"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_signed_tag_of_tag_header() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let _out = run_libra_command(&["tag", "-s", "-m", "signed", "vst", "ann"], p);
    assert_eq!(
        tag_object_header(p, "vst"),
        format!("object {}\ntype tag", fx.ann)
    );
}

/// G29 — `t7004-tag.sh:1412` (vault variant): a signed tag of a tag verifies.
#[test]
fn tag_target_signed_tag_of_tag_verify_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "signed", "vst", "ann"], p),
        "tag -s -m signed vst ann",
    );
    let out = run_libra_command(&["tag", "-v", "vst"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_signed_tag_of_tag_verify_output() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "signed", "vst", "ann"], p),
        "tag -s -m signed vst ann",
    );
    let out = run_libra_command(&["tag", "-v", "vst"], p);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Good signature for tag 'vst'\n"
    );
}

#[test]
fn tag_target_file_message_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    fs::write(p.join("msg.txt"), "file message\n").expect("failed to write msg.txt");
    let out = run_libra_command(&["tag", "-F", "msg.txt", "vf", "ann"], p);
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn tag_target_file_message_tag_of_tag_header() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    fs::write(p.join("msg.txt"), "file message\n").expect("failed to write msg.txt");
    let _out = run_libra_command(&["tag", "-F", "msg.txt", "vf", "ann"], p);
    assert_eq!(
        tag_object_header(p, "vf"),
        format!("object {}\ntype tag", fx.ann)
    );
}

#[test]
fn tag_target_file_message_body() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    fs::write(p.join("msg.txt"), "file message\n").expect("failed to write msg.txt");
    let _out = run_libra_command(&["tag", "-F", "msg.txt", "vf", "ann"], p);
    assert_eq!(tag_message_body(p, "vf"), "file message\n");
}

#[cfg(unix)]
#[test]
fn tag_target_annotate_editor_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let editor = write_editor_script(
        p,
        "write-message.sh",
        "printf 'editor message\\n' > \"$1\"\n",
    );
    let out = run_libra_command_with_env(
        &["tag", "-a", "va", "side"],
        p,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(out.status.code(), Some(0));
}

#[cfg(unix)]
#[test]
fn tag_target_annotate_editor_records_target() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let editor = write_editor_script(
        p,
        "write-message.sh",
        "printf 'editor message\\n' > \"$1\"\n",
    );
    let _out = run_libra_command_with_env(
        &["tag", "-a", "va", "side"],
        p,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        tag_object_header(p, "va"),
        format!("object {}\ntype commit", fx.b)
    );
}

#[cfg(unix)]
#[test]
fn tag_target_invalid_target_editor_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let marker = p.join("editor-invoked");
    let editor = write_editor_script(
        p,
        "mark-invoked.sh",
        &format!("touch '{}'\n", marker.display()),
    );
    let out = run_libra_command_with_env(
        &["tag", "-e", "vbad", TAG_TARGET_MISSING_OBJECT],
        p,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(out.status.code(), Some(129));
}

#[cfg(unix)]
#[test]
fn tag_target_invalid_target_skips_editor() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let marker = p.join("editor-invoked");
    let editor = write_editor_script(
        p,
        "mark-invoked.sh",
        &format!("touch '{}'\n", marker.display()),
    );
    let _out = run_libra_command_with_env(
        &["tag", "-e", "vbad", TAG_TARGET_MISSING_OBJECT],
        p,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(!marker.exists());
}

#[cfg(unix)]
#[test]
fn tag_target_invalid_target_editor_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let marker = p.join("editor-invoked");
    let editor = write_editor_script(
        p,
        "mark-invoked.sh",
        &format!("touch '{}'\n", marker.display()),
    );
    let before = tag_write_snapshot(p);
    let _out = run_libra_command_with_env(
        &["tag", "-e", "vbad", TAG_TARGET_MISSING_OBJECT],
        p,
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(tag_write_snapshot(p), before);
}

// G39–G53: E1 — unknown name, ambiguous prefix, missing full-length id.
#[test]
fn tag_target_unknown_name_e1_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", "nope"], p);
    assert_eq!(
        error_human(&out.stderr),
        format!(
            "fatal: Failed to resolve '{x}' as a valid ref.\nError-Code: LBR-CLI-003\n\nHint: use 'libra log --oneline' to see available commits.\n",
            x = "nope"
        )
    );
}

#[test]
fn tag_target_unknown_name_e1_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "t", "nope"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            format!("Failed to resolve '{x}' as a valid ref.", x = "nope")
        )
    );
}

#[test]
fn tag_target_unknown_name_e1_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "t", "nope"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            format!("Failed to resolve '{x}' as a valid ref.", x = "nope")
        )
    );
}

#[test]
fn tag_target_unknown_name_e1_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", "nope"], p);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn tag_target_unknown_name_e1_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "t", "nope"], p);
    assert_eq!(tag_write_snapshot(p), before);
}

#[test]
fn tag_target_ambiguous_prefix_e1_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", "5978"], p);
    // issues/481 MX-02: an ambiguous short object name now surfaces the shared
    // Git-style diagnostic (message + candidate list) instead of the generic
    // "Failed to resolve" wrapper.
    let stderr = error_human(&out.stderr);
    assert!(
        stderr.starts_with("error: short object ID 5978 is ambiguous\nError-Code: LBR-CLI-003\n"),
        "ambiguous tag target must use the shared ambiguity diagnostic: {stderr}"
    );
    assert!(
        stderr.contains("Hint: The candidates are:"),
        "the candidates must be listed: {stderr}"
    );
}

#[test]
fn tag_target_ambiguous_prefix_e1_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "t", "5978"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            "short object ID 5978 is ambiguous".to_string()
        )
    );
}

#[test]
fn tag_target_ambiguous_prefix_e1_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "t", "5978"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            "short object ID 5978 is ambiguous".to_string()
        )
    );
}

#[test]
fn tag_target_ambiguous_prefix_e1_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", "5978"], p);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn tag_target_ambiguous_prefix_e1_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "t", "5978"], p);
    assert_eq!(tag_write_snapshot(p), before);
}

#[test]
fn tag_target_missing_object_e1_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", TAG_TARGET_MISSING_OBJECT], p);
    assert_eq!(
        error_human(&out.stderr),
        format!(
            "fatal: Failed to resolve '{x}' as a valid ref.\nError-Code: LBR-CLI-003\n\nHint: use 'libra log --oneline' to see available commits.\n",
            x = TAG_TARGET_MISSING_OBJECT
        )
    );
}

#[test]
fn tag_target_missing_object_e1_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "t", TAG_TARGET_MISSING_OBJECT], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            format!(
                "Failed to resolve '{x}' as a valid ref.",
                x = TAG_TARGET_MISSING_OBJECT
            )
        )
    );
}

#[test]
fn tag_target_missing_object_e1_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "t", TAG_TARGET_MISSING_OBJECT], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-CLI-003".to_string(),
            129,
            format!(
                "Failed to resolve '{x}' as a valid ref.",
                x = TAG_TARGET_MISSING_OBJECT
            )
        )
    );
}

#[test]
fn tag_target_missing_object_e1_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", TAG_TARGET_MISSING_OBJECT], p);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn tag_target_missing_object_e1_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "t", TAG_TARGET_MISSING_OBJECT], p);
    assert_eq!(tag_write_snapshot(p), before);
}

// RBT-13 (#1020): Git-parity lightweight, annotated, and signed tags on
// non-commit objects (blobs, trees, and tags pointing to trees/blobs),
// superseding the former `NonCommitTarget` (`ADR-TT-01` / `ADR-PM-05`) refusal.
// Covers TC-1956, TC-2857, TC-2961, TC-2962, TC-2999, and TC-3507.
#[test]
fn tag_target_blob_lightweight_and_cat_file_tc1956() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let blob_oid = tag_rev_parse(p, "HEAD:file.txt");

    let out = run_libra_command(&["tag", "blob-lw", "HEAD:file.txt"], p);
    assert_cli_success(&out, "tag blob-lw HEAD:file.txt");
    assert_eq!(tag_rev_parse(p, "blob-lw"), blob_oid);

    let cat_t = run_libra_command(&["cat-file", "-t", "blob-lw"], p);
    assert_cli_success(&cat_t, "cat-file -t blob-lw");
    assert_eq!(String::from_utf8_lossy(&cat_t.stdout), "blob\n");

    // Raw blob OID target works too (TC-2857 / TC-2999).
    let out_oid = run_libra_command(&["tag", "blob-by-oid", &blob_oid], p);
    assert_cli_success(&out_oid, "tag blob-by-oid <blob-oid>");
    assert_eq!(tag_rev_parse(p, "blob-by-oid"), blob_oid);
}

#[test]
fn tag_target_blob_json_and_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let blob_oid = tag_rev_parse(p, "HEAD:file.txt");

    let json_out = run_libra_command(&["--json", "tag", "blob-json", "HEAD:file.txt"], p);
    assert_cli_success(&json_out, "--json tag blob-json HEAD:file.txt");
    let json: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("parse --json tag output");
    assert_eq!(json["data"]["name"], "blob-json");
    assert_eq!(json["data"]["hash"], blob_oid);
    assert_eq!(json["data"]["tag_type"], "lightweight");

    let machine_out = run_libra_command(&["--machine", "tag", "blob-machine", "HEAD:file.txt"], p);
    assert_cli_success(&machine_out, "--machine tag blob-machine HEAD:file.txt");
    let machine: serde_json::Value =
        serde_json::from_slice(&machine_out.stdout).expect("parse --machine tag output");
    assert_eq!(machine["data"]["name"], "blob-machine");
    assert_eq!(machine["data"]["hash"], blob_oid);
}

#[test]
fn tag_target_tree_lightweight_and_cat_file() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let tree_oid = tag_rev_parse(p, "HEAD^{tree}");

    let out = run_libra_command(&["tag", "tree-lw", "HEAD^{tree}"], p);
    assert_cli_success(&out, "tag tree-lw HEAD^{tree}");
    assert_eq!(tag_rev_parse(p, "tree-lw"), tree_oid);

    let cat_t = run_libra_command(&["cat-file", "-t", "tree-lw"], p);
    assert_cli_success(&cat_t, "cat-file -t tree-lw");
    assert_eq!(String::from_utf8_lossy(&cat_t.stdout), "tree\n");
}

#[test]
fn tag_target_tag_of_tree_lightweight_and_annotated() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();

    // Lightweight tag pointing directly to an annotated tag of a tree (`fx.x_tree`).
    let lw = run_libra_command(&["tag", "lw-of-tree-tag", fx.x_tree.as_str()], p);
    assert_cli_success(&lw, "tag lw-of-tree-tag <x_tree>");
    assert_eq!(tag_rev_parse(p, "lw-of-tree-tag"), fx.x_tree);

    let cat_t = run_libra_command(&["cat-file", "-t", "lw-of-tree-tag"], p);
    assert_cli_success(&cat_t, "cat-file -t lw-of-tree-tag");
    assert_eq!(String::from_utf8_lossy(&cat_t.stdout), "tag\n");

    // Annotated tag pointing to an annotated tag of a tree.
    let ann = run_libra_command(
        &[
            "tag",
            "-a",
            "-m",
            "tag of tree tag",
            "ann-of-tree-tag",
            fx.x_tree.as_str(),
        ],
        p,
    );
    assert_cli_success(&ann, "tag -a ann-of-tree-tag <x_tree>");
    assert_eq!(
        tag_object_header(p, "ann-of-tree-tag"),
        format!("object {}\ntype tag", fx.x_tree)
    );
}

/// RBT-13 AC2: annotated and signed tags on trees (`TC-2961`, `TC-3507`) and
/// blobs (`TC-2962`, `TC-1956`), verifying headers and `tag -v`.
#[test]
fn tag_target_annotated_and_signed_tree_and_blob_tc2961_tc2962_tc3507() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let tree_oid = tag_rev_parse(p, "HEAD^{tree}");
    let blob_oid = tag_rev_parse(p, "HEAD:file.txt");

    // Annotated tree tag (TC-3507 / t6102#22).
    assert_cli_success(
        &run_libra_command(
            &[
                "tag",
                "-a",
                "-m",
                "annotated tree",
                "ann-tree",
                "HEAD^{tree}",
            ],
            p,
        ),
        "tag -a ann-tree HEAD^{tree}",
    );
    assert_eq!(
        tag_object_header(p, "ann-tree"),
        format!("object {tree_oid}\ntype tree")
    );

    // Annotated blob tag (TC-1956).
    assert_cli_success(
        &run_libra_command(
            &[
                "tag",
                "-a",
                "-m",
                "annotated blob",
                "ann-blob",
                "HEAD:file.txt",
            ],
            p,
        ),
        "tag -a ann-blob HEAD:file.txt",
    );
    assert_eq!(
        tag_object_header(p, "ann-blob"),
        format!("object {blob_oid}\ntype blob")
    );

    // Signed tree tag (TC-2961 / t7004#124) + `tag -v`.
    assert_cli_success(
        &run_libra_command(
            &["tag", "-s", "-m", "signed tree", "sig-tree", "HEAD^{tree}"],
            p,
        ),
        "tag -s sig-tree HEAD^{tree}",
    );
    assert_eq!(
        tag_object_header(p, "sig-tree"),
        format!("object {tree_oid}\ntype tree")
    );
    let verify_tree = run_libra_command(&["tag", "-v", "sig-tree"], p);
    assert_cli_success(&verify_tree, "tag -v sig-tree");
    assert_eq!(
        String::from_utf8_lossy(&verify_tree.stdout),
        "Good signature for tag 'sig-tree'\n"
    );

    // Signed blob tag (TC-2962 / t7004#125) + `tag -v`.
    assert_cli_success(
        &run_libra_command(
            &[
                "tag",
                "-s",
                "-m",
                "signed blob",
                "sig-blob",
                "HEAD:file.txt",
            ],
            p,
        ),
        "tag -s sig-blob HEAD:file.txt",
    );
    assert_eq!(
        tag_object_header(p, "sig-blob"),
        format!("object {blob_oid}\ntype blob")
    );
    let verify_blob = run_libra_command(&["tag", "-v", "sig-blob"], p);
    assert_cli_success(&verify_blob, "tag -v sig-blob");
    assert_eq!(
        String::from_utf8_lossy(&verify_blob.stdout),
        "Good signature for tag 'sig-blob'\n"
    );
}

/// RBT-13 AC3 & AC5: list, `-n`, `--format`, `--sort`, `--points-at`,
/// `--contains`/`--no-contains`/`--merged`/`--no-merged`, `-d`, `--create-reflog`,
/// and `show-ref`/`for-each-ref`/`rev-list --objects` interoperability for
/// blob and tree tags.
#[test]
fn tag_target_non_commit_list_filters_delete_and_plumbing_interop() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let tree_oid = tag_rev_parse(p, "HEAD^{tree}");
    let blob_oid = tag_rev_parse(p, "HEAD:file.txt");

    assert_cli_success(
        &run_libra_command(&["tag", "--create-reflog", "lw-blob", "HEAD:file.txt"], p),
        "tag lw-blob",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "--create-reflog", "lw-tree", "HEAD^{tree}"], p),
        "tag lw-tree",
    );
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "blob note", "ann-blob", "HEAD:file.txt"],
            p,
        ),
        "tag -a ann-blob",
    );
    assert_cli_success(
        &run_libra_command(
            &["tag", "-a", "-m", "tree note", "ann-tree", "HEAD^{tree}"],
            p,
        ),
        "tag -a ann-tree",
    );

    // Default listing and `-n` include all blob/tree tags cleanly.
    let list_n = run_libra_command(&["tag", "-n"], p);
    assert_cli_success(&list_n, "tag -n");
    let list_n_text = String::from_utf8_lossy(&list_n.stdout);
    assert!(list_n_text.contains("ann-blob"), "{list_n_text}");
    assert!(list_n_text.contains("blob note"), "{list_n_text}");
    assert!(list_n_text.contains("ann-tree"), "{list_n_text}");
    assert!(list_n_text.contains("tree note"), "{list_n_text}");
    assert!(list_n_text.contains("lw-blob"), "{list_n_text}");
    assert!(list_n_text.contains("lw-tree"), "{list_n_text}");

    // `--format` and `--sort=objecttype` report exact object types.
    let fmt = run_libra_command(
        &[
            "tag",
            "-l",
            "--sort=objecttype",
            "--format=%(refname:short) %(objecttype) %(objectname)",
            "lw-*",
            "ann-*",
        ],
        p,
    );
    assert_cli_success(&fmt, "tag --format --sort=objecttype");
    let fmt_text = String::from_utf8_lossy(&fmt.stdout);
    assert!(
        fmt_text.contains(&format!("lw-blob blob {blob_oid}")),
        "{fmt_text}"
    );
    assert!(
        fmt_text.contains(&format!("lw-tree tree {tree_oid}")),
        "{fmt_text}"
    );
    assert!(fmt_text.contains("ann-blob tag "), "{fmt_text}");
    assert!(fmt_text.contains("ann-tree tag "), "{fmt_text}");

    // `--points-at` matches both lightweight and annotated tags pointing at the
    // blob or tree.
    let pa_blob = run_libra_command(&["tag", "--points-at", "HEAD:file.txt"], p);
    assert_cli_success(&pa_blob, "tag --points-at HEAD:file.txt");
    assert_eq!(
        String::from_utf8_lossy(&pa_blob.stdout),
        "ann-blob\nlw-blob\n"
    );

    let pa_tree = run_libra_command(&["tag", "--points-at", "HEAD^{tree}"], p);
    assert_cli_success(&pa_tree, "tag --points-at HEAD^{tree}");
    assert_eq!(
        String::from_utf8_lossy(&pa_tree.stdout),
        "ann-tree\nlw-tree\n"
    );

    // Commit reachability filters exclude blob/tree tags cleanly without error.
    for filter_flag in ["--contains", "--no-contains", "--merged", "--no-merged"] {
        let filtered = run_libra_command(&["tag", filter_flag, "HEAD"], p);
        assert_cli_success(&filtered, filter_flag);
        let text = String::from_utf8_lossy(&filtered.stdout);
        for non_commit_tag in ["lw-blob", "lw-tree", "ann-blob", "ann-tree"] {
            assert!(
                !text.lines().any(|line| line == non_commit_tag),
                "{filter_flag} must exclude {non_commit_tag}, got:\n{text}"
            );
        }
    }

    // Plumbing interop: `show-ref -d --tags`, `for-each-ref refs/tags`, and
    // `rev-list --objects ann-tree` (TC-3507) all succeed cleanly.
    let show_ref = run_libra_command(&["show-ref", "-d", "--tags"], p);
    assert_cli_success(&show_ref, "show-ref -d --tags");
    let show_ref_text = String::from_utf8_lossy(&show_ref.stdout);
    assert!(
        show_ref_text.contains(&format!("{blob_oid} refs/tags/lw-blob\n")),
        "{show_ref_text}"
    );
    assert!(
        show_ref_text.contains(&format!("{blob_oid} refs/tags/ann-blob^{{}}\n")),
        "{show_ref_text}"
    );
    assert!(
        show_ref_text.contains(&format!("{tree_oid} refs/tags/ann-tree^{{}}\n")),
        "{show_ref_text}"
    );

    let fer = run_libra_command(
        &[
            "for-each-ref",
            "--format=%(objectname) %(objecttype) %(refname)",
            "refs/tags",
        ],
        p,
    );
    assert_cli_success(&fer, "for-each-ref refs/tags");
    let fer_text = String::from_utf8_lossy(&fer.stdout);
    assert!(
        fer_text.contains(&format!("{blob_oid} blob refs/tags/lw-blob\n")),
        "{fer_text}"
    );
    assert!(
        fer_text.contains(&format!("{tree_oid} tree refs/tags/lw-tree\n")),
        "{fer_text}"
    );

    let fer_deref = run_libra_command(
        &[
            "for-each-ref",
            "--format=%(refname:short) %(*objecttype)",
            "refs/tags",
        ],
        p,
    );
    assert_cli_success(&fer_deref, "for-each-ref *objecttype");
    let fer_deref_text = String::from_utf8_lossy(&fer_deref.stdout);
    assert!(
        fer_deref_text.contains("ann-blob blob\n"),
        "{fer_deref_text}"
    );
    assert!(
        fer_deref_text.contains("ann-tree tree\n"),
        "{fer_deref_text}"
    );

    let rev_list = run_libra_command(&["rev-list", "--objects", "ann-tree"], p);
    assert_cli_success(&rev_list, "rev-list --objects ann-tree");
    let rev_list_text = String::from_utf8_lossy(&rev_list.stdout);
    assert!(rev_list_text.contains(&tree_oid), "{rev_list_text}");
    assert!(rev_list_text.contains(&blob_oid), "{rev_list_text}");

    // Deletion works cleanly for lightweight and annotated blob/tree tags.
    let del = run_libra_command(
        &["tag", "-d", "lw-blob", "lw-tree", "ann-blob", "ann-tree"],
        p,
    );
    assert_cli_success(&del, "tag -d non-commit tags");
    let after = run_libra_command(&["tag", "-l", "lw-*", "ann-*"], p);
    assert_cli_success(&after, "tag -l after delete");
    assert!(after.stdout.is_empty());
}

// G69–G84: E3 — `<commit>` outside create mode, and a third positional.
// (Delete-mode and verify-mode extra positional tests were removed in TG-06 /
// TG-07 when `-d` and `-v` began accepting multiple tag names.)

// G85–G89: E4 — `<commit>` through an unborn HEAD.
#[test]
fn tag_target_unborn_head_e4_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let out = run_libra_command(&["tag", "t", "HEAD"], p);
    assert_eq!(error_human(&out.stderr), "fatal: Cannot create tag: HEAD does not point to a commit\nError-Code: LBR-REPO-003\n\nHint: create a commit first before tagging HEAD.\n".to_string());
}

#[test]
fn tag_target_unborn_head_e4_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let out = run_libra_command(&["--json", "tag", "t", "HEAD"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-REPO-003".to_string(),
            128,
            "Cannot create tag: HEAD does not point to a commit".to_string()
        )
    );
}

#[test]
fn tag_target_unborn_head_e4_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let out = run_libra_command(&["--machine", "tag", "t", "HEAD"], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-REPO-003".to_string(),
            128,
            "Cannot create tag: HEAD does not point to a commit".to_string()
        )
    );
}

#[test]
fn tag_target_unborn_head_e4_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let out = run_libra_command(&["tag", "t", "HEAD"], p);
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn tag_target_unborn_head_e4_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(
        &run_libra_command(&["switch", "--orphan", "orphan"], p),
        "switch --orphan orphan",
    );
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "t", "HEAD"], p);
    assert_eq!(tag_write_snapshot(p), before);
}

// G90–G98: E5 — corrupt tag chain, and a read failure via the failpoint.
#[test]
fn tag_target_corrupt_chain_e5_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", fx.x_broken.as_str()], p);
    assert_eq!(
        error_human(&out.stderr),
        format!(
            "fatal: failed to resolve '{x}': its object graph is corrupt or incomplete\nError-Code: LBR-REPO-002\n\nHint: run 'libra fsck' to inspect missing objects.\n",
            x = fx.x_broken
        )
    );
}

#[test]
fn tag_target_corrupt_chain_e5_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--json", "tag", "t", fx.x_broken.as_str()], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-REPO-002".to_string(),
            128,
            format!(
                "failed to resolve '{x}': its object graph is corrupt or incomplete",
                x = fx.x_broken
            )
        )
    );
}

#[test]
fn tag_target_corrupt_chain_e5_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["--machine", "tag", "t", fx.x_broken.as_str()], p);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-REPO-002".to_string(),
            128,
            format!(
                "failed to resolve '{x}': its object graph is corrupt or incomplete",
                x = fx.x_broken
            )
        )
    );
}

#[test]
fn tag_target_corrupt_chain_e5_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "t", fx.x_broken.as_str()], p);
    assert_eq!(out.status.code(), Some(128));
}

#[test]
fn tag_target_corrupt_chain_e5_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "t", fx.x_broken.as_str()], p);
    assert_eq!(tag_write_snapshot(p), before);
}

#[test]
fn tag_target_read_failure_e5_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command_with_env(&["tag", "t", "side"], p, TARGET_READ_FAILPOINT);
    assert_eq!(error_human(&out.stderr), "fatal: failed to resolve 'side': the object store could not be read\nError-Code: LBR-IO-001\n\nHint: check that the repository is readable and retry.\n".to_string());
}

#[test]
fn tag_target_read_failure_e5_json() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command_with_env(&["--json", "tag", "t", "side"], p, TARGET_READ_FAILPOINT);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-IO-001".to_string(),
            128,
            "failed to resolve 'side': the object store could not be read".to_string()
        )
    );
}

#[test]
fn tag_target_read_failure_e5_machine() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out =
        run_libra_command_with_env(&["--machine", "tag", "t", "side"], p, TARGET_READ_FAILPOINT);
    assert_eq!(
        error_triple(&out.stderr),
        (
            "LBR-IO-001".to_string(),
            128,
            "failed to resolve 'side': the object store could not be read".to_string()
        )
    );
}

#[test]
fn tag_target_read_failure_e5_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command_with_env(&["tag", "t", "side"], p, TARGET_READ_FAILPOINT);
    assert_eq!(out.status.code(), Some(128));
}

// G99–G108: ordering and zero-write guarantees (`-f` / `-F` with an invalid
// target, read failure, and E3 misuse inside a repository).
#[test]
fn tag_target_force_invalid_target_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "t"], p), "tag t");
    let out = run_libra_command(&["tag", "-f", "t", "nope"], p);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn tag_target_force_invalid_target_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    assert_cli_success(&run_libra_command(&["tag", "t"], p), "tag t");
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "-f", "t", "nope"], p);
    assert_eq!(tag_write_snapshot(p), before);
}

#[test]
fn tag_target_file_message_invalid_target_exit_code() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "-F", "missing.txt", "t", "nope"], p);
    assert_eq!(out.status.code(), Some(129));
}

#[test]
fn tag_target_file_message_invalid_target_human() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let out = run_libra_command(&["tag", "-F", "missing.txt", "t", "nope"], p);
    assert_eq!(
        error_human(&out.stderr),
        "fatal: Failed to resolve 'nope' as a valid ref.\nError-Code: LBR-CLI-003\n\nHint: use 'libra log --oneline' to see available commits.\n"
    );
}

#[test]
fn tag_target_file_message_invalid_target_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command(&["tag", "-F", "missing.txt", "t", "nope"], p);
    assert_eq!(tag_write_snapshot(p), before);
}

#[test]
fn tag_target_read_failure_e5_no_writes() {
    let fx = tag_target_fixture();
    let p = fx.repo.path();
    let before = tag_write_snapshot(p);
    let _out = run_libra_command_with_env(&["tag", "t", "side"], p, TARGET_READ_FAILPOINT);
    assert_eq!(tag_write_snapshot(p), before);
}

// ===========================================================================
// Issue #533 TG-01: `--points-at` repeatable, optional HEAD, unpeeled arg
// + reusable GC-TG-04/05 fixture F1, tag533_state, and tag_refusal_gates!
// ===========================================================================

fn cached_tag_fixture(name: &str, build: impl Fn() -> tempfile::TempDir) -> tempfile::TempDir {
    // All eight builders and their derived steps live in this source file.
    // Include the whole family so a base change also invalidates every child.
    fixture_cache::fixture(
        name,
        &[include_bytes!("tag_test.rs")],
        libra::storage::backend::StorageBackendKind::compiled_default(),
        build,
    )
}

fn tag533_f1() -> tempfile::TempDir {
    cached_tag_fixture("tag533_f1", build_tag533_f1)
}

fn build_tag533_f1() -> tempfile::TempDir {
    let repo = tempdir().expect("create F1 tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], root),
        "set user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], root),
        "disable vault signing",
    );

    fs::write(root.join("f"), "1\n").expect("write c1 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1.0"], root), "tag v1.0");

    fs::write(root.join("f"), "2\n").expect("write c2 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "m2", "v2.0"], root),
        "tag v2.0",
    );
    assert_cli_success(&run_libra_command(&["tag", "lw2"], root), "tag lw2");
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "nest", "nested", "v2.0"], root),
        "tag nested -> v2.0",
    );

    fs::write(root.join("f"), "3\n").expect("write c3 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], root),
        "commit c3",
    );

    fs::write(root.join("f"), "4\n").expect("write c4 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c4");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c4", "--no-verify"], root),
        "commit c4",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "m3", "v3.0"], root),
        "tag v3.0",
    );
    assert_cli_success(&run_libra_command(&["tag", "v4.0"], root), "tag v4.0");

    repo
}

#[derive(Debug, PartialEq, Eq)]
enum TagReflogSnapshot {
    Entries(Vec<(String, String, String)>),
    Failed(Option<i32>),
}

#[derive(Debug, PartialEq, Eq)]
struct Tag533State {
    refs: String,
    objects: String,
    editmsg: (bool, String),
    reflogs: Vec<(String, TagReflogSnapshot)>,
}

fn tag533_sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn tag533_state(repo: &Path, extra_tags: &[&str]) -> Tag533State {
    let refs = libra_stdout(&["show-ref"], repo);
    let objects = libra_stdout(&["cat-file", "--batch-check", "--batch-all-objects"], repo);
    let editmsg_path = repo.join(".libra/TAG_EDITMSG");
    let editmsg = match fs::read(&editmsg_path) {
        Ok(bytes) => (true, tag533_sha256_hex(&bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (false, String::new()),
        Err(err) => panic!("failed to read {}: {err}", editmsg_path.display()),
    };

    let mut tag_names: std::collections::BTreeSet<String> = refs
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1))
        .filter_map(|name| name.strip_prefix("refs/tags/"))
        .map(ToString::to_string)
        .collect();
    for extra in extra_tags {
        tag_names.insert((*extra).to_string());
    }

    let mut reflogs = Vec::with_capacity(tag_names.len());
    for name in tag_names {
        let ref_spec = format!("refs/tags/{name}");
        let out = run_libra_command(&["--json", "reflog", "show", &ref_spec], repo);
        let snap = if out.status.success() {
            let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse reflog json");
            let entries = parsed["data"]["entries"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .map(|e| {
                            (
                                e["old_oid"].as_str().unwrap_or("").to_string(),
                                e["new_oid"].as_str().unwrap_or("").to_string(),
                                e["summary"].as_str().unwrap_or("").to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();
            TagReflogSnapshot::Entries(entries)
        } else {
            TagReflogSnapshot::Failed(out.status.code())
        };
        reflogs.push((name, snap));
    }

    Tag533State {
        refs,
        objects,
        editmsg,
        reflogs,
    }
}

fn tag533_run(repo: &Path, argv: &[&str], envs: &[(&str, &str)]) -> Output {
    if envs.is_empty() {
        run_libra_command(argv, repo)
    } else {
        run_libra_command_with_env(argv, repo, envs)
    }
}

fn tag533_f_target() -> tempfile::TempDir {
    tag_target_fixture().repo
}

fn tag533_f_broken_chain() -> tempfile::TempDir {
    tag_chain_fixture(true).repo
}

macro_rules! tag_refusal_gates {
    (
        U
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_state:ident, $f_sentinel:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr,
        argv = $argv:expr,
        extra_tags = $extra:expr,
        msg = $msg:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_msg() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().next().unwrap_or(""),
                format!("fatal: {}", $msg),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().nth(1).unwrap_or(""),
                "Error-Code: LBR-CLI-002",
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_state() {
            let repo = $fixture();
            let before = tag533_state(repo.path(), $extra);
            let _ = tag533_run(repo.path(), $argv, &[]);
            let after = tag533_state(repo.path(), $extra);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_sentinel() {
            let repo = $fixture();
            fs::write(repo.path().join(".libra/TAG_EDITMSG"), "sentinel\n")
                .expect("write TAG_EDITMSG sentinel");
            let before = tag533_state(repo.path(), $extra);
            let _ = tag533_run(repo.path(), $argv, &[]);
            let after = tag533_state(repo.path(), $extra);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let repo = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: Value = serde_json::from_str(&stderr).expect("parse --json stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: Value = serde_json::from_str(line).expect("parse --machine stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }
    };
    (
        M
        $f_msg:ident, $f_code:ident, $f_exit:ident, $f_stdout:ident,
        $f_state:ident, $f_sentinel:ident, $f_json:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr,
        argv = $argv:expr,
        extra_tags = $extra:expr,
        msg = $msg:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_msg() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().next().unwrap_or(""),
                format!("error: {}", $msg),
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().nth(1).unwrap_or(""),
                "Error-Code: LBR-CLI-003",
                "stderr={stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_state() {
            let repo = $fixture();
            let before = tag533_state(repo.path(), $extra);
            let _ = tag533_run(repo.path(), $argv, &[]);
            let after = tag533_state(repo.path(), $extra);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_sentinel() {
            let repo = $fixture();
            fs::write(repo.path().join(".libra/TAG_EDITMSG"), "sentinel\n")
                .expect("write TAG_EDITMSG sentinel");
            let before = tag533_state(repo.path(), $extra);
            let _ = tag533_run(repo.path(), $argv, &[]);
            let after = tag533_state(repo.path(), $extra);
            assert_eq!(before, after);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let repo = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: Value = serde_json::from_str(&stderr).expect("parse --json stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-003",
                "category": "cli",
                "exit_code": 129,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: Value = serde_json::from_str(line).expect("parse --machine stderr");
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-003",
                "category": "cli",
                "exit_code": 129,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(actual, expected);
        }
    };
    (
        R
        $f_code:ident, $f_exit:ident, $f_stdout:ident, $f_state:ident;
        fixture = $fixture:expr,
        argv = $argv:expr,
        envs = $envs:expr,
        extra_tags = $extra:expr,
        code = $code:expr,
        exit = $exit:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, $envs);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected_line = format!("Error-Code: {}", $code);
            let matches = stderr.lines().filter(|line| *line == expected_line).count();
            assert_eq!(
                matches, 1,
                "expected exactly one '{expected_line}' line in stderr:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, $envs);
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
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, $envs);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_state() {
            let repo = $fixture();
            let before = tag533_state(repo.path(), $extra);
            let _ = tag533_run(repo.path(), $argv, $envs);
            let after = tag533_state(repo.path(), $extra);
            assert_eq!(before, after);
        }
    };
}

tag_refusal_gates!(
    M tg01_malformed__msg, tg01_malformed__code, tg01_malformed__exit, tg01_malformed__stdout,
      tg01_malformed__state, tg01_malformed__state_sentinel, tg01_malformed__json,
      tg01_malformed__machine_lines, tg01_malformed__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "--points-at", "nosuch"],
    extra_tags = &["nosuch"],
    msg = "malformed object name 'nosuch'"
);
tag_refusal_gates!(
    M tg01_hyphen_value__msg, tg01_hyphen_value__code, tg01_hyphen_value__exit, tg01_hyphen_value__stdout,
      tg01_hyphen_value__state, tg01_hyphen_value__state_sentinel, tg01_hyphen_value__json,
      tg01_hyphen_value__machine_lines, tg01_hyphen_value__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "--points-at", "-l"],
    extra_tags = &[],
    msg = "malformed object name '-l'"
);
tag_refusal_gates!(
    M tg01_empty_value__msg, tg01_empty_value__code, tg01_empty_value__exit, tg01_empty_value__stdout,
      tg01_empty_value__state, tg01_empty_value__state_sentinel, tg01_empty_value__json,
      tg01_empty_value__machine_lines, tg01_empty_value__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "--points-at="],
    extra_tags = &[],
    msg = "malformed object name ''"
);
tag_refusal_gates!(
    M tg01_second_malformed__msg, tg01_second_malformed__code, tg01_second_malformed__exit, tg01_second_malformed__stdout,
      tg01_second_malformed__state, tg01_second_malformed__state_sentinel, tg01_second_malformed__json,
      tg01_second_malformed__machine_lines, tg01_second_malformed__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "--points-at=v1.0", "--points-at=nosuch"],
    extra_tags = &["nosuch"],
    msg = "malformed object name 'nosuch'"
);

tag_refusal_gates!(
    R tg01_ambiguous__code, tg01_ambiguous__exit, tg01_ambiguous__stdout, tg01_ambiguous__state;
    fixture = tag533_f_target,
    argv = &["tag", "--points-at", "5978"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-003",
    exit = 129
);
tag_refusal_gates!(
    R tg01_read_failure__code, tg01_read_failure__exit, tg01_read_failure__stdout, tg01_read_failure__state;
    fixture = tag533_f_target,
    argv = &["tag", "--points-at", "side"],
    envs = &[("LIBRA_TEST_TAG_FAIL_TARGET_READ", "1")],
    extra_tags = &[],
    code = "LBR-IO-001",
    exit = 128
);
tag_refusal_gates!(
    R tg01_broken_chain__code, tg01_broken_chain__exit, tg01_broken_chain__stdout, tg01_broken_chain__state;
    fixture = tag533_f_broken_chain,
    argv = &["tag", "--points-at", "HEAD"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-REPO-002",
    exit = 128
);
tag_refusal_gates!(
    R tg01_contains_unchanged__code, tg01_contains_unchanged__exit, tg01_contains_unchanged__stdout, tg01_contains_unchanged__state;
    fixture = tag533_f1,
    argv = &["tag", "--contains", "nosuch"],
    envs = &[],
    extra_tags = &["nosuch"],
    code = "LBR-CLI-003",
    exit = 129
);
tag_refusal_gates!(
    R tg01_no_contains_unchanged__code, tg01_no_contains_unchanged__exit, tg01_no_contains_unchanged__stdout, tg01_no_contains_unchanged__state;
    fixture = tag533_f1,
    argv = &["tag", "--no-contains", "nosuch"],
    envs = &[],
    extra_tags = &["nosuch"],
    code = "LBR-CLI-003",
    exit = 129
);
tag_refusal_gates!(
    R tg01_merged_unchanged__code, tg01_merged_unchanged__exit, tg01_merged_unchanged__stdout, tg01_merged_unchanged__state;
    fixture = tag533_f1,
    argv = &["tag", "--merged", "nosuch"],
    envs = &[],
    extra_tags = &["nosuch"],
    code = "LBR-CLI-003",
    exit = 129
);
tag_refusal_gates!(
    R tg01_no_merged_unchanged__code, tg01_no_merged_unchanged__exit, tg01_no_merged_unchanged__stdout, tg01_no_merged_unchanged__state;
    fixture = tag533_f1,
    argv = &["tag", "--no-merged", "nosuch"],
    envs = &[],
    extra_tags = &["nosuch"],
    code = "LBR-CLI-003",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg01_contains_unchanged__msg() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--contains", "nosuch"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: not a valid object name: 'nosuch'",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg01_no_contains_unchanged__msg() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--no-contains", "nosuch"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: not a valid object name: 'nosuch'",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg01_merged_unchanged__msg() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--merged", "nosuch"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: not a valid object name: 'nosuch'",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg01_no_merged_unchanged__msg() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--no-merged", "nosuch"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: not a valid object name: 'nosuch'",
        "stderr={stderr}"
    );
}

#[test]
fn tg01_multi_or() {
    let repo = tag533_f1();
    let out = run_libra_command(
        &["tag", "--points-at=v2.0", "--points-at=v3.0"],
        repo.path(),
    );
    assert_cli_success(&out, "tag --points-at=v2.0 --points-at=v3.0");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nested\nv2.0\nv3.0\n");
}

#[test]
fn tg01_bare_is_head() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at"], repo.path());
    assert_cli_success(&out, "tag --points-at");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v3.0\nv4.0\n");
}

#[test]
fn tg01_bare_after_list() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "--points-at"], repo.path());
    assert_cli_success(&out, "tag -l --points-at");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v3.0\nv4.0\n");
}

#[test]
fn tg01_arg_not_peeled() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at", "v2.0"], repo.path());
    assert_cli_success(&out, "tag --points-at v2.0");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nested\nv2.0\n");
}

#[test]
fn tg01_nested_only() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at", "nested"], repo.path());
    assert_cli_success(&out, "tag --points-at nested");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nested\n");
}

#[test]
fn tg01_commit_matches_chain() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at", "HEAD~2"], repo.path());
    assert_cli_success(&out, "tag --points-at HEAD~2");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "lw2\nnested\nv2.0\n");
}

#[test]
fn tg01_tree_object() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at", "HEAD^{tree}"], repo.path());
    assert_cli_success(&out, "tag --points-at HEAD^{tree}");
    assert!(out.stdout.is_empty(), "expected 0-byte stdout");
}

#[test]
fn tg01_or_with_pattern() {
    let repo = tag533_f1();
    let out = run_libra_command(
        &["tag", "--points-at=v1.0", "--points-at=HEAD~2", "v*"],
        repo.path(),
    );
    assert_cli_success(&out, "tag --points-at=v1.0 --points-at=HEAD~2 v*");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v1.0\nv2.0\n");
}

#[test]
fn tg01_tree_matches() {
    let fx = tag_chain_fixture(false);
    let out = run_libra_command(&["tag", "--points-at", "HEAD^{tree}"], fx.repo.path());
    assert_cli_success(&out, "tag --points-at HEAD^{tree} on chain fixture");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "atree\nttree\n");
}

#[test]
fn tg01_blob_matches() {
    let fx = tag_chain_fixture(false);
    let out = run_libra_command(&["tag", "--points-at", "HEAD:file.txt"], fx.repo.path());
    assert_cli_success(&out, "tag --points-at HEAD:file.txt on chain fixture");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ablob\ntblob\n");
}

#[test]
fn tg01_tag_object_matches() {
    let fx = tag_chain_fixture(false);
    let out = run_libra_command(&["tag", "--points-at", "ann"], fx.repo.path());
    assert_cli_success(&out, "tag --points-at ann on chain fixture");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ann\nouter\n");
}

#[test]
fn tg01_json_names() {
    let repo = tag533_f1();
    let out = run_libra_command(
        &["--json", "tag", "--points-at=v2.0", "--points-at=v3.0"],
        repo.path(),
    );
    assert_cli_success(&out, "--json tag --points-at=v2.0 --points-at=v3.0");
    assert_eq!(
        tag_envelope_names(&out.stdout),
        vec!["nested", "v2.0", "v3.0"]
    );
}

// ===========================================================================
// Issue #533 TG-02: positional argument model (multiple patterns + too many arguments)
// ===========================================================================

tag_refusal_gates!(
    U tg02_too_many__msg, tg02_too_many__code, tg02_too_many__exit, tg02_too_many__stdout,
      tg02_too_many__state, tg02_too_many__state_sentinel, tg02_too_many__json,
      tg02_too_many__machine_lines, tg02_too_many__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "t1", "HEAD", "extra"],
    extra_tags = &["t1"],
    msg = "too many arguments"
);

tag_refusal_gates!(
    U tg02_too_many_annotated__msg, tg02_too_many_annotated__code, tg02_too_many_annotated__exit,
      tg02_too_many_annotated__stdout, tg02_too_many_annotated__state,
      tg02_too_many_annotated__state_sentinel, tg02_too_many_annotated__json,
      tg02_too_many_annotated__machine_lines, tg02_too_many_annotated__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-m", "m", "t1", "HEAD", "extra"],
    extra_tags = &["t1"],
    msg = "too many arguments"
);

#[test]
fn tg02_patterns_or() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "v1*", "v2*"], repo.path());
    assert_cli_success(&out, "tag -l 'v1*' 'v2*'");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v1.0\nv2.0\n");
}

#[test]
fn tg02_list_repeated() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "v1*", "-l", "v2*"], repo.path());
    assert_cli_success(&out, "tag -l 'v1*' -l 'v2*'");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v1.0\nv2.0\n");
}

#[test]
fn tg02_list_twice() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "-l"], repo.path());
    assert_cli_success(&out, "tag -l -l");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "lw2\nnested\nv1.0\nv2.0\nv3.0\nv4.0\n"
    );
}

#[test]
fn tg02_exact_names() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "v1.0", "nested"], repo.path());
    assert_cli_success(&out, "tag -l v1.0 nested");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "nested\nv1.0\n");
}

#[test]
fn tg02_nomatch_pattern() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-l", "v1*", "nomatch"], repo.path());
    assert_cli_success(&out, "tag -l 'v1*' nomatch");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v1.0\n");
}

#[test]
fn tg02_filter_patterns() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--points-at", "HEAD", "v3*", "v4*"], repo.path());
    assert_cli_success(&out, "tag --points-at HEAD 'v3*' 'v4*'");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "v3.0\nv4.0\n");
}

#[test]
fn tg02_create_target() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "t2", "HEAD~1"], repo.path());
    assert_cli_success(&out, "tag t2 HEAD~1");
    let t2 = run_libra_command(&["rev-parse", "t2"], repo.path());
    assert_cli_success(&t2, "rev-parse t2");
    let expected = run_libra_command(&["rev-parse", "HEAD~1"], repo.path());
    assert_cli_success(&expected, "rev-parse HEAD~1");
    assert_eq!(
        String::from_utf8_lossy(&t2.stdout),
        String::from_utf8_lossy(&expected.stdout)
    );
}

#[test]
fn tg02_json_patterns() {
    let repo = tag533_f1();
    let out = run_libra_command(&["--json", "tag", "-l", "v1*", "v2*"], repo.path());
    assert_cli_success(&out, "--json tag -l 'v1*' 'v2*'");
    assert_eq!(tag_envelope_names(&out.stdout), vec!["v1.0", "v2.0"]);
}

// ===========================================================================
// Issue #533 TG-03: `-n[<num>]` & Git 15-col list line format
// ===========================================================================

fn tag533_fn() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fn", build_tag533_fn)
}

fn build_tag533_fn() -> tempfile::TempDir {
    let repo = build_tag533_f1();
    let root = repo.path();

    let msg_file = root.join(".multi_msg");
    fs::write(&msg_file, "line1\n\nline2\nline3\n").expect("write multi msg");
    let msg_file_s = msg_file.to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(&["tag", "-F", &msg_file_s, "multi"], root),
        "tag -F multi",
    );
    fs::remove_file(&msg_file).expect("cleanup multi msg");

    assert_cli_success(
        &run_libra_command(&["tag", "-m", "", "emptymsg"], root),
        "tag -m '' emptymsg",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "a-very-long-tag-name-xyz"], root),
        "tag a-very-long-tag-name-xyz",
    );

    fs::write(root.join("f"), "5\n").expect("write c5 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c5");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "subj\n\nbody1\nbody2", "--no-verify"],
            root,
        ),
        "commit c5",
    );
    assert_cli_success(&run_libra_command(&["tag", "lwmulti"], root), "tag lwmulti");

    repo
}

#[test]
fn tg03_n3_matrix() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "-n3", "-l"], repo.path());
    assert_cli_success(&out, "tag -n3 -l");
    let expected = concat!(
        "a-very-long-tag-name-xyz c4\n",
        "emptymsg        \n",
        "lw2             c2\n",
        "lwmulti         subj\n",
        "    \n",
        "    body1\n",
        "multi           line1\n",
        "    \n",
        "    line2\n",
        "nested          nest\n",
        "v1.0            c1\n",
        "v2.0            m2\n",
        "v3.0            m3\n",
        "v4.0            c4\n",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn tg03_bare_n() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "-n", "-l"], repo.path());
    assert_cli_success(&out, "tag -n -l");
    let expected = concat!(
        "a-very-long-tag-name-xyz c4\n",
        "emptymsg        \n",
        "lw2             c2\n",
        "lwmulti         subj\n",
        "multi           line1\n",
        "nested          nest\n",
        "v1.0            c1\n",
        "v2.0            m2\n",
        "v3.0            m3\n",
        "v4.0            c4\n",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn tg03_n_space_is_pattern() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "-n", "100"], repo.path());
    assert_cli_success(&out, "tag -n 100");
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {:?}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn tg03_n_pattern_matches() {
    let repo = tag533_fn();
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "A msg", "100"], repo.path()),
        "tag -m 'A msg' 100",
    );
    let out = run_libra_command(&["tag", "-n", "100"], repo.path());
    assert_cli_success(&out, "tag -n 100");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "100             A msg\n"
    );
}

#[test]
fn tg03_n0() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "-n0", "-l", "lwmulti"], repo.path());
    assert_cli_success(&out, "tag -n0 -l lwmulti");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "lwmulti\n");
}

#[test]
fn tg03_n999() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "-n999", "-l", "multi"], repo.path());
    assert_cli_success(&out, "tag -n999 -l multi");
    let expected = concat!(
        "multi           line1\n",
        "    \n",
        "    line2\n",
        "    line3\n",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn tg03_long_equals() {
    let repo = tag533_fn();
    let out = run_libra_command(&["tag", "--n-lines=2", "-l", "multi"], repo.path());
    assert_cli_success(&out, "tag --n-lines=2 -l multi");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "multi           line1\n    \n"
    );
}

#[test]
fn tg03_signed_tag_excludes_signature() {
    let repo = tag533_fn();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], repo.path()),
        "enable vault.signing",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "signed msg", "st"], repo.path()),
        "tag -s -m 'signed msg' st",
    );
    let out = run_libra_command(&["tag", "-n5", "-l", "st"], repo.path());
    assert_cli_success(&out, "tag -n5 -l st");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "st              signed msg\n"
    );
}

#[test]
fn tg03_lightweight_on_signed_commit() {
    let repo = tag533_fn();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], repo.path()),
        "enable vault.signing",
    );
    fs::write(repo.path().join("f"), "6\n").expect("write signed commit f");
    assert_cli_success(&run_libra_command(&["add", "f"], repo.path()), "add f");
    assert_cli_success(
        &run_libra_command(
            &["commit", "-S", "-m", "signed subject", "--no-verify"],
            repo.path(),
        ),
        "commit -S",
    );
    assert_cli_success(&run_libra_command(&["tag", "lws"], repo.path()), "tag lws");
    let out = run_libra_command(&["tag", "-n2", "-l", "lws"], repo.path());
    assert_cli_success(&out, "tag -n2 -l lws");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "lws             signed subject\n"
    );
}

#[test]
fn tg03_embedded_marker_kept() {
    let repo = tag533_fn();
    let msg = "The marker -----BEGIN PGP SIGNATURE----- starts an armored signature.\nKeep this release note.";
    assert_cli_success(
        &run_libra_command(&["tag", "-m", msg, "em"], repo.path()),
        "tag -m em",
    );
    let out = run_libra_command(&["tag", "-n2", "-l", "em"], repo.path());
    assert_cli_success(&out, "tag -n2 -l em");
    let expected = concat!(
        "em              The marker -----BEGIN PGP SIGNATURE----- starts an armored signature.\n",
        "    Keep this release note.\n",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn tg03_ssh_signature_stripped() {
    let repo = tag533_fn();
    let head = tag_rev_parse(repo.path(), "HEAD");
    let body = format!(
        "object {head}\ntype commit\ntag sshsig\ntagger T <t@e> 1700000000 +0000\n\nssh msg\n-----BEGIN SSH SIGNATURE-----\nAAAA\n-----END SSH SIGNATURE-----\n"
    );
    let oid = write_tag_object(repo.path(), &body);
    inject_tag_ref(repo.path(), "sshsig", &oid);

    let out = run_libra_command(&["tag", "-n5", "-l", "sshsig"], repo.path());
    assert_cli_success(&out, "tag -n5 -l sshsig");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "sshsig          ssh msg\n"
    );
}

#[test]
fn tg03_json_message_unchanged() {
    let repo = tag533_fn();
    let out = run_libra_command(&["--json", "tag", "-n3", "-l", "multi"], repo.path());
    assert_cli_success(&out, "--json tag -n3 -l multi");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["tags"][0]["message"].as_str(),
        Some("line1\nline2\nline3")
    );
}

// ===========================================================================
// Issue #533 TG-04: `-i` / `--ignore-case`
// ===========================================================================

fn tag533_fcase() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fcase", build_tag533_fcase)
}

fn build_tag533_fcase() -> tempfile::TempDir {
    let repo = tempdir().expect("create Fcase tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], root),
        "set user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], root),
        "disable vault signing",
    );
    fs::write(root.join("f"), "1\n").expect("write c1 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    for name in ["initial", "tag-one", "TAG-two"] {
        assert_cli_success(
            &run_libra_command(&["tag", name], root),
            &format!("tag {name}"),
        );
    }
    repo
}

#[test]
fn tg04_list_icase_sorted() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-l", "-i"], repo.path());
    assert_cli_success(&out, "tag -l -i");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "initial\ntag-one\nTAG-two\n"
    );
}

#[test]
fn tg04_pattern_icase() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-l", "--ignore-case", "TAG*"], repo.path());
    assert_cli_success(&out, "tag -l --ignore-case 'TAG*'");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "tag-one\nTAG-two\n");
}

#[test]
fn tg04_reverse_icase() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-l", "-i", "--sort=-refname"], repo.path());
    assert_cli_success(&out, "tag -l -i --sort=-refname");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "TAG-two\ntag-one\ninitial\n"
    );
}

#[test]
fn tg04_multi_pattern_icase() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-l", "-i", "TAG-ONE", "nomatch"], repo.path());
    assert_cli_success(&out, "tag -l -i 'TAG-ONE' nomatch");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "tag-one\n");
}

#[test]
fn tg04_case_sensitive_default() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-l", "TAG*"], repo.path());
    assert_cli_success(&out, "tag -l 'TAG*'");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "TAG-two\n");
}

#[test]
fn tg04_create_ignores_flag() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-i", "newname"], repo.path());
    assert_cli_success(&out, "tag -i newname");
    assert_eq!(
        tag_rev_parse(repo.path(), "newname"),
        tag_rev_parse(repo.path(), "HEAD")
    );
}

#[test]
fn tg04_bare_i_lists() {
    let repo = tag533_fcase();
    let out = run_libra_command(&["tag", "-i"], repo.path());
    assert_cli_success(&out, "tag -i");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "initial\ntag-one\nTAG-two\n"
    );
}

// ---------------------------------------------------------------------------
// TG-05 (issues/533.md): list-mode detection and list-only options
// ---------------------------------------------------------------------------

tag_refusal_gates!(
    U tg05_delete_n__msg, tg05_delete_n__code, tg05_delete_n__exit, tg05_delete_n__stdout,
      tg05_delete_n__state, tg05_delete_n__state_sentinel, tg05_delete_n__json,
      tg05_delete_n__machine_lines, tg05_delete_n__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "-n2", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '-n' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_delete_contains__msg, tg05_delete_contains__code, tg05_delete_contains__exit,
      tg05_delete_contains__stdout, tg05_delete_contains__state,
      tg05_delete_contains__state_sentinel, tg05_delete_contains__json,
      tg05_delete_contains__machine_lines, tg05_delete_contains__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--contains", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--contains' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_delete_no_contains__msg, tg05_delete_no_contains__code, tg05_delete_no_contains__exit,
      tg05_delete_no_contains__stdout, tg05_delete_no_contains__state,
      tg05_delete_no_contains__state_sentinel, tg05_delete_no_contains__json,
      tg05_delete_no_contains__machine_lines, tg05_delete_no_contains__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--no-contains", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--no-contains' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_delete_points_at__msg, tg05_delete_points_at__code, tg05_delete_points_at__exit,
      tg05_delete_points_at__stdout, tg05_delete_points_at__state,
      tg05_delete_points_at__state_sentinel, tg05_delete_points_at__json,
      tg05_delete_points_at__machine_lines, tg05_delete_points_at__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--points-at", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--points-at' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_delete_merged__msg, tg05_delete_merged__code, tg05_delete_merged__exit,
      tg05_delete_merged__stdout, tg05_delete_merged__state,
      tg05_delete_merged__state_sentinel, tg05_delete_merged__json,
      tg05_delete_merged__machine_lines, tg05_delete_merged__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--merged", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--merged' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_delete_no_merged__msg, tg05_delete_no_merged__code, tg05_delete_no_merged__exit,
      tg05_delete_no_merged__stdout, tg05_delete_no_merged__state,
      tg05_delete_no_merged__state_sentinel, tg05_delete_no_merged__json,
      tg05_delete_no_merged__machine_lines, tg05_delete_no_merged__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--no-merged", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--no-merged' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_verify_points_at__msg, tg05_verify_points_at__code, tg05_verify_points_at__exit,
      tg05_verify_points_at__stdout, tg05_verify_points_at__state,
      tg05_verify_points_at__state_sentinel, tg05_verify_points_at__json,
      tg05_verify_points_at__machine_lines, tg05_verify_points_at__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-v", "--points-at", "HEAD", "v2.0"],
    extra_tags = &["v2.0"],
    msg = "the '--points-at' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_first_in_git_order__msg, tg05_first_in_git_order__code, tg05_first_in_git_order__exit,
      tg05_first_in_git_order__stdout, tg05_first_in_git_order__state,
      tg05_first_in_git_order__state_sentinel, tg05_first_in_git_order__json,
      tg05_first_in_git_order__machine_lines, tg05_first_in_git_order__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--no-merged", "HEAD", "--contains", "HEAD", "v1.0"],
    extra_tags = &["v1.0"],
    msg = "the '--contains' option is only allowed in list mode"
);
tag_refusal_gates!(
    U tg05_mode_before_object__msg, tg05_mode_before_object__code, tg05_mode_before_object__exit,
      tg05_mode_before_object__stdout, tg05_mode_before_object__state,
      tg05_mode_before_object__state_sentinel, tg05_mode_before_object__json,
      tg05_mode_before_object__machine_lines, tg05_mode_before_object__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--points-at", "nosuch", "v1.0"],
    extra_tags = &["v1.0", "nosuch"],
    msg = "the '--points-at' option is only allowed in list mode"
);

tag_refusal_gates!(
    R tg05_create_bad_sort__code, tg05_create_bad_sort__exit, tg05_create_bad_sort__stdout,
      tg05_create_bad_sort__state;
    fixture = tag533_f1,
    argv = &["tag", "--sort=bogus", "newb"],
    envs = &[],
    extra_tags = &["newb"],
    code = "LBR-CLI-002",
    exit = 129
);
tag_refusal_gates!(
    R tg05_delete_bad_sort__code, tg05_delete_bad_sort__exit, tg05_delete_bad_sort__stdout,
      tg05_delete_bad_sort__state;
    fixture = tag533_f1,
    argv = &["tag", "-d", "--sort=bogus", "v1.0"],
    envs = &[],
    extra_tags = &["v1.0"],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
fn tg05_sort_creates() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--sort=refname", "newt"], repo.path());
    assert_cli_success(&out, "tag --sort=refname newt");
    assert_eq!(
        tag_rev_parse(repo.path(), "newt"),
        tag_rev_parse(repo.path(), "HEAD")
    );
}

#[test]
fn tg05_column_creates() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--column", "newc"], repo.path());
    assert_cli_success(&out, "tag --column newc");
    assert_eq!(
        tag_rev_parse(repo.path(), "newc"),
        tag_rev_parse(repo.path(), "HEAD")
    );
}

#[test]
fn tg05_no_column_creates() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "--no-column", "newnc"], repo.path());
    assert_cli_success(&out, "tag --no-column newnc");
    assert_eq!(
        tag_rev_parse(repo.path(), "newnc"),
        tag_rev_parse(repo.path(), "HEAD")
    );
}

#[test]
fn tg05_delete_with_sort() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-d", "--sort=refname", "v1.0"], repo.path());
    assert_cli_success(&out, "tag -d --sort=refname v1.0");
    let refs = run_libra_command(&["show-ref", "--tags"], repo.path());
    assert_cli_success(&refs, "show-ref --tags");
    assert!(
        !String::from_utf8_lossy(&refs.stdout).contains("refs/tags/v1.0"),
        "refs/tags/v1.0 must be deleted"
    );
}

#[test]
fn tg05_delete_with_column() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-d", "--column", "v4.0"], repo.path());
    assert_cli_success(&out, "tag -d --column v4.0");
    let refs = run_libra_command(&["show-ref", "--tags"], repo.path());
    assert_cli_success(&refs, "show-ref --tags");
    assert!(
        !String::from_utf8_lossy(&refs.stdout).contains("refs/tags/v4.0"),
        "refs/tags/v4.0 must be deleted"
    );
}

// ===========================================================================
// Issue #533 TG-06: `-d` accepts zero or more names, batch txn delete, P-type
// ===========================================================================

fn tg06_show_ref_tag_lines(repo: &Path) -> std::collections::BTreeSet<String> {
    let out = run_libra_command(&["show-ref", "--tags"], repo);
    assert_cli_success(&out, "show-ref --tags");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn tg06_show_ref_tag_names(repo: &Path) -> std::collections::BTreeSet<String> {
    tg06_show_ref_tag_lines(repo)
        .into_iter()
        .map(|line| {
            line.split_whitespace()
                .nth(1)
                .expect("show-ref line has refname")
                .strip_prefix("refs/tags/")
                .expect("tag ref has refs/tags/ prefix")
                .to_string()
        })
        .collect()
}

fn tg06_errlines_before_code(stderr: &str) -> Vec<String> {
    stderr
        .lines()
        .take_while(|line| !line.starts_with("Error-Code:"))
        .map(str::to_string)
        .collect()
}

macro_rules! tg06_p_gates {
    (
        $f_stdout:ident, $f_errlines:ident, $f_code:ident, $f_exit:ident,
        $f_state:ident, $f_json:ident, $f_json_stdout:ident, $f_mlines:ident, $f_mjson:ident;
        argv = $argv:expr,
        code = $code:expr,
        expected_stdout = |$repo_s:ident| $expected_stdout:expr,
        expected_errlines = $expected_errlines:expr,
        removed_tags = $removed:expr,
        expected_json = |$repo_j:ident| $expected_json:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let repo = tag533_f1();
            let $repo_s = repo.path();
            let expected: String = $expected_stdout;
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_errlines() {
            let repo = tag533_f1();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual = tg06_errlines_before_code(&stderr);
            let expected: Vec<String> = $expected_errlines
                .iter()
                .map(|s: &&str| (*s).to_string())
                .collect();
            assert_eq!(actual, expected, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let repo = tag533_f1();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let target = format!("Error-Code: {}", $code);
            let count = stderr.lines().filter(|line| *line == target).count();
            assert_eq!(count, 1, "expected exactly 1 '{target}', stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let repo = tag533_f1();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(
                out.status.code(),
                Some(1),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_state() {
            let repo = tag533_f1();
            let mut expected = tg06_show_ref_tag_lines(repo.path());
            let removed: &[&str] = $removed;
            expected.retain(|line| {
                !removed
                    .iter()
                    .any(|name| line.ends_with(&format!(" refs/tags/{name}")))
            });
            let _ = tag533_run(repo.path(), $argv, &[]);
            let actual = tg06_show_ref_tag_lines(repo.path());
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let repo = tag533_f1();
            let $repo_j = repo.path();
            let expected: Value = $expected_json;
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: Value = serde_json::from_str(&stderr)
                .unwrap_or_else(|e| panic!("parse --json stderr ({e}): {stderr}"));
            assert_eq!(actual, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json_stdout() {
            let repo = tag533_f1();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte --json stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let repo = tag533_f1();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let repo = tag533_f1();
            let $repo_j = repo.path();
            let expected: Value = $expected_json;
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("parse --machine stderr ({e}): {stderr}"));
            assert_eq!(actual, expected);
        }
    };
}

tg06_p_gates!(
    tg06_partial__stdout, tg06_partial__errlines, tg06_partial__code, tg06_partial__exit,
    tg06_partial__state, tg06_partial__json, tg06_partial__json_stdout,
    tg06_partial__machine_lines, tg06_partial__machine_json;
    argv = &["tag", "-d", "v1.0", "nosuch"],
    code = "LBR-CLI-003",
    expected_stdout = |p| {
        let c1 = tag_rev_parse(p, "v1.0");
        format!("Deleted tag 'v1.0' (was {})\n", &c1[..7])
    },
    expected_errlines = &["error: tag 'nosuch' not found."],
    removed_tags = &["v1.0"],
    expected_json = |p| {
        let c1 = tag_rev_parse(p, "v1.0");
        serde_json::json!({
            "ok": false,
            "error_code": "LBR-CLI-003",
            "category": "cli",
            "exit_code": 1,
            "severity": "error",
            "message": "tag 'nosuch' not found.",
            "details": {
                "deleted": [{"name": "v1.0", "hash": c1}],
                "not_found": ["nosuch"],
                "duplicates": []
            }
        })
    }
);

tg06_p_gates!(
    tg06_two_missing__stdout, tg06_two_missing__errlines, tg06_two_missing__code,
    tg06_two_missing__exit, tg06_two_missing__state, tg06_two_missing__json,
    tg06_two_missing__json_stdout, tg06_two_missing__machine_lines, tg06_two_missing__machine_json;
    argv = &["tag", "-d", "nosuch1", "nosuch2"],
    code = "LBR-CLI-003",
    expected_stdout = |_p| String::new(),
    expected_errlines = &[
        "error: tag 'nosuch1' not found.",
        "error: tag 'nosuch2' not found.",
    ],
    removed_tags = &[],
    expected_json = |_p| {
        serde_json::json!({
            "ok": false,
            "error_code": "LBR-CLI-003",
            "category": "cli",
            "exit_code": 1,
            "severity": "error",
            "message": "tag 'nosuch2' not found.",
            "details": {
                "deleted": [],
                "not_found": ["nosuch1", "nosuch2"],
                "duplicates": []
            }
        })
    }
);

tg06_p_gates!(
    tg06_one_missing__stdout, tg06_one_missing__errlines, tg06_one_missing__code,
    tg06_one_missing__exit, tg06_one_missing__state, tg06_one_missing__json,
    tg06_one_missing__json_stdout, tg06_one_missing__machine_lines, tg06_one_missing__machine_json;
    argv = &["tag", "-d", "nosuch"],
    code = "LBR-CLI-003",
    expected_stdout = |_p| String::new(),
    expected_errlines = &["error: tag 'nosuch' not found."],
    removed_tags = &[],
    expected_json = |_p| {
        serde_json::json!({
            "ok": false,
            "error_code": "LBR-CLI-003",
            "category": "cli",
            "exit_code": 1,
            "severity": "error",
            "message": "tag 'nosuch' not found.",
            "details": {
                "deleted": [],
                "not_found": ["nosuch"],
                "duplicates": []
            }
        })
    }
);

tg06_p_gates!(
    tg06_repeated_missing__stdout, tg06_repeated_missing__errlines, tg06_repeated_missing__code,
    tg06_repeated_missing__exit, tg06_repeated_missing__state, tg06_repeated_missing__json,
    tg06_repeated_missing__json_stdout, tg06_repeated_missing__machine_lines,
    tg06_repeated_missing__machine_json;
    argv = &["tag", "-d", "nosuch", "nosuch", "v1.0"],
    code = "LBR-CLI-003",
    expected_stdout = |p| {
        let c1 = tag_rev_parse(p, "v1.0");
        format!("Deleted tag 'v1.0' (was {})\n", &c1[..7])
    },
    expected_errlines = &[
        "error: tag 'nosuch' not found.",
        "error: tag 'nosuch' not found.",
    ],
    removed_tags = &["v1.0"],
    expected_json = |p| {
        let c1 = tag_rev_parse(p, "v1.0");
        serde_json::json!({
            "ok": false,
            "error_code": "LBR-CLI-003",
            "category": "cli",
            "exit_code": 1,
            "severity": "error",
            "message": "tag 'nosuch' not found.",
            "details": {
                "deleted": [{"name": "v1.0", "hash": c1}],
                "not_found": ["nosuch", "nosuch"],
                "duplicates": []
            }
        })
    }
);

tg06_p_gates!(
    tg06_duplicate__stdout, tg06_duplicate__errlines, tg06_duplicate__code,
    tg06_duplicate__exit, tg06_duplicate__state, tg06_duplicate__json,
    tg06_duplicate__json_stdout, tg06_duplicate__machine_lines, tg06_duplicate__machine_json;
    argv = &["tag", "-d", "v1.0", "v4.0", "v1.0"],
    code = "LBR-CLI-002",
    expected_stdout = |_p| String::new(),
    expected_errlines = &[
        "error: could not delete references: multiple updates for ref 'refs/tags/v1.0' not allowed",
    ],
    removed_tags = &[],
    expected_json = |_p| {
        serde_json::json!({
            "ok": false,
            "error_code": "LBR-CLI-002",
            "category": "cli",
            "exit_code": 1,
            "severity": "error",
            "message": "could not delete references: multiple updates for ref 'refs/tags/v1.0' not allowed",
            "details": {
                "deleted": [],
                "not_found": [],
                "duplicates": ["v1.0"]
            }
        })
    }
);

const TG06_DELETE_FAILPOINT: &[(&str, &str)] = &[("LIBRA_TEST_TAG_FAIL_DELETE", "1")];

#[test]
#[allow(non_snake_case)]
fn tg06_txn_failure__msg() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-d", "v1.0", "v4.0"],
        TG06_DELETE_FAILPOINT,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = stderr.lines().next().unwrap_or("");
    assert!(
        first.contains("LIBRA_TEST_TAG_FAIL_DELETE failpoint"),
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg06_txn_failure__code() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-d", "v1.0", "v4.0"],
        TG06_DELETE_FAILPOINT,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-002")
            .count(),
        1,
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg06_txn_failure__exit() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-d", "v1.0", "v4.0"],
        TG06_DELETE_FAILPOINT,
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg06_txn_failure__stdout() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-d", "v1.0", "v4.0"],
        TG06_DELETE_FAILPOINT,
    );
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout on txn failure, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg06_txn_failure__state() {
    let repo = tag533_f1();
    let before = tg06_show_ref_tag_lines(repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "-d", "v1.0", "v4.0"],
        TG06_DELETE_FAILPOINT,
    );
    let after = tg06_show_ref_tag_lines(repo.path());
    assert_eq!(after, before);
}

#[test]
fn tg06_none() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-d"], repo.path());
    assert_cli_success(&out, "tag -d (no names)");
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn tg06_none_state() {
    let repo = tag533_f1();
    let before = tag533_state(repo.path(), &[]);
    let out = run_libra_command(&["tag", "-d"], repo.path());
    assert_cli_success(&out, "tag -d (no names)");
    let after = tag533_state(repo.path(), &[]);
    assert_eq!(before, after);
}

#[test]
fn tg06_two() {
    let repo = tag533_f1();
    let c1 = tag_rev_parse(repo.path(), "v1.0");
    let c4 = tag_rev_parse(repo.path(), "v4.0");
    let out = run_libra_command(&["tag", "-d", "v1.0", "v4.0"], repo.path());
    assert_cli_success(&out, "tag -d v1.0 v4.0");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "Deleted tag 'v1.0' (was {})\nDeleted tag 'v4.0' (was {})\n",
            &c1[..7],
            &c4[..7]
        )
    );
}

#[test]
fn tg06_two_state() {
    let repo = tag533_f1();
    let out = run_libra_command(&["tag", "-d", "v1.0", "v4.0"], repo.path());
    assert_cli_success(&out, "tag -d v1.0 v4.0");
    let expected: std::collections::BTreeSet<String> = ["lw2", "nested", "v2.0", "v3.0"]
        .into_iter()
        .map(str::to_string)
        .collect();
    assert_eq!(tg06_show_ref_tag_names(repo.path()), expected);
}

#[test]
fn tg06_json_two() {
    let repo = tag533_f1();
    let c1 = tag_rev_parse(repo.path(), "v1.0");
    let c4 = tag_rev_parse(repo.path(), "v4.0");
    let out = run_libra_command(&["--json", "tag", "-d", "v1.0", "v4.0"], repo.path());
    assert_cli_success(&out, "--json tag -d v1.0 v4.0");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "delete",
            "tags": [
                {"name": "v1.0", "hash": c1},
                {"name": "v4.0", "hash": c4}
            ]
        })
    );
}

#[test]
fn tg06_json_one() {
    let repo = tag533_f1();
    let c1 = tag_rev_parse(repo.path(), "v1.0");
    let out = run_libra_command(&["--json", "tag", "-d", "v1.0"], repo.path());
    assert_cli_success(&out, "--json tag -d v1.0");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "delete",
            "name": "v1.0",
            "hash": c1,
            "tags": [
                {"name": "v1.0", "hash": c1}
            ]
        })
    );
}

#[test]
fn tg06_json_none() {
    let repo = tag533_f1();
    let out = run_libra_command(&["--json", "tag", "-d"], repo.path());
    assert_cli_success(&out, "--json tag -d");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "delete",
            "tags": []
        })
    );
}

// ===========================================================================
// Issue #533 TG-07: `-v` accepts zero or more names, P-type partial failure
// ===========================================================================

fn tag533_fsig() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fsig", build_tag533_fsig)
}

fn build_tag533_fsig() -> tempfile::TempDir {
    let repo = build_tag533_f1();
    let root = repo.path();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], root),
        "enable vault.signing for Fsig",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "s1", "sg1"], root),
        "tag -s -m s1 sg1",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "s2", "sg2"], root),
        "tag -s -m s2 sg2",
    );
    repo
}

fn tag533_fsig_with_bad() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fsig_with_bad", build_tag533_fsig_with_bad)
}

fn build_tag533_fsig_with_bad() -> tempfile::TempDir {
    let repo = build_tag533_fsig();
    let root = repo.path();
    let raw = libra_stdout(&["cat-file", "-p", "sg1"], root);
    let tampered =
        raw.replacen("\n\ns1\n", "\n\ns1x\n", 1)
            .replacen("\n\ns1\r\n", "\n\ns1x\r\n", 1);
    assert_ne!(
        tampered, raw,
        "expected sg1 tag body to contain message line 's1': {raw}"
    );
    let bad_oid = write_tag_object(root, &tampered);
    inject_tag_ref(root, "bad", &bad_oid);
    repo
}

macro_rules! verify_p_gates {
    (
        $f_stdout:ident, $f_errlines:ident, $f_code:ident, $f_exit:ident,
        $f_state:ident, $f_json:ident, $f_json_stdout:ident, $f_mlines:ident, $f_mjson:ident;
        fixture = $fixture:expr,
        argv = $argv:expr,
        extra_tags = $extra_tags:expr,
        code = $code:expr,
        expected_stdout = $expected_stdout:expr,
        expected_errlines = $expected_errlines:expr,
        expected_json = $expected_json:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $f_stdout() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(String::from_utf8_lossy(&out.stdout), $expected_stdout);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_errlines() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual = tg06_errlines_before_code(&stderr);
            let expected: Vec<String> = $expected_errlines
                .iter()
                .map(|s: &&str| (*s).to_string())
                .collect();
            assert_eq!(actual, expected, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_code() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let target = format!("Error-Code: {}", $code);
            let count = stderr.lines().filter(|line| *line == target).count();
            assert_eq!(count, 1, "expected exactly 1 '{target}', stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_exit() {
            let repo = $fixture();
            let out = tag533_run(repo.path(), $argv, &[]);
            assert_eq!(
                out.status.code(),
                Some(1),
                "stderr={}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_state() {
            let repo = $fixture();
            let before = tag533_state(repo.path(), $extra_tags);
            let _ = tag533_run(repo.path(), $argv, &[]);
            let after = tag533_state(repo.path(), $extra_tags);
            assert_eq!(after, before);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json() {
            let repo = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let actual: Value = serde_json::from_str(&stderr)
                .unwrap_or_else(|e| panic!("parse --json stderr ({e}): {stderr}"));
            assert_eq!(actual, $expected_json);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_json_stdout() {
            let repo = $fixture();
            let mut argv = vec!["--json"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte --json stdout, got: {}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mlines() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(stderr.lines().count(), 1, "stderr={stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $f_mjson() {
            let repo = $fixture();
            let mut argv = vec!["--machine"];
            argv.extend_from_slice($argv);
            let out = tag533_run(repo.path(), &argv, &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let actual: Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("parse --machine stderr ({e}): {stderr}"));
            assert_eq!(actual, $expected_json);
        }
    };
}

verify_p_gates!(
    tg07_partial_unsigned__stdout, tg07_partial_unsigned__errlines,
    tg07_partial_unsigned__code, tg07_partial_unsigned__exit,
    tg07_partial_unsigned__state, tg07_partial_unsigned__json,
    tg07_partial_unsigned__json_stdout, tg07_partial_unsigned__machine_lines,
    tg07_partial_unsigned__machine_json;
    fixture = tag533_fsig,
    argv = &["tag", "-v", "sg1", "v2.0"],
    extra_tags = &["sg1", "v2.0"],
    code = "LBR-CLI-003",
    expected_stdout = "Good signature for tag 'sg1'\n",
    expected_errlines = &["error: tag 'v2.0' is not signed"],
    expected_json = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 1,
        "severity": "error",
        "message": "tag 'v2.0' is not signed",
        "details": {
            "verified": ["sg1"],
            "failed": [
                {
                    "name": "v2.0",
                    "error_code": "LBR-CLI-003",
                    "message": "tag 'v2.0' is not signed"
                }
            ]
        }
    })
);

verify_p_gates!(
    tg07_missing_and_lightweight__stdout, tg07_missing_and_lightweight__errlines,
    tg07_missing_and_lightweight__code, tg07_missing_and_lightweight__exit,
    tg07_missing_and_lightweight__state, tg07_missing_and_lightweight__json,
    tg07_missing_and_lightweight__json_stdout, tg07_missing_and_lightweight__machine_lines,
    tg07_missing_and_lightweight__machine_json;
    fixture = tag533_fsig,
    argv = &["tag", "-v", "nosuch", "v1.0"],
    extra_tags = &["nosuch", "v1.0"],
    code = "LBR-CLI-003",
    expected_stdout = "",
    expected_errlines = &[
        "error: tag 'nosuch' not found.",
        "error: tag 'v1.0' is not an annotated tag"
    ],
    expected_json = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 1,
        "severity": "error",
        "message": "tag 'v1.0' is not an annotated tag",
        "details": {
            "verified": [],
            "failed": [
                {
                    "name": "nosuch",
                    "error_code": "LBR-CLI-003",
                    "message": "tag 'nosuch' not found."
                },
                {
                    "name": "v1.0",
                    "error_code": "LBR-CLI-003",
                    "message": "tag 'v1.0' is not an annotated tag"
                }
            ]
        }
    })
);

verify_p_gates!(
    tg07_one_missing__stdout, tg07_one_missing__errlines,
    tg07_one_missing__code, tg07_one_missing__exit,
    tg07_one_missing__state, tg07_one_missing__json,
    tg07_one_missing__json_stdout, tg07_one_missing__machine_lines,
    tg07_one_missing__machine_json;
    fixture = tag533_fsig,
    argv = &["tag", "-v", "nosuch"],
    extra_tags = &["nosuch"],
    code = "LBR-CLI-003",
    expected_stdout = "",
    expected_errlines = &["error: tag 'nosuch' not found."],
    expected_json = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 1,
        "severity": "error",
        "message": "tag 'nosuch' not found.",
        "details": {
            "verified": [],
            "failed": [
                {
                    "name": "nosuch",
                    "error_code": "LBR-CLI-003",
                    "message": "tag 'nosuch' not found."
                }
            ]
        }
    })
);

verify_p_gates!(
    tg07_bad_then_good__stdout, tg07_bad_then_good__errlines,
    tg07_bad_then_good__code, tg07_bad_then_good__exit,
    tg07_bad_then_good__state, tg07_bad_then_good__json,
    tg07_bad_then_good__json_stdout, tg07_bad_then_good__machine_lines,
    tg07_bad_then_good__machine_json;
    fixture = tag533_fsig_with_bad,
    argv = &["tag", "-v", "bad", "sg2"],
    extra_tags = &["bad", "sg2"],
    code = "LBR-CONFLICT-002",
    expected_stdout = "Good signature for tag 'sg2'\n",
    expected_errlines = &["error: tag 'bad' has a bad signature"],
    expected_json = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CONFLICT-002",
        "category": "conflict",
        "exit_code": 1,
        "severity": "error",
        "message": "tag 'bad' has a bad signature",
        "details": {
            "verified": ["sg2"],
            "failed": [
                {
                    "name": "bad",
                    "error_code": "LBR-CONFLICT-002",
                    "message": "tag 'bad' has a bad signature"
                }
            ]
        }
    })
);

#[test]
fn tg07_none() {
    let repo = tag533_fsig();
    let out = run_libra_command(&["tag", "-v"], repo.path());
    assert_cli_success(&out, "tag -v");
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn tg07_two_good() {
    let repo = tag533_fsig();
    let out = run_libra_command(&["tag", "-v", "sg1", "sg2"], repo.path());
    assert_cli_success(&out, "tag -v sg1 sg2");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Good signature for tag 'sg1'\nGood signature for tag 'sg2'\n"
    );
}

#[test]
fn tg07_json_two() {
    let repo = tag533_fsig();
    let out = run_libra_command(&["--json", "tag", "-v", "sg1", "sg2"], repo.path());
    assert_cli_success(&out, "--json tag -v sg1 sg2");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "verify",
            "tags": [
                {"name": "sg1", "good": true},
                {"name": "sg2", "good": true}
            ]
        })
    );
}

#[test]
fn tg07_json_one() {
    let repo = tag533_fsig();
    let out = run_libra_command(&["--json", "tag", "-v", "sg1"], repo.path());
    assert_cli_success(&out, "--json tag -v sg1");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "verify",
            "name": "sg1",
            "good": true,
            "tags": [
                {"name": "sg1", "good": true}
            ]
        })
    );
}

#[test]
fn tg07_json_none() {
    let repo = tag533_fsig();
    let out = run_libra_command(&["--json", "tag", "-v"], repo.path());
    assert_cli_success(&out, "--json tag -v");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"],
        serde_json::json!({
            "action": "verify",
            "tags": []
        })
    );
}

// ---------------------------------------------------------------------------
// TG-08 (issues/533.md): tag name validation on creation
// ---------------------------------------------------------------------------

tag_refusal_gates!(
    U tg08_empty__msg, tg08_empty__code, tg08_empty__exit, tg08_empty__stdout,
      tg08_empty__state, tg08_empty__state_sentinel, tg08_empty__json,
      tg08_empty__machine_lines, tg08_empty__machine_json;
    fixture = tag533_f1,
    argv = &["tag", ""],
    extra_tags = &[],
    msg = "'' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_leading_dot__msg, tg08_leading_dot__code, tg08_leading_dot__exit, tg08_leading_dot__stdout,
      tg08_leading_dot__state, tg08_leading_dot__state_sentinel, tg08_leading_dot__json,
      tg08_leading_dot__machine_lines, tg08_leading_dot__machine_json;
    fixture = tag533_f1,
    argv = &["tag", ".othertag"],
    extra_tags = &[".othertag"],
    msg = "'.othertag' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_space__msg, tg08_space__code, tg08_space__exit, tg08_space__stdout,
      tg08_space__state, tg08_space__state_sentinel, tg08_space__json,
      tg08_space__machine_lines, tg08_space__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "other tag"],
    extra_tags = &["other tag"],
    msg = "'other tag' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_caret__msg, tg08_caret__code, tg08_caret__exit, tg08_caret__stdout,
      tg08_caret__state, tg08_caret__state_sentinel, tg08_caret__json,
      tg08_caret__machine_lines, tg08_caret__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "othertag^"],
    extra_tags = &["othertag^"],
    msg = "'othertag^' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_tilde__msg, tg08_tilde__code, tg08_tilde__exit, tg08_tilde__stdout,
      tg08_tilde__state, tg08_tilde__state_sentinel, tg08_tilde__json,
      tg08_tilde__machine_lines, tg08_tilde__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "other~tag"],
    extra_tags = &["other~tag"],
    msg = "'other~tag' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_head__msg, tg08_head__code, tg08_head__exit, tg08_head__stdout,
      tg08_head__state, tg08_head__state_sentinel, tg08_head__json,
      tg08_head__machine_lines, tg08_head__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "HEAD"],
    extra_tags = &["HEAD"],
    msg = "'HEAD' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_head_annotated__msg, tg08_head_annotated__code, tg08_head_annotated__exit, tg08_head_annotated__stdout,
      tg08_head_annotated__state, tg08_head_annotated__state_sentinel, tg08_head_annotated__json,
      tg08_head_annotated__machine_lines, tg08_head_annotated__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-a", "-m", "useless", "HEAD"],
    extra_tags = &["HEAD"],
    msg = "'HEAD' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_head_editor__msg, tg08_head_editor__code, tg08_head_editor__exit, tg08_head_editor__stdout,
      tg08_head_editor__state, tg08_head_editor__state_sentinel, tg08_head_editor__json,
      tg08_head_editor__machine_lines, tg08_head_editor__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-a", "HEAD"],
    extra_tags = &["HEAD"],
    msg = "'HEAD' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_dash__msg, tg08_dash__code, tg08_dash__exit, tg08_dash__stdout,
      tg08_dash__state, tg08_dash__state_sentinel, tg08_dash__json,
      tg08_dash__machine_lines, tg08_dash__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "--", "-dash"],
    extra_tags = &["-dash"],
    msg = "'-dash' is not a valid tag name."
);
tag_refusal_gates!(
    U tg08_force_head__msg, tg08_force_head__code, tg08_force_head__exit, tg08_force_head__stdout,
      tg08_force_head__state, tg08_force_head__state_sentinel, tg08_force_head__json,
      tg08_force_head__machine_lines, tg08_force_head__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-f", "HEAD"],
    extra_tags = &["HEAD"],
    msg = "'HEAD' is not a valid tag name."
);

#[test]
#[allow(non_snake_case)]
fn tg08_head_editor__editor_not_run() {
    let repo = tag533_f1();
    let marker = repo.path().join("editor-ran");
    let script_path = repo.path().join("fake-editor.sh");
    fs::write(
        &script_path,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .expect("write fake editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod fake editor script");
    }
    let script_str = script_path.to_string_lossy().to_string();
    let out = tag533_run(
        repo.path(),
        &["tag", "-a", "HEAD"],
        &[("GIT_EDITOR", script_str.as_str())],
    );
    assert!(!out.status.success(), "tag -a HEAD must fail");
    assert!(
        !marker.exists(),
        "editor must not be invoked for invalid tag name HEAD"
    );
}

#[test]
fn tg08_at_sign() {
    let repo = tag533_f1();
    let create = run_libra_command(&["tag", "@"], repo.path());
    assert_cli_success(&create, "tag @");
    let refs = run_libra_command(&["show-ref", "--tags"], repo.path());
    assert_cli_success(&refs, "show-ref --tags");
    assert!(
        String::from_utf8_lossy(&refs.stdout).contains("refs/tags/@"),
        "refs/tags/@ missing from show-ref --tags:\n{}",
        String::from_utf8_lossy(&refs.stdout)
    );
}

#[test]
fn tg08_slash_name() {
    let repo = tag533_f1();
    let create = run_libra_command(&["tag", "a.b/c"], repo.path());
    assert_cli_success(&create, "tag a.b/c");
    let tag_oid = run_libra_command(&["rev-parse", "a.b/c"], repo.path());
    assert_cli_success(&tag_oid, "rev-parse a.b/c");
    let head_oid = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_oid, "rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&tag_oid.stdout).trim(),
        String::from_utf8_lossy(&head_oid.stdout).trim()
    );
}

#[test]
fn tg08_force_valid() {
    let repo = tag533_f1();
    let create = run_libra_command(&["tag", "-f", "v1.0", "HEAD"], repo.path());
    assert_cli_success(&create, "tag -f v1.0 HEAD");
    let tag_oid = run_libra_command(&["rev-parse", "v1.0"], repo.path());
    assert_cli_success(&tag_oid, "rev-parse v1.0");
    let head_oid = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_oid, "rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&tag_oid.stdout).trim(),
        String::from_utf8_lossy(&head_oid.stdout).trim()
    );
}

// ---------------------------------------------------------------------------
// TG-09 (issues/533.md): sort key list, `--no-sort`, and `objecttype`
// ---------------------------------------------------------------------------

fn tag533_fsort() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fsort", build_tag533_fsort)
}

fn build_tag533_fsort() -> tempfile::TempDir {
    let repo = build_tag533_f1();
    for name in ["foo1.3", "foo1.6", "foo1.10"] {
        assert_cli_success(
            &run_libra_command(&["tag", name], repo.path()),
            "create lightweight fsort tag",
        );
    }
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "fa", "fooa1.2"], repo.path()),
        "create annotated fooa1.2",
    );
    repo
}

fn tag533_fsort_with_config(sort_value: &str) -> tempfile::TempDir {
    let repo = tag533_fsort();
    assert_cli_success(
        &run_libra_command(&["config", "--", "tag.sort", sort_value], repo.path()),
        "set tag.sort config",
    );
    repo
}

fn tag533_fsort_bad_config() -> tempfile::TempDir {
    tag533_fsort_with_config("bogus")
}

tag_refusal_gates!(
    R tg09_bad_config_with_cli__code, tg09_bad_config_with_cli__exit,
      tg09_bad_config_with_cli__stdout, tg09_bad_config_with_cli__state;
    fixture = tag533_fsort_bad_config,
    argv = &["tag", "-l", "--sort=refname", "v*"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg09_bad_config_with_cli__msg() {
    let repo = tag533_fsort_bad_config();
    let out = tag533_run(repo.path(), &["tag", "-l", "--sort=refname", "v*"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: bad config value 'bogus' for 'tag.sort'",
        "stderr={stderr}"
    );
}

#[test]
fn tg09_no_sort_then_objecttype() {
    let repo = tag533_fsort();
    let out = run_libra_command(
        &[
            "tag",
            "-l",
            "--sort=-refname",
            "--no-sort",
            "--sort=objecttype",
            "foo*",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_no_sort_then_objecttype");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "foo1.10\nfoo1.3\nfoo1.6\nfooa1.2\n"
    );
}

#[test]
fn tg09_no_sort_clears_config() {
    let repo = tag533_fsort_with_config("-refname");
    let out = run_libra_command(
        &["tag", "-l", "--no-sort", "--sort=objecttype", "foo*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_no_sort_clears_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "foo1.10\nfoo1.3\nfoo1.6\nfooa1.2\n"
    );
}

#[test]
fn tg09_no_sort_alone() {
    let repo = tag533_fsort();
    let out = run_libra_command(&["tag", "-l", "--no-sort", "foo*"], repo.path());
    assert_cli_success(&out, "tg09_no_sort_alone");
    let mut lines: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    assert_eq!(lines, vec!["foo1.10", "foo1.3", "foo1.6", "fooa1.2"]);
}

#[test]
fn tg09_last_key_primary() {
    let repo = tag533_fsort();
    let out = run_libra_command(
        &["tag", "-l", "--sort=-refname", "--sort=objecttype", "v*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_last_key_primary");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v4.0\nv1.0\nv3.0\nv2.0\n"
    );
}

#[test]
fn tg09_last_key_primary_rev() {
    let repo = tag533_fsort();
    let out = run_libra_command(
        &["tag", "-l", "--sort=objecttype", "--sort=-refname", "v*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_last_key_primary_rev");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v4.0\nv3.0\nv2.0\nv1.0\n"
    );
}

#[test]
fn tg09_reverse_keeps_tiebreak() {
    let repo = tag533_fsort();
    let out = run_libra_command(&["tag", "-l", "--sort=-objecttype", "v*"], repo.path());
    assert_cli_success(&out, "tg09_reverse_keeps_tiebreak");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v2.0\nv3.0\nv1.0\nv4.0\n"
    );
}

#[test]
fn tg09_no_sort_then_reverse_objecttype() {
    let repo = tag533_fsort();
    let out = run_libra_command(
        &[
            "tag",
            "-l",
            "--sort=refname",
            "--no-sort",
            "--sort=-objecttype",
            "foo*",
        ],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_no_sort_then_reverse_objecttype");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fooa1.2\nfoo1.10\nfoo1.3\nfoo1.6\n"
    );
}

#[test]
fn tg09_config_then_cli() {
    let repo = tag533_fsort_with_config("-refname");
    let out = run_libra_command(&["tag", "-l", "--sort=objecttype", "v*"], repo.path());
    assert_cli_success(&out, "tg09_config_then_cli");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v4.0\nv1.0\nv3.0\nv2.0\n"
    );
}

#[test]
fn tg09_bad_config_cleared() {
    let repo = tag533_fsort_bad_config();
    let out = run_libra_command(
        &["tag", "-l", "--no-sort", "--sort=refname", "v*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg09_bad_config_cleared");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v1.0\nv2.0\nv3.0\nv4.0\n"
    );
}

// ---------------------------------------------------------------------------
// TG-10 (issues/533.md): version sort keys (`version:refname`, `v:refname`,
// `version:tag`, `v:tag`)
// ---------------------------------------------------------------------------

fn tag533_fver() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fver", build_tag533_fver)
}

fn build_tag533_fver() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    for name in [
        "v1.001", "v1.01", "v1.010", "v1.09", "v1.0", "v1.0-rc1", "v1.0.0", "v1.0a", "v1.1",
        "v1.9", "v1.10",
    ] {
        assert_cli_success(
            &run_libra_command(&["tag", name], repo.path()),
            "create fver tag",
        );
    }
    repo
}

#[test]
fn tg10_version_refname() {
    let repo = tag533_fsort();
    let out = run_libra_command(
        &["tag", "-l", "--sort=version:refname", "foo*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg10_version_refname");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "foo1.3\nfoo1.6\nfoo1.10\nfooa1.2\n"
    );
}

#[test]
fn tg10_reverse_v_refname() {
    let repo = tag533_fsort();
    let out = run_libra_command(&["tag", "-l", "--sort=-v:refname", "foo*"], repo.path());
    assert_cli_success(&out, "tg10_reverse_v_refname");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fooa1.2\nfoo1.10\nfoo1.6\nfoo1.3\n"
    );
}

#[test]
fn tg10_config_v_refname() {
    let repo = tag533_fsort_with_config("v:refname");
    let out = run_libra_command(&["tag", "-l", "foo*"], repo.path());
    assert_cli_success(&out, "tg10_config_v_refname");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "foo1.3\nfoo1.6\nfoo1.10\nfooa1.2\n"
    );
}

#[test]
fn tg10_cli_overrides_config() {
    let repo = tag533_fsort_with_config("v:refname");
    let out = run_libra_command(&["tag", "-l", "--sort=-refname", "foo*"], repo.path());
    assert_cli_success(&out, "tg10_cli_overrides_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fooa1.2\nfoo1.6\nfoo1.3\nfoo1.10\n"
    );
}

#[test]
fn tg10_version_tag() {
    let repo = tag533_fsort();
    let out = run_libra_command(&["tag", "-l", "--sort=version:tag", "foo*"], repo.path());
    assert_cli_success(&out, "tg10_version_tag");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "foo1.10\nfoo1.3\nfoo1.6\nfooa1.2\n"
    );
}

#[test]
fn tg10_reverse_version_tag() {
    let repo = tag533_fsort();
    let out = run_libra_command(&["tag", "-l", "--sort=-version:tag", "foo*"], repo.path());
    assert_cli_success(&out, "tg10_reverse_version_tag");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "fooa1.2\nfoo1.10\nfoo1.3\nfoo1.6\n"
    );
}

#[test]
fn tg10_annotated_version_tag() {
    let repo = tag533_fsort();
    for (name, msg) in [
        ("vsample-1.0", "sample 1.0"),
        ("vsample-2.0", "sample 2.0"),
        ("vsample-10.0", "sample 10.0"),
    ] {
        assert_cli_success(
            &run_libra_command(&["tag", "-m", msg, name], repo.path()),
            "create annotated vsample tag",
        );
    }
    let out = run_libra_command(
        &["tag", "--list", "--sort=version:tag", "vsample-*"],
        repo.path(),
    );
    assert_cli_success(&out, "tg10_annotated_version_tag");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "vsample-1.0\nvsample-2.0\nvsample-10.0\n"
    );
}

#[test]
fn tg10_leading_zero_vector() {
    let repo = tag533_fver();
    let out = run_libra_command(&["tag", "-l", "--sort=version:refname"], repo.path());
    assert_cli_success(&out, "tg10_leading_zero_vector");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v1.001\nv1.01\nv1.010\nv1.09\nv1.0\nv1.0-rc1\nv1.0.0\nv1.0a\nv1.1\nv1.9\nv1.10\n"
    );
}

// ---------------------------------------------------------------------------
// TG-11 (issues/533.md): `--format` and `--omit-empty`
// ---------------------------------------------------------------------------

tag_refusal_gates!(
    R tg11_unsupported_atom__code, tg11_unsupported_atom__exit, tg11_unsupported_atom__stdout,
      tg11_unsupported_atom__state;
    fixture = tag533_f1,
    argv = &["tag", "-l", "--format=%(bogus)"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg11_unsupported_atom__msg() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "-l", "--format=%(bogus)"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: unsupported for-each-ref format atom",
        "stderr={stderr}"
    );
}

tag_refusal_gates!(
    R tg11_bad_format_no_match__code, tg11_bad_format_no_match__exit,
      tg11_bad_format_no_match__stdout, tg11_bad_format_no_match__state;
    fixture = tag533_f1,
    argv = &["tag", "-l", "--format=%(no_such_atom)", "__no_match__"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg11_bad_format_no_match__msg() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--format=%(no_such_atom)", "__no_match__"],
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: unsupported for-each-ref format atom",
        "stderr={stderr}"
    );
}

tag_refusal_gates!(
    R tg11_bad_format_verify_none__code, tg11_bad_format_verify_none__exit,
      tg11_bad_format_verify_none__stdout, tg11_bad_format_verify_none__state;
    fixture = tag533_f1,
    argv = &["tag", "-v", "--format=%(no_such_atom)"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg11_bad_format_verify_none__msg() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "-v", "--format=%(no_such_atom)"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: unsupported for-each-ref format atom",
        "stderr={stderr}"
    );
}

#[test]
fn tg11_sorted_format() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-l",
            "--format=%(refname)",
            "--sort=-refname",
            "v[12]*",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_sorted_format");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refs/tags/v2.0\nrefs/tags/v1.0\n"
    );
}

#[test]
fn tg11_literal_prefix() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--format=refname : %(refname)", "v1*"],
        &[],
    );
    assert_cli_success(&out, "tg11_literal_prefix");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refname : refs/tags/v1.0\n"
    );
}

#[test]
fn tg11_objecttype_atoms() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-l",
            "--format=%(refname:short) %(objecttype) %(*objecttype)",
            "v[12]*",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_objecttype_atoms");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "v1.0 commit \nv2.0 tag commit\n"
    );
}

#[test]
fn tg11_empty_lines_kept() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-l",
            "--format=%(if:equals=refs/tags/v1.0)%(refname)%(then)%(refname)%(end)",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_empty_lines_kept");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "\n\nrefs/tags/v1.0\n\n\n\n"
    );
}

#[test]
fn tg11_omit_empty() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-l",
            "--omit-empty",
            "--format=%(if:equals=refs/tags/v1.0)%(refname)%(then)%(refname)%(end)",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_omit_empty");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "refs/tags/v1.0\n");
}

#[test]
fn tg11_color_global() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "--color=always",
            "tag",
            "-l",
            "--format=%(color:red)%(refname:short)",
            "v1.0",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_color_global");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\x1b[31mv1.0\x1b[m\n");
}

#[test]
fn tg11_color_after_subcommand() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "--color",
            "--format=%(color:red)%(refname:short)",
            "--list",
            "v1.0",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_color_after_subcommand");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\x1b[31mv1.0\x1b[m\n");
}

#[test]
fn tg11_format_beats_n() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "-n", "--format=%(refname)", "v1*"],
        &[],
    );
    assert_cli_success(&out, "tg11_format_beats_n");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "refs/tags/v1.0\n");
}

#[test]
fn tg11_format_columns() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--column", "--format=%(refname)", "v*"],
        &[("COLUMNS", "80")],
    );
    assert_cli_success(&out, "tg11_format_columns");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refs/tags/v1.0  refs/tags/v2.0  refs/tags/v3.0  refs/tags/v4.0\n"
    );
}

#[test]
fn tg11_create_ignores_format() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "--format=%(refname)", "newtagf"], &[]);
    assert_cli_success(&out, "tg11_create_ignores_format");
    let tag_oid = tag533_run(repo.path(), &["rev-parse", "newtagf"], &[]);
    let head_oid = tag533_run(repo.path(), &["rev-parse", "HEAD"], &[]);
    assert_cli_success(&tag_oid, "rev-parse newtagf");
    assert_cli_success(&head_oid, "rev-parse HEAD");
    assert_eq!(tag_oid.stdout, head_oid.stdout);
}

#[test]
fn tg11_delete_ignores_format() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "-d", "--format=x", "v4.0"], &[]);
    assert_cli_success(&out, "tg11_delete_ignores_format");
    let refs = tag533_run(repo.path(), &["show-ref", "--tags"], &[]);
    assert_cli_success(&refs, "show-ref --tags");
    assert!(
        !String::from_utf8_lossy(&refs.stdout).contains("refs/tags/v4.0"),
        "v4.0 should be deleted"
    );
}

#[test]
fn tg11_json_ignores_format() {
    let repo = tag533_f1();
    let with_fmt = tag533_run(
        repo.path(),
        &["--json", "tag", "-l", "--format=%(refname)", "v1*"],
        &[],
    );
    let without_fmt = tag533_run(repo.path(), &["--json", "tag", "-l", "v1*"], &[]);
    assert_cli_success(&with_fmt, "tg11_json_ignores_format with format");
    assert_cli_success(&without_fmt, "tg11_json_ignores_format without format");
    let actual: Value = serde_json::from_slice(&with_fmt.stdout).expect("parse json with format");
    let expected: Value =
        serde_json::from_slice(&without_fmt.stdout).expect("parse json without format");
    assert_eq!(actual, expected);
}

#[test]
fn tg11_verify_format() {
    let repo = tag533_fsig();
    let out = tag533_run(
        repo.path(),
        &["tag", "-v", "--format=%(refname:short)", "sg1"],
        &[],
    );
    assert_cli_success(&out, "tg11_verify_format");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "sg1\n");
}

#[test]
fn tg11_format_lstrip_rstrip_i64_min_no_panic() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-l",
            "--format=%(refname:lstrip=-9223372036854775808)|%(refname:rstrip=-9223372036854775808)",
            "v1.0",
        ],
        &[],
    );
    assert_cli_success(&out, "tg11_format_lstrip_rstrip_i64_min_no_panic");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "refs/tags/v1.0|refs/tags/v1.0\n"
    );
}

// ============================================================================
// TG-12: `--trailer` (ADR-TG-08)
// ============================================================================

/// Read the tag message body from `libra cat-file -p <tag>`: everything after
/// the first blank line, stripping one trailing newline (per TG-12 spec).
fn tg12_tag_message(repo: &Path, tag_name: &str) -> String {
    let raw = libra_stdout(&["cat-file", "-p", tag_name], repo);
    let (_, body) = raw
        .split_once("\n\n")
        .unwrap_or_else(|| panic!("tag '{tag_name}' cat-file output missing blank line:\n{raw}"));
    body.strip_suffix('\n').unwrap_or(body).to_string()
}

/// Create a tiny executable script in an isolated tempdir outside the repo that
/// exits with `exit_code`, suitable for `GIT_EDITOR`.
fn tg12_make_editor_script(exit_code: i32) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("create editor tempdir");
    let script_path = dir.path().join(format!("editor_{exit_code}.sh"));
    fs::write(&script_path, format!("#!/bin/sh\nexit {exit_code}\n")).expect("write editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod editor script");
    }
    let script_str = script_path.to_string_lossy().into_owned();
    (dir, script_str)
}

tag_refusal_gates!(
    U tg12_empty_arg__msg, tg12_empty_arg__code, tg12_empty_arg__exit, tg12_empty_arg__stdout,
      tg12_empty_arg__state, tg12_empty_arg__state_sentinel, tg12_empty_arg__json,
      tg12_empty_arg__machine_lines, tg12_empty_arg__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-m", "m", "--trailer", "", "t10"],
    extra_tags = &["t10"],
    msg = "empty --trailer argument"
);

tag_refusal_gates!(
    U tg12_missing_key_eq__msg, tg12_missing_key_eq__code, tg12_missing_key_eq__exit,
      tg12_missing_key_eq__stdout, tg12_missing_key_eq__state,
      tg12_missing_key_eq__state_sentinel, tg12_missing_key_eq__json,
      tg12_missing_key_eq__machine_lines, tg12_missing_key_eq__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-m", "m", "--trailer", "=value", "t11"],
    extra_tags = &["t11"],
    msg = "invalid trailer '=value': missing key before separator"
);

tag_refusal_gates!(
    U tg12_missing_key_colon__msg, tg12_missing_key_colon__code, tg12_missing_key_colon__exit,
      tg12_missing_key_colon__stdout, tg12_missing_key_colon__state,
      tg12_missing_key_colon__state_sentinel, tg12_missing_key_colon__json,
      tg12_missing_key_colon__machine_lines, tg12_missing_key_colon__machine_json;
    fixture = tag533_f1,
    argv = &["tag", "-m", "m", "--trailer", ":value", "t12"],
    extra_tags = &["t12"],
    msg = "invalid trailer ':value': missing key before separator"
);

tag_refusal_gates!(
    R tg12_list_mode__code, tg12_list_mode__exit, tg12_list_mode__stdout, tg12_list_mode__state;
    fixture = tag533_f1,
    argv = &["tag", "-l", "--trailer", "a=b"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg12_list_mode__msg() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "-l", "--trailer", "a=b"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: -m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg12_editor_failure__code() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(1);
    let out = tag533_run(
        repo.path(),
        &["tag", "--trailer", "x=y", "t9"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr
        .lines()
        .filter(|line| *line == "Error-Code: LBR-IO-001")
        .count();
    assert_eq!(matches, 1, "stderr={stderr}");
}

#[test]
#[allow(non_snake_case)]
fn tg12_editor_failure__exit() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(1);
    let out = tag533_run(
        repo.path(),
        &["tag", "--trailer", "x=y", "t9"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg12_editor_failure__stdout() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(1);
    let out = tag533_run(
        repo.path(),
        &["tag", "--trailer", "x=y", "t9"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg12_editor_failure__state() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(1);
    let before = tag533_state(repo.path(), &["t9"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "--trailer", "x=y", "t9"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let after = tag533_state(repo.path(), &["t9"]);
    let after_tags = tag_write_snapshot(repo.path());
    // Post-editor refusal (mutating command): TAG_EDITMSG is written before
    // launching the editor and Operation v2 records the failed op snapshot blob,
    // so compare refs, tag objects, and reflogs (GC-TG-05 / ADR-TT-02).
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.reflogs, after.reflogs);
}

#[test]
fn tg12_inline_two() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &[
            "tag",
            "-m",
            "m",
            "--trailer",
            "my-trailer=here",
            "--trailer",
            "alt-trailer=there",
            "t1",
        ],
        &[],
    );
    assert_cli_success(&out, "tg12_inline_two");
    assert_eq!(
        tg12_tag_message(repo.path(), "t1"),
        "m\n\nmy-trailer: here\nalt-trailer: there"
    );
}

#[test]
fn tg12_file() {
    let repo = tag533_f1();
    let msg_dir = tempfile::tempdir().expect("create msg tempdir");
    let msg_file = msg_dir.path().join("msg.txt");
    fs::write(&msg_file, "line1\n\nline2\nline3\n").expect("write message file");
    let msg_path = msg_file.to_string_lossy().into_owned();
    let out = tag533_run(
        repo.path(),
        &["tag", "-F", msg_path.as_str(), "--trailer", "k=v", "t2"],
        &[],
    );
    assert_cli_success(&out, "tg12_file");
    assert_eq!(
        tg12_tag_message(repo.path(), "t2"),
        "line1\n\nline2\nline3\n\nk: v"
    );
}

#[test]
fn tg12_joins_block() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m\n\nAcked-by: x", "--trailer", "k=v", "t3"],
        &[],
    );
    assert_cli_success(&out, "tg12_joins_block");
    assert_eq!(
        tg12_tag_message(repo.path(), "t3"),
        "m\n\nAcked-by: x\nk: v"
    );
}

#[test]
fn tg12_token_only() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m", "--trailer", "foo", "t4"],
        &[],
    );
    assert_cli_success(&out, "tg12_token_only");
    assert_eq!(tg12_tag_message(repo.path(), "t4"), "m\n\nfoo:");
}

#[test]
fn tg12_empty_value() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m", "--trailer", "k=", "t5"],
        &[],
    );
    assert_cli_success(&out, "tg12_empty_value");
    assert_eq!(tg12_tag_message(repo.path(), "t5"), "m\n\nk:");
}

#[test]
fn tg12_empty_message() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "", "--trailer", "k=v", "t6"],
        &[],
    );
    assert_cli_success(&out, "tg12_empty_message");
    assert_eq!(tg12_tag_message(repo.path(), "t6"), "k: v");
}

#[test]
fn tg12_editor_template() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "--trailer", "x=y", "t7"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "tg12_editor_template");
    assert_eq!(tg12_tag_message(repo.path(), "t7"), "x: y");
}

#[test]
fn tg12_token_grammar() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m", "--trailer", "Key_with_under=x", "t13"],
        &[],
    );
    assert_cli_success(&out, "tg12_token_grammar");
    assert_eq!(
        tg12_tag_message(repo.path(), "t13"),
        "m\n\nKey_with_under=x:"
    );
}

#[test]
fn tg12_value_keeps_separator() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m", "--trailer", "k=v=w", "t14"],
        &[],
    );
    assert_cli_success(&out, "tg12_value_keeps_separator");
    assert_eq!(tg12_tag_message(repo.path(), "t14"), "m\n\nk: v=w");
}

#[test]
fn tg12_spaced_token() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "-m", "m", "--trailer", "k = v", "t15"],
        &[],
    );
    assert_cli_success(&out, "tg12_spaced_token");
    assert_eq!(tg12_tag_message(repo.path(), "t15"), "m\n\nk: v");
}

#[test]
fn tg12_edit_with_message() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "--edit", "-m", "m", "--trailer", "k=v", "t8"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "tg12_edit_with_message");
    assert_eq!(tg12_tag_message(repo.path(), "t8"), "m\n\nk: v");
}

// ============================================================================
// TG-13: `-s` implies annotated, `-u <key-id>` (ADR-TG-09)
// ============================================================================

fn tg13_f1_signing() -> tempfile::TempDir {
    let repo = tag533_f1();
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "true"], repo.path()),
        "enable vault.signing for TG-13",
    );
    repo
}

/// Create an executable shell script for `GIT_EDITOR` outside the repository.
fn tg13_make_editor_script(name: &str, body: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("create editor tempdir");
    let script_path = dir.path().join(name);
    fs::write(&script_path, body).expect("write editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&script_path, fs::Permissions::from_mode(0o755))
            .expect("chmod editor script");
    }
    let script_str = script_path.to_string_lossy().into_owned();
    (dir, script_str)
}

fn tg13_write_editor() -> (tempfile::TempDir, String) {
    tg13_make_editor_script(
        "write_msg.sh",
        "#!/bin/sh\nprintf 'edited msg\\n' > \"$1\"\n",
    )
}

fn tg13_clear_editor() -> (tempfile::TempDir, String) {
    tg13_make_editor_script("clear_msg.sh", "#!/bin/sh\n: > \"$1\"\n")
}

#[test]
#[allow(non_snake_case)]
fn tg13_s_empty_editor__code() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_clear_editor();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "s5"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr
        .lines()
        .filter(|line| *line == "Error-Code: LBR-REPO-003")
        .count();
    assert_eq!(matches, 1, "stderr={stderr}");
}

#[test]
#[allow(non_snake_case)]
fn tg13_s_empty_editor__exit() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_clear_editor();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "s5"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg13_s_empty_editor__stdout() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_clear_editor();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "s5"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg13_s_empty_editor__state() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_clear_editor();
    let before = tag533_state(repo.path(), &["s5"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "-s", "s5"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let after = tag533_state(repo.path(), &["s5"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.reflogs, after.reflogs);
}

tag_refusal_gates!(
    R tg13_list_mode_sign__code, tg13_list_mode_sign__exit,
      tg13_list_mode_sign__stdout, tg13_list_mode_sign__state;
    fixture = tg13_f1_signing,
    argv = &["tag", "-l", "-s"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg13_list_mode_sign__msg() {
    let repo = tg13_f1_signing();
    let out = tag533_run(repo.path(), &["tag", "-l", "-s"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: -m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag",
        "stderr={stderr}"
    );
}

tag_refusal_gates!(
    R tg13_list_mode_local_user__code, tg13_list_mode_local_user__exit,
      tg13_list_mode_local_user__stdout, tg13_list_mode_local_user__state;
    fixture = tg13_f1_signing,
    argv = &["tag", "-l", "-u", "k"],
    envs = &[],
    extra_tags = &[],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn tg13_list_mode_local_user__msg() {
    let repo = tg13_f1_signing();
    let out = tag533_run(repo.path(), &["tag", "-l", "-u", "k"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: -m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag",
        "stderr={stderr}"
    );
}

#[test]
fn tg13_s_editor_message() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_write_editor();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "s1"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "tg13_s_editor_message");
    let raw = libra_stdout(&["cat-file", "-p", "s1"], repo.path());
    let (_, body) = raw
        .split_once("\n\n")
        .unwrap_or_else(|| panic!("cat-file -p s1 missing blank line:\n{raw}"));
    assert_eq!(body.lines().next().unwrap_or(""), "edited msg");
}

#[test]
fn tg13_s_editor_signed() {
    let repo = tg13_f1_signing();
    let (_ed_dir, editor) = tg13_write_editor();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "s1"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "create s1 via editor");
    let verify = tag533_run(repo.path(), &["tag", "-v", "s1"], &[]);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn tg13_s_file() {
    let repo = tg13_f1_signing();
    let msg_dir = tempfile::tempdir().expect("create msg tempdir");
    let msg_file = msg_dir.path().join("msg.txt");
    fs::write(&msg_file, "m\n").expect("write message file");
    let msg_path = msg_file.to_string_lossy().into_owned();
    let out = tag533_run(
        repo.path(),
        &["tag", "-s", "-F", msg_path.as_str(), "s2"],
        &[],
    );
    assert_cli_success(&out, "create s2 via -s -F");
    let verify = tag533_run(repo.path(), &["tag", "-v", "s2"], &[]);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn tg13_u_signs() {
    let repo = tg13_f1_signing();
    let out = tag533_run(repo.path(), &["tag", "-u", "anykey", "-m", "m", "s3"], &[]);
    assert_cli_success(&out, "create s3 via -u");
    let verify = tag533_run(repo.path(), &["tag", "-v", "s3"], &[]);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

#[test]
fn tg13_u_beats_no_sign() {
    let repo = tg13_f1_signing();
    let out = tag533_run(
        repo.path(),
        &["tag", "-u", "anykey", "--no-sign", "-m", "m", "s4"],
        &[],
    );
    assert_cli_success(&out, "create s4 via -u --no-sign");
    let verify = tag533_run(repo.path(), &["tag", "-v", "s4"], &[]);
    assert_eq!(
        verify.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&verify.stderr)
    );
}

// ============================================================================
// TG-14: `-f` overwrite semantics (DEFER-TT-03)
// ============================================================================

/// Read the unsigned message body of a tag from `libra cat-file -p <tag>`,
/// stripping any trailing armored signature block via
/// `tag_message_without_signature` and one trailing newline (TG-14 spec).
fn tg14_tag_message_unsigned(repo: &Path, tag_name: &str) -> String {
    let raw = libra_stdout(&["cat-file", "-p", tag_name], repo);
    let (_, body) = raw
        .split_once("\n\n")
        .unwrap_or_else(|| panic!("tag '{tag_name}' cat-file output missing blank line:\n{raw}"));
    let unsigned = libra::internal::tag::tag_message_without_signature(body);
    unsigned.strip_suffix('\n').unwrap_or(unsigned).to_string()
}

fn tg14_marker_editor(marker_path: &Path) -> (tempfile::TempDir, String) {
    let body = format!(
        "#!/bin/sh\nprintf 'ran\\n' > '{}'\nprintf 'should not run\\n' > \"$1\"\n",
        marker_path.display()
    );
    tg13_make_editor_script("marker_editor.sh", &body)
}

#[test]
#[allow(non_snake_case)]
fn tg14_lightweight_reuse_empty__code() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "v4.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr
        .lines()
        .filter(|line| *line == "Error-Code: LBR-REPO-003")
        .count();
    assert_eq!(matches, 1, "stderr={stderr}");
}

#[test]
#[allow(non_snake_case)]
fn tg14_lightweight_reuse_empty__exit() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "v4.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg14_lightweight_reuse_empty__stdout() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "v4.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg14_lightweight_reuse_empty__state() {
    let repo = tag533_f1();
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let before = tag533_state(repo.path(), &["v4.0"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "v4.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let after = tag533_state(repo.path(), &["v4.0"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.reflogs, after.reflogs);
}

#[test]
#[allow(non_snake_case)]
fn tg14_exists_before_editor__code() {
    let repo = tag533_f1();
    let marker_dir = tempfile::tempdir().expect("create marker tempdir");
    let marker = marker_dir.path().join("editor-ran");
    let (_ed_dir, editor) = tg14_marker_editor(&marker);
    let out = tag533_run(
        repo.path(),
        &["tag", "-a", "v1.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr
        .lines()
        .filter(|line| *line == "Error-Code: LBR-CONFLICT-002")
        .count();
    assert_eq!(matches, 1, "stderr={stderr}");
}

#[test]
#[allow(non_snake_case)]
fn tg14_exists_before_editor__exit() {
    let repo = tag533_f1();
    let marker_dir = tempfile::tempdir().expect("create marker tempdir");
    let marker = marker_dir.path().join("editor-ran");
    let (_ed_dir, editor) = tg14_marker_editor(&marker);
    let out = tag533_run(
        repo.path(),
        &["tag", "-a", "v1.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg14_exists_before_editor__stdout() {
    let repo = tag533_f1();
    let marker_dir = tempfile::tempdir().expect("create marker tempdir");
    let marker = marker_dir.path().join("editor-ran");
    let (_ed_dir, editor) = tg14_marker_editor(&marker);
    let out = tag533_run(
        repo.path(),
        &["tag", "-a", "v1.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg14_exists_before_editor__state() {
    let repo = tag533_f1();
    let marker_dir = tempfile::tempdir().expect("create marker tempdir");
    let marker = marker_dir.path().join("editor-ran");
    let (_ed_dir, editor) = tg14_marker_editor(&marker);
    let before = tag533_state(repo.path(), &["v1.0"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "-a", "v1.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    let after = tag533_state(repo.path(), &["v1.0"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.editmsg, after.editmsg);
    assert_eq!(before.reflogs, after.reflogs);
}

#[test]
#[allow(non_snake_case)]
fn tg14_exists_before_editor__editor_not_run() {
    let repo = tag533_f1();
    let marker_dir = tempfile::tempdir().expect("create marker tempdir");
    let marker = marker_dir.path().join("editor-ran");
    let (_ed_dir, editor) = tg14_marker_editor(&marker);
    let _ = tag533_run(
        repo.path(),
        &["tag", "-a", "v1.0"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert!(
        !marker.exists(),
        "editor should not have run before existing-tag check"
    );
}

#[test]
fn tg14_reuse_body() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-m", "first", "reuse"], &[]),
        "create reuse",
    );
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "reuse"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "force-edit reuse");
    assert_eq!(tg14_tag_message_unsigned(repo.path(), "reuse"), "first");
}

#[test]
fn tg14_reuse_signed_body() {
    let repo = tg13_f1_signing();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-s", "-m", "sfirst", "sreuse"], &[]),
        "create signed sreuse",
    );
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "sreuse"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "force-edit sreuse");
    assert_eq!(tg14_tag_message_unsigned(repo.path(), "sreuse"), "sfirst");
}

#[test]
fn tg14_reuse_keeps_embedded_marker() {
    let repo = tag533_f1();
    let original = "The marker -----BEGIN PGP SIGNATURE----- starts an armored signature.\nKeep this release note.";
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-m", original, "emr"], &[]),
        "create emr",
    );
    let (_ed_dir, editor) = tg12_make_editor_script(0);
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "-a", "emr"],
        &[("GIT_EDITOR", editor.as_str())],
    );
    assert_cli_success(&out, "force-edit emr");
    assert_eq!(tg14_tag_message_unsigned(repo.path(), "emr"), original);
}

#[test]
fn tg14_updated_lightweight() {
    let repo = tag533_f1();
    let c1 = libra_stdout(&["rev-parse", "refs/tags/v1.0"], repo.path())
        .trim()
        .to_string();
    let out = tag533_run(repo.path(), &["tag", "-f", "v1.0", "HEAD"], &[]);
    assert_cli_success(&out, "tg14_updated_lightweight");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Updated tag 'v1.0' (was {})\n", &c1[..7])
    );
}

#[test]
fn tg14_updated_annotated() {
    let repo = tag533_f1();
    let old_v2 = libra_stdout(&["rev-parse", "refs/tags/v2.0"], repo.path())
        .trim()
        .to_string();
    let out = tag533_run(repo.path(), &["tag", "-f", "-m", "new", "v2.0"], &[]);
    assert_cli_success(&out, "tg14_updated_annotated");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Updated tag 'v2.0' (was {})\n", &old_v2[..7])
    );
}

#[test]
fn tg14_same_value() {
    let repo = tag533_f1();
    let c4 = libra_stdout(&["rev-parse", "refs/tags/v4.0"], repo.path())
        .trim()
        .to_string();
    let out = tag533_run(repo.path(), &["tag", "-f", "v4.0", "HEAD"], &[]);
    assert_cli_success(&out, "tg14_same_value");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Created lightweight tag 'v4.0' at {}\n", &c4[..7])
    );
}

#[test]
fn tg14_json_shape() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["--json", "tag", "-f", "v1.0", "HEAD~1"], &[]);
    assert_cli_success(&out, "tg14_json_shape");
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse tag --json");
    assert_eq!(parsed["data"]["action"], "create");
}

// ============================================================================
// TG-15: tag reflog (`--create-reflog`/`--no-create-reflog`,
// `core.logAllRefUpdates=always`, reader peeling & expire reachability)
// ============================================================================

const TG15_REFLOG_FAILPOINT_ENV: &[(&str, &str)] = &[
    ("LIBRA_TEST", "1"),
    ("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE", "1"),
];

fn tg15_f1_bad_config() -> tempfile::TempDir {
    let repo = tag533_f1();
    assert_cli_success(
        &run_libra_command(&["config", "core.logAllRefUpdates", "bogus"], repo.path()),
        "set core.logAllRefUpdates=bogus",
    );
    repo
}

/// Extract a commit's UTC `YYYY-MM-DD` committer date from `libra cat-file -p <rev>`.
fn tg15_commit_utc_date(repo: &Path, rev: &str) -> String {
    let raw = libra_stdout(&["cat-file", "-p", rev], repo);
    let committer_line = raw
        .lines()
        .find(|line| line.starts_with("committer "))
        .unwrap_or_else(|| panic!("commit '{rev}' missing committer line:\n{raw}"));
    let mut parts = committer_line.split_whitespace().rev();
    let _tz = parts.next().expect("committer tz");
    let ts_str = parts.next().expect("committer timestamp");
    let ts: i64 = ts_str
        .parse()
        .unwrap_or_else(|e| panic!("invalid timestamp '{ts_str}' in '{committer_line}': {e}"));
    chrono::DateTime::from_timestamp(ts, 0)
        .expect("timestamp in chrono range")
        .format("%Y-%m-%d")
        .to_string()
}

fn tg15_reflog_json(repo: &Path, ref_name: &str) -> Value {
    let out = tag533_run(repo, &["--json", "reflog", "show", ref_name], &[]);
    assert_cli_success(&out, &format!("reflog show {ref_name}"));
    serde_json::from_slice(&out.stdout).expect("parse reflog show --json")
}

fn tg15_reflog_tuples(repo: &Path, ref_name: &str) -> Vec<(String, String, String)> {
    let parsed = tg15_reflog_json(repo, ref_name);
    parsed["data"]["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| {
            (
                e["old_oid"].as_str().unwrap_or("").to_string(),
                e["new_oid"].as_str().unwrap_or("").to_string(),
                e["summary"].as_str().unwrap_or("").to_string(),
            )
        })
        .collect()
}

fn tg15_reflog_tuples_with_ts(repo: &Path, ref_name: &str) -> Vec<(String, String, String, i64)> {
    let parsed = tg15_reflog_json(repo, ref_name);
    parsed["data"]["entries"]
        .as_array()
        .expect("entries array")
        .iter()
        .map(|e| {
            (
                e["old_oid"].as_str().unwrap_or("").to_string(),
                e["new_oid"].as_str().unwrap_or("").to_string(),
                e["summary"].as_str().unwrap_or("").to_string(),
                e["timestamp"].as_i64().unwrap_or(-1),
            )
        })
        .collect()
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__msg() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["tag", "r8"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: bad boolean config value 'bogus' for 'core.logallrefupdates'",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__code() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["tag", "r8"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().nth(1).unwrap_or(""),
        "Error-Code: LBR-CLI-002",
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__exit() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["tag", "r8"], &[]);
    assert_eq!(
        out.status.code(),
        Some(129),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__stdout() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["tag", "r8"], &[]);
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__state() {
    let repo = tg15_f1_bad_config();
    let before = tag533_state(repo.path(), &["r8"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(repo.path(), &["tag", "r8"], &[]);
    let after = tag533_state(repo.path(), &["r8"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.editmsg, after.editmsg);
    assert_eq!(before.reflogs, after.reflogs);
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__state_sentinel() {
    let repo = tg15_f1_bad_config();
    fs::write(repo.path().join(".libra/TAG_EDITMSG"), "sentinel\n")
        .expect("write TAG_EDITMSG sentinel");
    let before = tag533_state(repo.path(), &["r8"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(repo.path(), &["tag", "r8"], &[]);
    let after = tag533_state(repo.path(), &["r8"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.editmsg, after.editmsg);
    assert_eq!(before.reflogs, after.reflogs);
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__json() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["--json", "tag", "r8"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let actual: Value = serde_json::from_str(&stderr).expect("parse --json stderr");
    let expected = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "fatal",
        "message": "bad boolean config value 'bogus' for 'core.logallrefupdates'",
    });
    assert_eq!(actual, expected);
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__machine_lines() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["--machine", "tag", "r8"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 line, got: {stderr}");
}

#[test]
#[allow(non_snake_case)]
fn tg15_bad_config__machine_json() {
    let repo = tg15_f1_bad_config();
    let out = tag533_run(repo.path(), &["--machine", "tag", "r8"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let actual: Value = serde_json::from_str(stderr.trim()).expect("parse --machine stderr");
    let expected = serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "fatal",
        "message": "bad boolean config value 'bogus' for 'core.logallrefupdates'",
    });
    assert_eq!(actual, expected);
}

#[test]
#[allow(non_snake_case)]
fn tg15_exists_no_reflog__code() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "--create-reflog", "v1.0"], &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-CONFLICT-002")
            .count(),
        1,
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_exists_no_reflog__exit() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "--create-reflog", "v1.0"], &[]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_exists_no_reflog__stdout() {
    let repo = tag533_f1();
    let out = tag533_run(repo.path(), &["tag", "--create-reflog", "v1.0"], &[]);
    assert!(
        out.stdout.is_empty(),
        "expected 0-byte stdout, got: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_exists_no_reflog__state() {
    let repo = tag533_f1();
    let before = tag533_state(repo.path(), &["v1.0"]);
    let before_tags = tag_write_snapshot(repo.path());
    let _ = tag533_run(repo.path(), &["tag", "--create-reflog", "v1.0"], &[]);
    let after = tag533_state(repo.path(), &["v1.0"]);
    let after_tags = tag_write_snapshot(repo.path());
    assert_eq!(before.refs, after.refs);
    assert_eq!(before_tags, after_tags);
    assert_eq!(before.editmsg, after.editmsg);
    assert_eq!(before.reflogs, after.reflogs);
}

// Failpoint group 1: create (`tag --create-reflog r9`)
#[test]
#[allow(non_snake_case)]
fn tg15_failpoint__msg() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "--create-reflog", "r9"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .next()
            .unwrap_or("")
            .contains("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint"),
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint__code() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "--create-reflog", "r9"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-002")
            .count(),
        1,
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint__exit() {
    let repo = tag533_f1();
    let out = tag533_run(
        repo.path(),
        &["tag", "--create-reflog", "r9"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint__no_ref() {
    let repo = tag533_f1();
    let _ = tag533_run(
        repo.path(),
        &["tag", "--create-reflog", "r9"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let refs = libra_stdout(&["show-ref", "--tags"], repo.path());
    assert!(!refs.contains("refs/tags/r9"), "refs={refs}");
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint__no_reflog() {
    let repo = tag533_f1();
    let _ = tag533_run(
        repo.path(),
        &["tag", "--create-reflog", "r9"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let exists = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r9"], &[]);
    assert!(!exists.status.success(), "r9 reflog must not exist");
}

// Failpoint group 2: force-update (`tag -f r1 HEAD~1`)
fn tg15_setup_r1_with_reflog() -> tempfile::TempDir {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "--create-reflog", "r1"], &[]),
        "create r1 with reflog",
    );
    repo
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_force__msg() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "r1", "HEAD~1"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .next()
            .unwrap_or("")
            .contains("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint"),
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_force__code() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "r1", "HEAD~1"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-002")
            .count(),
        1,
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_force__exit() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(
        repo.path(),
        &["tag", "-f", "r1", "HEAD~1"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_force__ref_unchanged() {
    let repo = tg15_setup_r1_with_reflog();
    let before = libra_stdout(&["rev-parse", "r1"], repo.path());
    let _ = tag533_run(
        repo.path(),
        &["tag", "-f", "r1", "HEAD~1"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let after = libra_stdout(&["rev-parse", "r1"], repo.path());
    assert_eq!(after, before);
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_force__reflog_unchanged() {
    let repo = tg15_setup_r1_with_reflog();
    let before = tg15_reflog_tuples(repo.path(), "refs/tags/r1");
    let _ = tag533_run(
        repo.path(),
        &["tag", "-f", "r1", "HEAD~1"],
        TG15_REFLOG_FAILPOINT_ENV,
    );
    let after = tg15_reflog_tuples(repo.path(), "refs/tags/r1");
    assert_eq!(after, before);
}

// Failpoint group 3: delete (`tag -d r1`)
#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_delete__msg() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(repo.path(), &["tag", "-d", "r1"], TG15_REFLOG_FAILPOINT_ENV);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr
            .lines()
            .next()
            .unwrap_or("")
            .contains("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE failpoint"),
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_delete__code() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(repo.path(), &["tag", "-d", "r1"], TG15_REFLOG_FAILPOINT_ENV);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-002")
            .count(),
        1,
        "stderr={stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_delete__exit() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(repo.path(), &["tag", "-d", "r1"], TG15_REFLOG_FAILPOINT_ENV);
    assert_eq!(out.status.code(), Some(128));
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_delete__ref_unchanged() {
    let repo = tg15_setup_r1_with_reflog();
    let before = libra_stdout(&["rev-parse", "r1"], repo.path());
    let _ = tag533_run(repo.path(), &["tag", "-d", "r1"], TG15_REFLOG_FAILPOINT_ENV);
    let after = libra_stdout(&["rev-parse", "r1"], repo.path());
    assert_eq!(after, before);
}

#[test]
#[allow(non_snake_case)]
fn tg15_failpoint_delete__reflog_unchanged() {
    let repo = tg15_setup_r1_with_reflog();
    let before = tg15_reflog_tuples(repo.path(), "refs/tags/r1");
    let _ = tag533_run(repo.path(), &["tag", "-d", "r1"], TG15_REFLOG_FAILPOINT_ENV);
    let after = tg15_reflog_tuples(repo.path(), "refs/tags/r1");
    assert_eq!(after, before);
}

// 35 TG-15 success gates
#[test]
fn tg15_create_reflog_exists() {
    let repo = tg15_setup_r1_with_reflog();
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r1"], &[]);
    assert_cli_success(&out, "reflog exists refs/tags/r1");
}

#[test]
fn tg15_lightweight_summary() {
    let repo = tg15_setup_r1_with_reflog();
    let c4 = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let date = tg15_commit_utc_date(repo.path(), "HEAD");
    let json = tg15_reflog_json(repo.path(), "refs/tags/r1");
    assert_eq!(
        json["data"]["entries"][0]["summary"].as_str(),
        Some(format!("tag: tagging {} (c4, {date})", &c4[..7]).as_str())
    );
}

#[test]
fn tg15_annotated_summary() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "ann", "--create-reflog", "r2"],
            &[],
        ),
        "tag -m ann --create-reflog r2",
    );
    let c4 = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let date = tg15_commit_utc_date(repo.path(), "HEAD");
    let json = tg15_reflog_json(repo.path(), "refs/tags/r2");
    assert_eq!(
        json["data"]["entries"][0]["summary"].as_str(),
        Some(format!("tag: tagging {} (c4, {date})", &c4[..7]).as_str())
    );
}

#[test]
fn tg15_annotated_new_oid() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "ann", "--create-reflog", "r2"],
            &[],
        ),
        "tag -m ann --create-reflog r2",
    );
    let r2 = libra_stdout(&["rev-parse", "r2"], repo.path())
        .trim()
        .to_string();
    let json = tg15_reflog_json(repo.path(), "refs/tags/r2");
    assert_eq!(
        json["data"]["entries"][0]["new_oid"].as_str(),
        Some(r2.as_str())
    );
}

#[test]
fn tg15_config_always() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "always"],
            &[],
        ),
        "config always",
    );
    assert_cli_success(&tag533_run(repo.path(), &["tag", "r3"], &[]), "tag r3");
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r3"], &[]);
    assert_cli_success(&out, "reflog exists r3");
}

#[test]
fn tg15_default_no_reflog() {
    let repo = tag533_f1();
    assert_cli_success(&tag533_run(repo.path(), &["tag", "r4"], &[]), "tag r4");
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r4"], &[]);
    assert!(!out.status.success());
}

#[test]
fn tg15_no_create_cancels() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "--create-reflog", "--no-create-reflog", "r5"],
            &[],
        ),
        "tag --create-reflog --no-create-reflog r5",
    );
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r5"], &[]);
    assert!(!out.status.success());
}

#[test]
fn tg15_config_beats_no_create() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "always"],
            &[],
        ),
        "config always",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "--no-create-reflog", "r6"], &[]),
        "tag --no-create-reflog r6",
    );
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r6"], &[]);
    assert_cli_success(&out, "reflog exists r6");
}

#[test]
fn tg15_config_true_no_reflog() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "true"],
            &[],
        ),
        "config true",
    );
    assert_cli_success(&tag533_run(repo.path(), &["tag", "r7"], &[]), "tag r7");
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r7"], &[]);
    assert!(!out.status.success());
}

#[test]
fn tg15_force_appends() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-f", "--create-reflog", "r1", "HEAD~1"],
            &[],
        ),
        "force update r1",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r1");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_force_summary() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-f", "--create-reflog", "r1", "HEAD~1"],
            &[],
        ),
        "force update r1",
    );
    let c3 = libra_stdout(&["rev-parse", "HEAD~1"], repo.path())
        .trim()
        .to_string();
    let date = tg15_commit_utc_date(repo.path(), "HEAD~1");
    let json = tg15_reflog_json(repo.path(), "refs/tags/r1");
    assert_eq!(
        json["data"]["entries"][0]["summary"].as_str(),
        Some(format!("tag: tagging {} (c3, {date})", &c3[..7]).as_str())
    );
}

#[test]
fn tg15_delete_removes() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-d", "r1"], &[]),
        "tag -d r1",
    );
    let out = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r1"], &[]);
    assert!(!out.status.success());
}

#[test]
fn tg15_reader_human() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "ann", "--create-reflog", "r2"],
            &[],
        ),
        "tag r2",
    );
    let c4 = libra_stdout(&["rev-parse", "HEAD"], repo.path())
        .trim()
        .to_string();
    let date = tg15_commit_utc_date(repo.path(), "HEAD");
    let out = tag533_run(repo.path(), &["reflog", "show", "refs/tags/r2"], &[]);
    assert_cli_success(&out, "reflog show refs/tags/r2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    let suffix = format!(": tag: tagging {} (c4, {date})", &c4[..7]);
    assert!(
        first.ends_with(&suffix),
        "first={first:?}, expected suffix={suffix:?}"
    );
}

#[test]
fn tg15_reader_nested_new_oid() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "x", "--create-reflog", "nn", "v2.0"],
            &[],
        ),
        "tag nn -> v2.0",
    );
    let nn = libra_stdout(&["rev-parse", "nn"], repo.path())
        .trim()
        .to_string();
    let json = tg15_reflog_json(repo.path(), "refs/tags/nn");
    assert_eq!(
        json["data"]["entries"][0]["new_oid"].as_str(),
        Some(nn.as_str())
    );
}

#[test]
fn tg15_reader_human_nested() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "x", "--create-reflog", "nn", "v2.0"],
            &[],
        ),
        "tag nn -> v2.0",
    );
    let v2 = libra_stdout(&["rev-parse", "v2.0"], repo.path())
        .trim()
        .to_string();
    let out = tag533_run(repo.path(), &["reflog", "show", "refs/tags/nn"], &[]);
    assert_cli_success(&out, "reflog show refs/tags/nn");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    let suffix = format!(": tag: tagging {} (other tag object)", &v2[..7]);
    assert!(
        first.ends_with(&suffix),
        "first={first:?}, expected suffix={suffix:?}"
    );
}

#[test]
fn tg15_reader_patch() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "ann", "--create-reflog", "r2"],
            &[],
        ),
        "tag r2",
    );
    let out = tag533_run(repo.path(), &["reflog", "show", "-p", "refs/tags/r2"], &[]);
    assert_cli_success(&out, "reflog show -p refs/tags/r2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|l| l == "diff --git a/f b/f"),
        "stdout={stdout}"
    );
}

#[test]
fn tg15_stale_fix_keeps_annotated() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "ann", "--create-reflog", "r2"],
            &[],
        ),
        "tag r2",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--stale-fix",
                "--expire=never",
                "--expire-unreachable=never",
                "refs/tags/r2",
            ],
            &[],
        ),
        "reflog expire --stale-fix r2",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r2");
    assert_eq!(json["data"]["count"].as_u64(), Some(1));
}

#[test]
fn tg15_stale_fix_keeps_nested() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "x", "--create-reflog", "nn", "v2.0"],
            &[],
        ),
        "tag nn",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--stale-fix",
                "--expire=never",
                "--expire-unreachable=never",
                "refs/tags/nn",
            ],
            &[],
        ),
        "reflog expire --stale-fix nn",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/nn");
    assert_eq!(json["data"]["count"].as_u64(), Some(1));
}

#[test]
fn tg15_unreachable_keeps_ancestor() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "a1", "--create-reflog", "r2", "HEAD~1"],
            &[],
        ),
        "tag r2 HEAD~1",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "-m", "a2", "r2", "HEAD"], &[]),
        "tag -f r2 HEAD",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=all",
                "refs/tags/r2",
            ],
            &[],
        ),
        "reflog expire unreachable r2",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r2");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_unreachable_keeps_reannotated() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "a", "--create-reflog", "r3"],
            &[],
        ),
        "tag r3 a",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "-m", "b", "r3"], &[]),
        "tag -f r3 b",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=all",
                "refs/tags/r3",
            ],
            &[],
        ),
        "reflog expire unreachable r3",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r3");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_unreachable_keeps_nested() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "x", "--create-reflog", "nn2", "v2.0"],
            &[],
        ),
        "tag nn2 v2.0",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "-m", "y", "nn2", "v3.0"], &[]),
        "tag -f nn2 v3.0",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=all",
                "refs/tags/nn2",
            ],
            &[],
        ),
        "reflog expire unreachable nn2",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/nn2");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_unreachable_prunes_divergent() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "c", "--create-reflog", "r4"],
            &[],
        ),
        "tag r4 c",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "-m", "d", "r4", "HEAD~2"], &[]),
        "tag -f r4 HEAD~2",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=never",
                "--expire-unreachable=all",
                "refs/tags/r4",
            ],
            &[],
        ),
        "reflog expire unreachable r4",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r4");
    assert_eq!(json["data"]["count"].as_u64(), Some(1));
}

#[test]
fn tg15_unreachable_dry_run() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "c", "--create-reflog", "r4"],
            &[],
        ),
        "tag r4 c",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "-m", "d", "r4", "HEAD~2"], &[]),
        "tag -f r4 HEAD~2",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--dry-run",
                "--expire=never",
                "--expire-unreachable=all",
                "refs/tags/r4",
            ],
            &[],
        ),
        "reflog expire --dry-run r4",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r4");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_same_value_no_append() {
    let repo = tg15_setup_r1_with_reflog();
    let before = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r1", "HEAD"], &[]),
        "same value overwrite",
    );
    let after = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_eq!(after, before);
}

#[test]
fn tg15_same_value_flag_no_append() {
    let repo = tg15_setup_r1_with_reflog();
    let before = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-f", "--create-reflog", "r1", "HEAD"],
            &[],
        ),
        "same value overwrite with --create-reflog",
    );
    let after = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_eq!(after, before);
}

#[test]
fn tg15_same_value_always_no_append() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "always"],
            &[],
        ),
        "config always",
    );
    assert_cli_success(&tag533_run(repo.path(), &["tag", "r1"], &[]), "tag r1");
    let before = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r1", "HEAD"], &[]),
        "same value overwrite under always",
    );
    let after = tg15_reflog_tuples_with_ts(repo.path(), "refs/tags/r1");
    assert_eq!(after, before);
}

#[test]
fn tg15_expired_log_stops_logging() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=all",
                "--expire-unreachable=all",
                "refs/tags/r1",
            ],
            &[],
        ),
        "expire all r1",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r1", "HEAD~1"], &[]),
        "force update after expire",
    );
    let exists = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r1"], &[]);
    assert!(!exists.status.success());
}

#[test]
fn tg15_downgrade_prep_mixed_history() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "a", "--create-reflog", "r6"],
            &[],
        ),
        "tag r6 annotated",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r6", "HEAD~1"], &[]),
        "tag -f r6 lightweight",
    );
    let before = libra_stdout(&["rev-parse", "r6"], repo.path());
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=all",
                "--expire-unreachable=all",
                "refs/tags/r6",
            ],
            &[],
        ),
        "expire all r6",
    );
    let after = libra_stdout(&["rev-parse", "r6"], repo.path());
    assert_eq!(after, before);
}

#[test]
fn tg15_downgrade_prep_mixed_cleared() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "a", "--create-reflog", "r6"],
            &[],
        ),
        "tag r6 annotated",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r6", "HEAD~1"], &[]),
        "tag -f r6 lightweight",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=all",
                "--expire-unreachable=all",
                "refs/tags/r6",
            ],
            &[],
        ),
        "expire all r6",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r6");
    assert_eq!(json["data"]["count"].as_u64(), Some(0));
}

#[test]
fn tg15_downgrade_prep_keeps_ref() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "always"],
            &[],
        ),
        "config always",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-m", "p", "r5"], &[]),
        "tag -m p r5",
    );
    let before = libra_stdout(&["rev-parse", "r5"], repo.path());
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=all",
                "--expire-unreachable=all",
                "refs/tags/r5",
            ],
            &[],
        ),
        "expire all r5",
    );
    let after = libra_stdout(&["rev-parse", "r5"], repo.path());
    assert_eq!(after, before);
}

#[test]
fn tg15_downgrade_prep_clears_reflog() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["config", "core.logAllRefUpdates", "always"],
            &[],
        ),
        "config always",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-m", "p", "r5"], &[]),
        "tag -m p r5",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &[
                "reflog",
                "expire",
                "--expire=all",
                "--expire-unreachable=all",
                "refs/tags/r5",
            ],
            &[],
        ),
        "expire all r5",
    );
    let exists = tag533_run(repo.path(), &["reflog", "exists", "refs/tags/r5"], &[]);
    assert!(!exists.status.success());
}

#[test]
fn tg15_existing_log_appends() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r1", "HEAD~1"], &[]),
        "force update without flag",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r1");
    assert_eq!(json["data"]["count"].as_u64(), Some(2));
}

#[test]
fn tg15_existing_log_beats_no_create() {
    let repo = tg15_setup_r1_with_reflog();
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "-f", "r1", "HEAD~1"], &[]),
        "force update 1",
    );
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-f", "--no-create-reflog", "r1", "HEAD~2"],
            &[],
        ),
        "force update 2 with --no-create-reflog",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/r1");
    assert_eq!(json["data"]["count"].as_u64(), Some(3));
}

#[test]
fn tg15_nested_target_summary() {
    let repo = tag533_f1();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "-m", "x", "--create-reflog", "nn", "v2.0"],
            &[],
        ),
        "tag nn -> v2.0",
    );
    let v2 = libra_stdout(&["rev-parse", "v2.0"], repo.path())
        .trim()
        .to_string();
    let json = tg15_reflog_json(repo.path(), "refs/tags/nn");
    assert_eq!(
        json["data"]["entries"][0]["summary"].as_str(),
        Some(format!("tag: tagging {} (other tag object)", &v2[..7]).as_str())
    );
}

#[test]
fn tg15_utc_date() {
    let repo = tag533_f1();
    let tree = libra_stdout(&["rev-parse", "HEAD^{tree}"], repo.path())
        .trim()
        .to_string();
    let commit_payload = format!(
        "tree {tree}\nauthor T <t@e> 1578285000 -0500\ncommitter T <t@e> 1578285000 -0500\n\nlate\n"
    );
    let mut child = base_libra_command(
        &[
            "hash-object",
            "-t",
            "commit",
            "--literally",
            "-w",
            "--stdin",
        ],
        repo.path(),
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("spawn hash-object");
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(commit_payload.as_bytes())
            .expect("write commit payload");
    }
    let ho = child.wait_with_output().expect("wait hash-object");
    assert_cli_success(&ho, "hash-object synthetic UTC commit");
    let late_oid = String::from_utf8_lossy(&ho.stdout).trim().to_string();
    assert_cli_success(
        &tag533_run(
            repo.path(),
            &["tag", "--create-reflog", "rz", &late_oid],
            &[],
        ),
        "tag --create-reflog rz <L>",
    );
    let json = tg15_reflog_json(repo.path(), "refs/tags/rz");
    assert_eq!(
        json["data"]["entries"][0]["summary"].as_str(),
        Some(format!("tag: tagging {} (late, 2020-01-06)", &late_oid[..7]).as_str())
    );
}

// ============================================================================
// TG-16: `column.tag` / `column.ui` configuration
// ============================================================================

fn tag533_fcol() -> tempfile::TempDir {
    cached_tag_fixture("tag533_fcol", build_tag533_fcol)
}

fn build_tag533_fcol() -> tempfile::TempDir {
    let repo = tempdir().expect("create Fcol tempdir");
    let root = repo.path();
    init_repo_via_cli(root);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "T"], root),
        "set user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "t@e"], root),
        "set user.email",
    );
    assert_cli_success(
        &run_libra_command(&["config", "vault.signing", "false"], root),
        "disable vault signing",
    );

    fs::write(root.join("f"), "1\n").expect("write c1 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], root),
        "commit c1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1.0"], root), "tag v1.0");

    fs::write(root.join("f"), "2\n").expect("write c2 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], root),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "m2", "v2.0"], root),
        "tag v2.0",
    );

    fs::write(root.join("f"), "3\n").expect("write c3 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c3", "--no-verify"], root),
        "commit c3",
    );

    fs::write(root.join("f"), "4\n").expect("write c4 f");
    assert_cli_success(&run_libra_command(&["add", "f"], root), "add c4");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c4", "--no-verify"], root),
        "commit c4",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-m", "m3", "v3.0"], root),
        "tag v3.0",
    );
    for name in ["v4.0", "a1", "aa1", "cba", "t210", "t211"] {
        assert_cli_success(&run_libra_command(&["tag", name], root), name);
    }
    repo
}

fn tg16_fcol_bad_tag() -> tempfile::TempDir {
    let repo = tag533_fcol();
    assert_cli_success(
        &run_libra_command(&["config", "column.tag", "bogus"], repo.path()),
        "set column.tag=bogus",
    );
    repo
}

fn tg16_fcol_bad_ui() -> tempfile::TempDir {
    let repo = tag533_fcol();
    assert_cli_success(
        &run_libra_command(&["config", "column.ui", "bogus"], repo.path()),
        "set column.ui=bogus",
    );
    repo
}

tag_refusal_gates!(
    U tg16_bad_tag_config__msg, tg16_bad_tag_config__code, tg16_bad_tag_config__exit,
      tg16_bad_tag_config__stdout, tg16_bad_tag_config__state,
      tg16_bad_tag_config__state_sentinel, tg16_bad_tag_config__json,
      tg16_bad_tag_config__machine_lines, tg16_bad_tag_config__machine_json;
    fixture = tg16_fcol_bad_tag,
    argv = &["tag", "-l"],
    extra_tags = &[],
    msg = "invalid column.tag mode 'bogus'"
);

tag_refusal_gates!(
    U tg16_bad_ui_config__msg, tg16_bad_ui_config__code, tg16_bad_ui_config__exit,
      tg16_bad_ui_config__stdout, tg16_bad_ui_config__state,
      tg16_bad_ui_config__state_sentinel, tg16_bad_ui_config__json,
      tg16_bad_ui_config__machine_lines, tg16_bad_ui_config__machine_json;
    fixture = tg16_fcol_bad_ui,
    argv = &["tag", "-l"],
    extra_tags = &[],
    msg = "invalid column.ui mode 'bogus'"
);

tag_refusal_gates!(
    U tg16_bad_tag_config_with_n__msg, tg16_bad_tag_config_with_n__code,
      tg16_bad_tag_config_with_n__exit, tg16_bad_tag_config_with_n__stdout,
      tg16_bad_tag_config_with_n__state, tg16_bad_tag_config_with_n__state_sentinel,
      tg16_bad_tag_config_with_n__json, tg16_bad_tag_config_with_n__machine_lines,
      tg16_bad_tag_config_with_n__machine_json;
    fixture = tg16_fcol_bad_tag,
    argv = &["tag", "-l", "-n"],
    extra_tags = &[],
    msg = "invalid column.tag mode 'bogus'"
);

tag_refusal_gates!(
    U tg16_bad_ui_config_with_n__msg, tg16_bad_ui_config_with_n__code,
      tg16_bad_ui_config_with_n__exit, tg16_bad_ui_config_with_n__stdout,
      tg16_bad_ui_config_with_n__state, tg16_bad_ui_config_with_n__state_sentinel,
      tg16_bad_ui_config_with_n__json, tg16_bad_ui_config_with_n__machine_lines,
      tg16_bad_ui_config_with_n__machine_json;
    fixture = tg16_fcol_bad_ui,
    argv = &["tag", "-l", "-n"],
    extra_tags = &[],
    msg = "invalid column.ui mode 'bogus'"
);

#[test]
fn tg16_tag_row_ui_dense() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.tag", "row"], &[]),
        "config column.tag=row",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "dense"], &[]),
        "config column.ui=dense",
    );
    let out = tag533_run(repo.path(), &["tag", "-l"], &[("COLUMNS", "40")]);
    assert_cli_success(&out, "tg16_tag_row_ui_dense");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1    aa1   cba   t210  t211  v1.0\nv2.0  v3.0  v4.0\n"
    );
}

#[test]
fn tg16_ui_always_row() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "always row"], &[]),
        "config column.ui='always row'",
    );
    let out = tag533_run(repo.path(), &["tag", "-l"], &[("COLUMNS", "40")]);
    assert_cli_success(&out, "tg16_ui_always_row");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1    aa1   cba   t210  t211  v1.0\nv2.0  v3.0  v4.0\n"
    );
}

#[test]
fn tg16_ui_dense_only() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "dense"], &[]),
        "config column.ui=dense",
    );
    let out = tag533_run(repo.path(), &["tag", "-l"], &[("COLUMNS", "40")]);
    assert_cli_success(&out, "tg16_ui_dense_only");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1\naa1\ncba\nt210\nt211\nv1.0\nv2.0\nv3.0\nv4.0\n"
    );
}

#[test]
fn tg16_no_column_overrides() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.tag", "row"], &[]),
        "config column.tag=row",
    );
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--no-column"],
        &[("COLUMNS", "40")],
    );
    assert_cli_success(&out, "tg16_no_column_overrides");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1\naa1\ncba\nt210\nt211\nv1.0\nv2.0\nv3.0\nv4.0\n"
    );
}

#[test]
fn tg16_n_ignores_config() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "row dense"], &[]),
        "config column.ui='row dense'",
    );
    let out = tag533_run(repo.path(), &["tag", "-l", "-n"], &[("COLUMNS", "40")]);
    assert_cli_success(&out, "tg16_n_ignores_config");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1              c4\naa1             c4\ncba             c4\nt210            c4\nt211            c4\nv1.0            c1\nv2.0            m2\nv3.0            m3\nv4.0            c4\n"
    );
}

#[test]
fn tg16_json_ignores_config() {
    let repo = tag533_fcol();
    let baseline = tag533_run(repo.path(), &["--json", "tag", "-l"], &[("COLUMNS", "40")]);
    assert_cli_success(&baseline, "baseline --json tag -l");
    let expected: Value = serde_json::from_slice(&baseline.stdout).expect("parse baseline json");

    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.tag", "row"], &[]),
        "config column.tag=row",
    );
    let out = tag533_run(repo.path(), &["--json", "tag", "-l"], &[("COLUMNS", "40")]);
    assert_cli_success(&out, "tg16_json_ignores_config");
    let actual: Value = serde_json::from_slice(&out.stdout).expect("parse actual json");
    assert_eq!(actual, expected);
}

#[test]
fn tg16_cli_always_keeps_layout() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.tag", "row"], &[]),
        "config column.tag=row",
    );
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--column=always"],
        &[("COLUMNS", "40")],
    );
    assert_cli_success(&out, "tg16_cli_always_keeps_layout");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1    aa1   cba   t210  t211  v1.0\nv2.0  v3.0  v4.0\n"
    );
}

#[test]
fn tg16_cli_layout_overrides() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.tag", "row"], &[]),
        "config column.tag=row",
    );
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--column=column"],
        &[("COLUMNS", "40")],
    );
    assert_cli_success(&out, "tg16_cli_layout_overrides");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1    cba   t211  v2.0  v4.0\naa1   t210  v1.0  v3.0\n"
    );
}

#[test]
fn tg16_config_dense_with_cli() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "dense"], &[]),
        "config column.ui=dense",
    );
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--column"],
        &[("COLUMNS", "40")],
    );
    assert_cli_success(&out, "tg16_config_dense_with_cli");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1   cba   t211  v2.0  v4.0\naa1  t210  v1.0  v3.0\n"
    );
}

#[test]
fn tg16_cli_layout_enables() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "never"], &[]),
        "config column.ui=never",
    );
    let out = tag533_run(
        repo.path(),
        &["tag", "-l", "--column=row"],
        &[("COLUMNS", "40")],
    );
    assert_cli_success(&out, "tg16_cli_layout_enables");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "a1    aa1   cba   t210  t211  v1.0\nv2.0  v3.0  v4.0\n"
    );
}

#[test]
fn tg16_create_unaffected() {
    let repo = tag533_fcol();
    assert_cli_success(
        &tag533_run(repo.path(), &["config", "column.ui", "row"], &[]),
        "config column.ui=row",
    );
    assert_cli_success(
        &tag533_run(repo.path(), &["tag", "newc"], &[("COLUMNS", "40")]),
        "tag newc",
    );
    let expected = libra_stdout(&["rev-parse", "HEAD"], repo.path());
    let actual = libra_stdout(&["rev-parse", "newc"], repo.path());
    assert_eq!(actual, expected);
}

async fn assert_concurrent_tag_force_updates_reflog_chain(extra_env: &[(&str, &str)]) {
    let repo = tempdir().expect("create concurrent tag repo tempdir");
    let root = repo.path();
    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, extra_env),
        "init repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "T"], root, extra_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "t@e"], root, extra_env),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "vault.signing", "false"], root, extra_env),
        "disable vault signing",
    );

    let mut commits = Vec::new();
    for i in 1..=4 {
        fs::write(root.join("f.txt"), format!("v{i}\n")).expect("write f.txt");
        assert_cli_success(
            &run_libra_command_with_env(&["add", "f.txt"], root, extra_env),
            "add f.txt",
        );
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", &format!("c{i}"), "--no-verify"],
                root,
                extra_env,
            ),
            "commit",
        );
        let rev = run_libra_command_with_env(&["rev-parse", "HEAD"], root, extra_env);
        assert_cli_success(&rev, "rev-parse HEAD");
        commits.push(String::from_utf8_lossy(&rev.stdout).trim().to_string());
    }

    // Seed tag v-race with reflog enabled at commits[0].
    assert_cli_success(
        &run_libra_command_with_env(
            &["tag", "--create-reflog", "v-race", &commits[0]],
            root,
            extra_env,
        ),
        "seed v-race",
    );

    // Run concurrent in-process `tag::create_with_target_and_reflog` force
    // updates directly against the storage layer so we exercise real DB /
    // Redb CAS contention without being serialized by the CLI operation lease.
    {
        let _cwd = ChangeDirGuard::new(root);
        let make_target = |oid: &str| internal_tag::TagTarget {
            id: oid.parse().expect("parse commit hash"),
            kind: git_internal::internal::object::types::ObjectType::Commit,
        };
        let t0 = make_target(&commits[0]);
        let t1 = make_target(&commits[1]);
        let t2 = make_target(&commits[2]);
        let t3 = make_target(&commits[3]);

        let mut set = tokio::task::JoinSet::new();
        for target in [t1, t2, t3, t0, t2, t3] {
            set.spawn(async move {
                internal_tag::create_with_target_and_reflog(
                    "v-race",
                    None,
                    true,
                    false,
                    Some(target),
                    true,
                )
                .await
            });
        }
        while let Some(res) = set.join_next().await {
            res.expect("join concurrent force tag task")
                .expect("concurrent force tag update should succeed");
        }

        // Concurrent non-force creation of a brand-new tag: exactly one wins,
        // every other concurrent caller sees `AlreadyExists`.
        let mut create_set = tokio::task::JoinSet::new();
        for _ in 0..4 {
            create_set.spawn(async move {
                internal_tag::create_with_target_and_reflog(
                    "v-once",
                    None,
                    false,
                    false,
                    Some(t0),
                    true,
                )
                .await
            });
        }
        let mut ok_count = 0usize;
        let mut exists_count = 0usize;
        let mut unexpected = Vec::new();
        while let Some(res) = create_set.join_next().await {
            match res.expect("join concurrent non-force tag task") {
                Ok(_) => ok_count += 1,
                Err(internal_tag::CreateTagError::AlreadyExists(_)) => exists_count += 1,
                Err(other) => unexpected.push(other.to_string()),
            }
        }
        assert_eq!(ok_count, 1, "exactly one non-force creator should succeed");
        assert_eq!(
            exists_count, 3,
            "all losing concurrent non-force creators should return AlreadyExists (unexpected: {unexpected:?})"
        );
    }

    let final_rev = run_libra_command_with_env(&["rev-parse", "v-race"], root, extra_env);
    assert_cli_success(&final_rev, "rev-parse v-race");
    let final_oid = String::from_utf8_lossy(&final_rev.stdout)
        .trim()
        .to_string();

    let log_out = run_libra_command_with_env(
        &["--json", "reflog", "show", "refs/tags/v-race"],
        root,
        extra_env,
    );
    assert_cli_success(&log_out, "reflog show refs/tags/v-race");
    let parsed: Value = serde_json::from_slice(&log_out.stdout).expect("parse reflog json");
    let entries = parsed["data"]["entries"].as_array().expect("entries array");
    assert!(
        entries.len() >= 2,
        "expected at least initial + updated reflog entries, got: {entries:?}"
    );
    assert_eq!(
        entries[0]["new_oid"].as_str(),
        Some(final_oid.as_str()),
        "newest reflog entry must match live tag target"
    );
    for (idx, entry) in entries.iter().enumerate() {
        let old_oid = entry["old_oid"].as_str().expect("old_oid");
        let new_oid = entry["new_oid"].as_str().expect("new_oid");
        assert_ne!(
            old_oid, new_oid,
            "same-target no-op must never produce a reflog entry at index {idx}"
        );
        if let Some(prev) = entries.get(idx + 1) {
            let prev_new = prev["new_oid"].as_str().expect("prev new_oid");
            assert_eq!(
                old_oid,
                prev_new,
                "reflog chain broken between entries[{idx}] and entries[{}]: {entries:?}",
                idx + 1
            );
        } else {
            assert!(
                old_oid.chars().all(|c| c == '0'),
                "oldest reflog entry must start from zero OID, got {old_oid}"
            );
        }
    }

    // Same-target force overwrite against live target must be a zero-reflog no-op.
    let count_before = entries.len();
    assert_cli_success(
        &run_libra_command_with_env(
            &["tag", "-f", "--create-reflog", "v-race", &final_oid],
            root,
            extra_env,
        ),
        "same-target force update",
    );
    let log_after = run_libra_command_with_env(
        &["--json", "reflog", "show", "refs/tags/v-race"],
        root,
        extra_env,
    );
    assert_cli_success(&log_after, "reflog show after same-target");
    let parsed_after: Value =
        serde_json::from_slice(&log_after.stdout).expect("parse reflog json after");
    assert_eq!(
        parsed_after["data"]["entries"]
            .as_array()
            .expect("entries after")
            .len(),
        count_before,
        "same-target force update must not append a reflog entry"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn tg15_concurrent_force_updates_preserve_reflog_chain_sqlite() {
    assert_concurrent_tag_force_updates_reflog_chain(&[("LIBRA_STORAGE_BACKEND", "sqlite")]).await;
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn tg15_concurrent_force_updates_preserve_reflog_chain_redb() {
    assert_concurrent_tag_force_updates_reflog_chain(&[("LIBRA_STORAGE_BACKEND", "redb")]).await;
}

#[cfg(feature = "storage-redb")]
#[test]
fn tg15_redb_multi_tag_delete_removes_refs_and_reflogs_atomically() {
    let repo = tempdir().expect("create redb multi-tag delete tempdir");
    let root = repo.path();
    let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];
    assert_cli_success(
        &run_libra_command_with_env(&["init"], root, &redb_env),
        "init redb repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "T"], root, &redb_env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "t@e"], root, &redb_env),
        "config user.email",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "vault.signing", "false"], root, &redb_env),
        "disable vault signing",
    );

    fs::write(root.join("a.txt"), "one\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], root, &redb_env),
        "add a.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], root, &redb_env),
        "commit c1",
    );

    assert_cli_success(
        &run_libra_command_with_env(&["tag", "--create-reflog", "t1"], root, &redb_env),
        "create t1 with reflog",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["tag", "--create-reflog", "t2"], root, &redb_env),
        "create t2 with reflog",
    );

    for tag_ref in ["refs/tags/t1", "refs/tags/t2"] {
        assert_cli_success(
            &run_libra_command_with_env(&["reflog", "exists", tag_ref], root, &redb_env),
            &format!("reflog exists {tag_ref} before delete"),
        );
    }

    // Mid-batch delete failpoint must roll back BOTH ref and reflog deletions.
    let fail_del = run_libra_command_with_env(
        &["tag", "-d", "t1", "t2"],
        root,
        &[
            ("LIBRA_STORAGE_BACKEND", "redb"),
            ("LIBRA_TEST_TAG_FAIL_DELETE", "1"),
        ],
    );
    assert!(
        !fail_del.status.success(),
        "LIBRA_TEST_TAG_FAIL_DELETE must abort multi-tag deletion"
    );
    for (tag_name, tag_ref) in [("t1", "refs/tags/t1"), ("t2", "refs/tags/t2")] {
        assert_cli_success(
            &run_libra_command_with_env(&["rev-parse", tag_name], root, &redb_env),
            &format!("{tag_name} ref must survive rolled-back delete"),
        );
        assert_cli_success(
            &run_libra_command_with_env(&["reflog", "exists", tag_ref], root, &redb_env),
            &format!("{tag_ref} reflog must survive rolled-back delete"),
        );
    }

    // Reflog-write failpoint must also roll back BOTH ref and reflog deletions.
    let fail_rl = run_libra_command_with_env(
        &["tag", "-d", "t1", "t2"],
        root,
        &[
            ("LIBRA_STORAGE_BACKEND", "redb"),
            ("LIBRA_TEST_TAG_FAIL_REFLOG_WRITE", "1"),
        ],
    );
    assert!(
        !fail_rl.status.success(),
        "LIBRA_TEST_TAG_FAIL_REFLOG_WRITE must abort multi-tag deletion"
    );
    for (tag_name, tag_ref) in [("t1", "refs/tags/t1"), ("t2", "refs/tags/t2")] {
        assert_cli_success(
            &run_libra_command_with_env(&["rev-parse", tag_name], root, &redb_env),
            &format!("{tag_name} ref must survive reflog failpoint"),
        );
        assert_cli_success(
            &run_libra_command_with_env(&["reflog", "exists", tag_ref], root, &redb_env),
            &format!("{tag_ref} reflog must survive reflog failpoint"),
        );
    }

    // Normal multi-tag deletion removes both refs and both reflogs atomically.
    assert_cli_success(
        &run_libra_command_with_env(&["tag", "-d", "t1", "t2"], root, &redb_env),
        "tag -d t1 t2",
    );
    for (tag_name, tag_ref) in [("t1", "refs/tags/t1"), ("t2", "refs/tags/t2")] {
        let rev = run_libra_command_with_env(&["rev-parse", tag_name], root, &redb_env);
        assert!(
            !rev.status.success(),
            "{tag_name} ref must be deleted after tag -d t1 t2"
        );
        let exists = run_libra_command_with_env(&["reflog", "exists", tag_ref], root, &redb_env);
        assert_eq!(
            exists.status.code(),
            Some(1),
            "{tag_ref} reflog must be deleted atomically with tag"
        );
    }
}

/// GIC-12 AC2 / Comment #1 (`TC-2987`, `t7004-tag.sh#94`): `tag -s -F sigmsgfile file-signed-tag`
/// survives transient storage-type lock contention (2s) and, when lock contention exceeds the
/// busy budget (6.5s), NEVER misreports `failed to read storage configuration for LIBRA_STORAGE_TYPE`
/// (instead naming the busy repository database / pending object-index repair queue).
#[test]
fn tc2987_signed_tag_under_storage_busy_never_reports_storage_type() {
    // Part 1: 2s busy lock is waited out and `tag -s -F` succeeds.
    let repo1 = create_committed_repo_via_cli();
    let sigmsg1 = repo1.path().join("sigmsgfile");
    fs::write(&sigmsg1, "Signed tag message from file\n").expect("write sigmsgfile");
    let ok_out = run_libra_command_with_env(
        &[
            "tag",
            "-s",
            "-F",
            sigmsg1.to_str().expect("utf8 path"),
            "file-signed-tag",
        ],
        repo1.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_STORAGE_TYPE_READ_LOCK_MS", "2000"),
        ],
    );
    let ok_stderr = String::from_utf8_lossy(&ok_out.stderr);
    assert!(
        ok_stderr.contains("failpoint: storage-type-read-lock engaged"),
        "expected failpoint engagement during tag -s:\n{ok_stderr}"
    );
    assert_cli_success(&ok_out, "TC-2987 tag -s must survive 2s storage busy lock");
    assert_cli_success(
        &run_libra_command(
            &["rev-parse", "--verify", "refs/tags/file-signed-tag"],
            repo1.path(),
        ),
        "file-signed-tag ref exists",
    );

    // Part 2: 6.5s busy lock exceeds the 5s busy budget -> fails closed naming the busy
    // repository database / pending object-index repair queue and NEVER LIBRA_STORAGE_TYPE.
    let repo2 = create_committed_repo_via_cli();
    let sigmsg2 = repo2.path().join("sigmsgfile");
    fs::write(&sigmsg2, "Signed tag message from file\n").expect("write sigmsgfile");
    let fail_out = run_libra_command_with_env(
        &[
            "tag",
            "-s",
            "-F",
            sigmsg2.to_str().expect("utf8 path"),
            "file-signed-tag",
        ],
        repo2.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_STORAGE_TYPE_READ_LOCK_MS", "6500"),
        ],
    );
    let fail_stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        !fail_out.status.success(),
        "tag -s held past busy budget must fail closed; stderr:\n{fail_stderr}"
    );
    assert!(
        fail_stderr.contains("failpoint: storage-type-read-lock engaged"),
        "expected failpoint engagement during past-budget tag -s:\n{fail_stderr}"
    );
    assert!(
        !fail_stderr.contains("LIBRA_STORAGE_TYPE"),
        "TC-2987 tag -s must never misreport LIBRA_STORAGE_TYPE:\n{fail_stderr}"
    );
    assert!(
        fail_stderr.contains("repository database is busy")
            && fail_stderr.contains("object-index repair"),
        "TC-2987 tag -s busy failure must name busy repository database and repair queue:\n{fail_stderr}"
    );
}

/// RBT-01 (#533 / TC-2853, TC-2932): `%(trailers[:opts])` and `%(tag)` in
/// `libra tag --list --format=...`.
#[test]
fn rbt01_tag_trailers_and_tag_atoms_tc2853_tc2932() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    fs::write(p.join("note.txt"), "hello\n").expect("write note");
    assert_cli_success(&run_libra_command(&["add", "note.txt"], p), "add note");
    assert_cli_success(
        &run_libra_command(
            &[
                "commit",
                "-m",
                "Commit subj\n\nSigned-off-by: Commit Author <ca@example.com>\n",
                "--no-verify",
            ],
            p,
        ),
        "commit with trailer",
    );

    // Lightweight tag: %(tag) is empty, %(trailers) reads commit trailers.
    assert_cli_success(&run_libra_command(&["tag", "lw-t1"], p), "lightweight tag");

    // Annotated tag with multi-line + non-trailer block.
    let ann_msg = "Tag subj\n\nBody.\n\nSigned-off-by: Alice <alice@example.com>\nReviewed-by: Bob\n  line2\nnot a trailer\nAcked-by: Carol <carol@example.com>\n";
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", ann_msg, "ann-t1"], p),
        "annotated tag",
    );

    let tag_out = |args: &[&str]| -> String {
        let out = run_libra_command(args, p);
        assert_cli_success(&out, &format!("tag {args:?}"));
        String::from_utf8_lossy(&out.stdout).to_string()
    };

    // TC-2932: %(tag) renders header tag name for annotated tags, empty for lightweight.
    assert_eq!(
        tag_out(&["tag", "--list", "--format=tagname : %(tag)", "ann-t1"]),
        "tagname : ann-t1\n"
    );
    assert_eq!(
        tag_out(&["tag", "--list", "--format=tagname : %(tag)", "lw-t1"]),
        "tagname : \n"
    );

    // TC-2853: %(trailers) default and option combinations.
    assert_eq!(
        tag_out(&["tag", "--list", "--format=%(trailers)", "ann-t1"]),
        "Signed-off-by: Alice <alice@example.com>\nReviewed-by: Bob\n  line2\nnot a trailer\nAcked-by: Carol <carol@example.com>\n\n"
    );
    assert_eq!(
        tag_out(&[
            "tag",
            "--list",
            "--format=%(trailers:only,unfold,valueonly,separator=%x2c )",
            "ann-t1",
        ]),
        "Alice <alice@example.com>, Bob line2, Carol <carol@example.com>\n"
    );
    assert_eq!(
        tag_out(&[
            "tag",
            "--list",
            "--format=%(trailers:key=Signed-off-by,keyonly,separator=;)",
            "ann-t1",
        ]),
        "Signed-off-by\n"
    );
    assert_eq!(
        tag_out(&[
            "tag",
            "--list",
            "--format=%(trailers:key=Signed-off-by,key_value_separator= => ,separator=;)",
            "lw-t1",
        ]),
        "Signed-off-by => Commit Author <ca@example.com>\n"
    );

    // Invalid trailer argument fails with exit 128.
    let bad = run_libra_command(&["tag", "--list", "--format=%(trailers:invalid_opt)"], p);
    assert_eq!(bad.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unknown %(trailers) argument: invalid_opt")
    );
}

/// RBT-01 (#533 / TC-2863): commit ancestry cycles introduced via `replace --graft`
/// are detected and rejected with exit 128 (`fatal: commit ancestry contains a cycle`).
#[test]
fn rbt01_tag_ancestry_cycle_detection_tc2863() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let first = libra_stdout(&["rev-parse", "HEAD"], p).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "cycle-first"], p),
        "tag cycle-first",
    );

    fs::write(p.join("f2.txt"), "2\n").expect("write f2");
    assert_cli_success(&run_libra_command(&["add", "f2.txt"], p), "add f2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], p),
        "commit second",
    );
    let second = libra_stdout(&["rev-parse", "HEAD"], p).trim().to_string();
    assert_cli_success(
        &run_libra_command(&["tag", "cycle-second"], p),
        "tag cycle-second",
    );

    // Graft `first` to have parent `second`, creating cycle: second -> first -> second.
    assert_cli_success(
        &run_libra_command(&["replace", "--graft", &first, &second], p),
        "replace --graft first -> second",
    );

    for args in [
        vec!["tag", "--contains", &second, "--list", "cycle-*"],
        vec!["tag", "--no-contains", &second, "--list", "cycle-*"],
        vec!["tag", "--merged", &second, "--list", "cycle-*"],
        vec!["tag", "--no-merged", &second, "--list", "cycle-*"],
        vec!["for-each-ref", "--contains", &second],
        vec!["for-each-ref", "--merged", &second],
    ] {
        let out = run_libra_command(&args, p);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 on cycle for {args:?}; stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("commit ancestry contains a cycle"),
            "expected cycle diagnostic for {args:?}; got stderr={stderr:?}"
        );
    }
}

/// RBT-01 (#533 / TC-2919): `refs/tags/*` D/F namespace conflict (`foo` vs
/// `foo/bar` in both directions) fails atomically with exit 128, and preserves
/// `.libra/TAG_EDITMSG` when tag creation via editor fails (unlinking only on success).
#[cfg(unix)]
#[test]
fn rbt01_tag_df_conflict_and_preserve_editmsg_tc2919() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let editor = p.join("fake-editor.sh");
    fs::write(
        &editor,
        "#!/bin/sh\nprintf 'Tag message written by editor\\n' > \"$1\"\n",
    )
    .expect("write fake editor");
    fs::set_permissions(&editor, fs::Permissions::from_mode(0o755)).expect("chmod editor");
    let editor_str = editor.to_string_lossy().to_string();

    // 1. Existing `foo` blocks `foo/bar` (lightweight and annotated via editor, even with -f).
    assert_cli_success(&run_libra_command(&["tag", "foo"], p), "create tag foo");

    let lw_conflict = run_libra_command(&["tag", "foo/bar"], p);
    assert_eq!(lw_conflict.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&lw_conflict.stderr)
            .contains("cannot lock ref 'refs/tags/foo/bar'"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&lw_conflict.stderr)
    );

    let editmsg_path = p.join(".libra/TAG_EDITMSG");
    for args in [
        &["tag", "-a", "foo/bar"][..],
        &["tag", "-f", "-a", "foo/bar"][..],
    ] {
        let _ = fs::remove_file(&editmsg_path);
        let out = run_libra_command_with_env(args, p, &[("EDITOR", &editor_str)]);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for {args:?}; stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cannot lock ref 'refs/tags/foo/bar'"),
            "missing D/F conflict diagnostic: {stderr}"
        );
        assert!(
            stderr.contains("The tag message has been left in"),
            "missing TAG_EDITMSG preservation hint: {stderr}"
        );
        assert!(
            editmsg_path.exists(),
            "TC-2919: TAG_EDITMSG must NOT be unlinked when tag creation fails"
        );
        let saved = fs::read_to_string(&editmsg_path).expect("read TAG_EDITMSG");
        assert_eq!(saved, "Tag message written by editor\n");
    }

    // 2. Successful editor tag creation unlinks TAG_EDITMSG.
    let ok = run_libra_command_with_env(&["tag", "-a", "clean-ok"], p, &[("EDITOR", &editor_str)]);
    assert_cli_success(&ok, "tag -a clean-ok via editor");
    assert!(
        !editmsg_path.exists(),
        "TAG_EDITMSG must be unlinked after successful tag creation"
    );

    // 3. Reverse direction: existing `dir/leaf` blocks `dir`.
    assert_cli_success(
        &run_libra_command(&["tag", "dir/leaf"], p),
        "create tag dir/leaf",
    );
    let rev_lw = run_libra_command(&["tag", "dir"], p);
    assert_eq!(rev_lw.status.code(), Some(128));
    assert!(
        String::from_utf8_lossy(&rev_lw.stderr).contains("cannot lock ref 'refs/tags/dir'"),
        "unexpected reverse stderr: {}",
        String::from_utf8_lossy(&rev_lw.stderr)
    );
    let rev_ann = run_libra_command_with_env(&["tag", "-a", "dir"], p, &[("EDITOR", &editor_str)]);
    assert_eq!(rev_ann.status.code(), Some(128));
    assert!(
        editmsg_path.exists(),
        "TAG_EDITMSG must remain after reverse D/F conflict"
    );

    // Original tags remain intact.
    assert_cli_success(
        &run_libra_command(&["show-ref", "--verify", "refs/tags/foo"], p),
        "refs/tags/foo intact",
    );
    assert_cli_success(
        &run_libra_command(&["show-ref", "--verify", "refs/tags/dir/leaf"], p),
        "refs/tags/dir/leaf intact",
    );
}

/// RBT-01 (#533 / TC-2906): `libra pack-refs --all` packs tags (including peeled
/// annotated tags) and `libra tag --list --sort=version:tag vsample-*` succeeds.
#[test]
fn rbt01_pack_refs_and_version_sort_tc2906() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "v10", "vsample-10.0"], p),
        "tag vsample-10.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "v2", "vsample-2.0"], p),
        "tag vsample-2.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "-m", "v1", "vsample-1.0"], p),
        "tag vsample-1.0",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "vsample-0.9"], p),
        "lightweight tag vsample-0.9",
    );

    assert_cli_success(
        &run_libra_command(&["pack-refs", "--all"], p),
        "pack-refs --all",
    );
    let packed = fs::read_to_string(p.join(".libra/packed-refs")).expect("read packed-refs");
    assert!(
        packed.contains("refs/tags/vsample-10.0") && packed.contains("\n^"),
        "packed-refs should contain packed annotated tags with peeled ^oid lines:\n{packed}"
    );

    let sorted = run_libra_command(&["tag", "--list", "--sort=version:tag", "vsample-*"], p);
    assert_cli_success(&sorted, "tag --list --sort=version:tag vsample-*");
    let lines: Vec<&str> = std::str::from_utf8(&sorted.stdout)
        .expect("utf8")
        .lines()
        .collect();
    assert_eq!(
        lines,
        vec!["vsample-0.9", "vsample-1.0", "vsample-2.0", "vsample-10.0"]
    );
}

/// RBT-01 (#533 / TC-2932, TC-2945, TC-2955, TC-2964): external GPG signing &
/// verification honors `gpg.program`, `GNUPGHOME`, `user.signingkey`, and `-u`.
#[cfg(unix)]
#[test]
fn rbt01_tag_external_gpg_interop_tc2945_tc2955_tc2964() {
    use std::os::unix::fs::PermissionsExt;

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let gpghome = p.join("gpghome");
    fs::create_dir_all(&gpghome).expect("create gpghome");
    let trace_file = p.join("gpg-args.log");
    let fake_gpg = p.join("fake-gpg.sh");
    let script = format!(
        "#!/bin/sh\n\
         echo \"$*\" >> '{}'\n\
         case \"$*\" in\n\
           *--verify*)\n\
             if [ ! -d \"$GNUPGHOME\" ]; then\n\
               echo 'gpg: cannot check signature: No public key' >&2\n\
               exit 2\n\
             fi\n\
             echo '[GNUPG:] GOODSIG 1122334455667788 Committer <committer@example.com>'\n\
             echo '[GNUPG:] VALIDSIG 1122334455667788112233445566778811223344 2026-01-01 1700000000 0 4 0 1 8 00 1122334455667788112233445566778811223344'\n\
             echo 'gpg: Good signature from \"Committer <committer@example.com>\"' >&2\n\
             exit 0\n\
             ;;\n\
           *BobTheMouse*)\n\
             echo 'gpg: skipped \"BobTheMouse\": No secret key' >&2\n\
             echo 'gpg: signing failed: No secret key' >&2\n\
             exit 2\n\
             ;;\n\
           *)\n\
             echo '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 1122334455667788' >&2\n\
             printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake-tag-sig\\n-----END PGP SIGNATURE-----\\n'\n\
             exit 0\n\
             ;;\n\
         esac\n",
        trace_file.display()
    );
    fs::write(&fake_gpg, script).expect("write fake gpg");
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).expect("chmod fake gpg");

    let gpg_str = fake_gpg.to_string_lossy().to_string();
    let gpghome_str = gpghome.to_string_lossy().to_string();
    assert_cli_success(
        &run_libra_command(&["config", "gpg.program", &gpg_str], p),
        "config gpg.program",
    );

    // TC-2964: invalid user.signingkey=BobTheMouse fails closed.
    assert_cli_success(
        &run_libra_command(&["config", "user.signingkey", "BobTheMouse"], p),
        "config user.signingkey=BobTheMouse",
    );
    let bad_sign = run_libra_command_with_env(
        &["tag", "-s", "-m", "bad key tag", "bad-signed"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert!(
        !bad_sign.status.success(),
        "TC-2964: invalid signingkey must fail closed"
    );
    assert!(
        !run_libra_command(&["show-ref", "--verify", "refs/tags/bad-signed"], p)
            .status
            .success(),
        "failed signing must not create tag ref"
    );

    // TC-2955: explicit `-u committer@example.com` overrides user.signingkey and passes key to GPG.
    let good_sign = run_libra_command_with_env(
        &[
            "tag",
            "-u",
            "committer@example.com",
            "-m",
            "Signed with explicit key",
            "signed-u",
        ],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert_cli_success(&good_sign, "TC-2955 tag -u committer@example.com");
    let trace = fs::read_to_string(&trace_file).expect("read gpg trace");
    assert!(
        trace.contains("committer@example.com"),
        "expected -u key in gpg invocation trace:\n{trace}"
    );

    // TC-2932: `tag -v --format='tagname : %(tag)'` verifies via external GPG and formats %(tag).
    let verify_ok = run_libra_command_with_env(
        &["tag", "-v", "--format=tagname : %(tag)", "signed-u"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert_cli_success(&verify_ok, "TC-2932 tag -v --format='tagname : %(tag)'");
    assert_eq!(
        String::from_utf8_lossy(&verify_ok.stdout),
        "tagname : signed-u\n"
    );

    // TC-2945: removing GNUPGHOME causes `tag -v` to fail closed.
    fs::remove_dir_all(&gpghome).expect("rm -rf gpghome");
    let verify_missing = run_libra_command_with_env(
        &["tag", "-v", "signed-u"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert!(
        !verify_missing.status.success(),
        "TC-2945: tag -v must fail when GNUPGHOME keyring is removed"
    );
}

/// RBT-01 (#533 / TC-2932, TC-2945, TC-2955, TC-2964): real external `gpg`
/// keygen + `tag -u` + `tag -v` + missing `GNUPGHOME` verification failure.
#[cfg(unix)]
#[test]
fn rbt01_tag_real_gpg_sign_and_verify() {
    use std::{os::unix::fs::PermissionsExt, process::Command};

    if Command::new("gpg").arg("--version").output().is_err() {
        return;
    }

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // Short /tmp path for gpg-agent socket compatibility.
    let gpghome_dir = tempdir().expect("tempdir for gpghome");
    fs::set_permissions(gpghome_dir.path(), fs::Permissions::from_mode(0o700))
        .expect("chmod 700 gpghome");
    let gpghome_str = gpghome_dir.path().to_string_lossy().to_string();

    let keygen_out = Command::new("gpg")
        .env("GNUPGHOME", &gpghome_str)
        .args([
            "--batch",
            "--passphrase",
            "",
            "--quick-generate-key",
            "Committer <committer@example.com>",
            "default",
            "default",
            "never",
        ])
        .output()
        .expect("run gpg quick-generate-key");
    if !keygen_out.status.success() {
        return;
    }

    // TC-2964: invalid signingkey fails closed against real gpg.
    assert_cli_success(
        &run_libra_command(&["config", "user.signingkey", "BobTheMouse"], p),
        "set BobTheMouse",
    );
    let bad = run_libra_command_with_env(
        &["tag", "-s", "-m", "bad", "real-bad"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert!(
        !bad.status.success(),
        "TC-2964: real gpg must reject unknown signingkey BobTheMouse"
    );

    // TC-2955: explicit `-u committer@example.com` signs with the real key.
    let signed = run_libra_command_with_env(
        &[
            "tag",
            "-u",
            "committer@example.com",
            "-m",
            "Real GPG tag\n",
            "real-signed",
        ],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert_cli_success(&signed, "TC-2955 real gpg tag -u");

    // TC-2932: `tag -v --format='tagname : %(tag)'` verifies via real gpg.
    let verified = run_libra_command_with_env(
        &["tag", "-v", "--format=tagname : %(tag)", "real-signed"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert_cli_success(&verified, "TC-2932 real gpg tag -v");
    assert_eq!(
        String::from_utf8_lossy(&verified.stdout),
        "tagname : real-signed\n"
    );

    // TC-2945: removing GNUPGHOME makes `tag -v` fail.
    let _ = Command::new("gpgconf")
        .env("GNUPGHOME", &gpghome_str)
        .args(["--kill", "gpg-agent"])
        .output();
    fs::remove_dir_all(gpghome_dir.path()).expect("rm -rf gpghome");
    let after_rm = run_libra_command_with_env(
        &["tag", "-v", "real-signed"],
        p,
        &[("GNUPGHOME", &gpghome_str)],
    );
    assert!(
        !after_rm.status.success(),
        "TC-2945: real gpg tag -v must fail after GNUPGHOME removal"
    );
}

/// RBT-01 (#533): SSH tag signing & verification (`gpg.format=ssh`,
/// `user.signingkey`, `gpg.ssh.allowedSignersFile`).
#[cfg(unix)]
#[test]
fn rbt01_tag_ssh_signing_and_verification() {
    use std::process::Command;

    if Command::new("ssh-keygen").arg("-?").output().is_err() {
        return;
    }

    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    let key_path = p.join("test_ed25519");
    let keygen = Command::new("ssh-keygen")
        .args([
            "-t",
            "ed25519",
            "-N",
            "",
            "-C",
            "ssh-tagger@example.com",
            "-f",
            key_path.to_str().expect("utf8 key path"),
        ])
        .output()
        .expect("run ssh-keygen");
    assert!(
        keygen.status.success(),
        "ssh-keygen failed: {}",
        String::from_utf8_lossy(&keygen.stderr)
    );
    let pub_key = fs::read_to_string(p.join("test_ed25519.pub")).expect("read pubkey");
    let allowed_signers = p.join("allowed_signers");
    fs::write(
        &allowed_signers,
        format!("ssh-tagger@example.com {}", pub_key.trim()),
    )
    .expect("write allowed_signers");

    assert_cli_success(
        &run_libra_command(&["config", "gpg.format", "ssh"], p),
        "config gpg.format ssh",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "user.signingkey",
                key_path.to_str().expect("utf8 key"),
            ],
            p,
        ),
        "config user.signingkey",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "gpg.ssh.allowedSignersFile",
                allowed_signers.to_str().expect("utf8 allowed"),
            ],
            p,
        ),
        "config gpg.ssh.allowedSignersFile",
    );

    assert_cli_success(
        &run_libra_command(&["tag", "-s", "-m", "SSH signed release", "ssh-v1"], p),
        "tag -s ssh-v1",
    );
    let raw_tag = libra_stdout(&["cat-file", "-p", "refs/tags/ssh-v1"], p);
    assert!(
        raw_tag.contains("-----BEGIN SSH SIGNATURE-----"),
        "expected SSH signature block in tag object:\n{raw_tag}"
    );

    let verify_ok = run_libra_command(&["tag", "-v", "--format=tagname : %(tag)", "ssh-v1"], p);
    assert_cli_success(&verify_ok, "tag -v ssh-v1");
    assert_eq!(
        String::from_utf8_lossy(&verify_ok.stdout),
        "tagname : ssh-v1\n"
    );

    // Clearing allowedSignersFile makes verification fail closed.
    fs::write(&allowed_signers, "").expect("empty allowed_signers");
    let verify_fail = run_libra_command(&["tag", "-v", "ssh-v1"], p);
    assert!(
        !verify_fail.status.success(),
        "SSH tag verification must fail when signer is not in allowedSignersFile"
    );
}
