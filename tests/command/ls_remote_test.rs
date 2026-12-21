use std::{path::Path, str::FromStr};

use git_internal::{
    hash::{HashKind, ObjectHash, set_hash_kind_for_test},
    internal::object::{
        signature::{Signature, SignatureType},
        tag::Tag as GitTag,
        types::ObjectType,
    },
};
use libra::{
    command::save_object_to_storage,
    utils::{client_storage::ClientStorage, util::ROOT_DIR},
};

use super::*;

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_ls_remote_ssh_publickey_auth_diagnostic() {
    let outside = tempdir().expect("failed to create SSH auth fixture root");
    let ssh = create_ssh_publickey_auth_failure_script(outside.path());
    for mode in SSH_PUBLICKEY_AUTH_OUTPUT_MODES {
        assert_ssh_publickey_auth_failure(
            &["ls-remote", "git@fixture.invalid:repo"],
            outside.path(),
            &ssh,
            mode,
        );
    }
}

#[test]
fn ls_remote_local_path_lists_head_and_branch_outside_repo() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");

    let remote_path = remote.path().to_string_lossy().to_string();
    let output = run_libra_command(&["ls-remote", &remote_path], outside.path());
    assert_cli_success(
        &output,
        "ls-remote local path should succeed outside a repo",
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\tHEAD"),
        "expected HEAD in ls-remote output, got: {stdout}"
    );
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected main branch in ls-remote output, got: {stdout}"
    );
}

#[test]
fn ls_remote_local_sha256_repo_lists_refs_outside_repo() {
    let remote = tempdir().expect("failed to create remote repository root");
    let output = run_libra_command(&["init", "--object-format", "sha256"], remote.path());
    assert_cli_success(&output, "failed to initialize sha256 repository");
    configure_identity_via_cli(remote.path());

    std::fs::write(remote.path().join("tracked.txt"), "tracked\n")
        .expect("failed to create tracked file");
    let output = run_libra_command(&["add", "tracked.txt"], remote.path());
    assert_cli_success(&output, "failed to add tracked file");
    let output = run_libra_command(&["commit", "-m", "base", "--no-verify"], remote.path());
    assert_cli_success(&output, "failed to create initial commit");

    let outside = tempdir().expect("failed to create outside cwd");
    let remote_path = remote.path().to_string_lossy().to_string();
    let output = run_libra_command(&["ls-remote", &remote_path], outside.path());
    assert_cli_success(
        &output,
        "ls-remote local sha256 path should succeed outside a repo",
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let main_line = stdout
        .lines()
        .find(|line| line.ends_with("\trefs/heads/main"))
        .unwrap_or_else(|| panic!("expected main branch in ls-remote output, got: {stdout}"));
    let (hash, _) = main_line
        .split_once('\t')
        .expect("ls-remote ref line should be tab-separated");
    assert_eq!(hash.len(), 64, "expected sha256 ref hash, got: {stdout}");
}

#[test]
fn ls_remote_resolves_configured_remote_name() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(&["remote", "add", "origin", &remote_path], local.path());
    assert_cli_success(&output, "remote add should succeed");

    let output = run_libra_command(&["ls-remote", "origin"], local.path());
    assert_cli_success(&output, "ls-remote origin should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected configured remote main branch, got: {stdout}"
    );
}

#[test]
fn ls_remote_prefers_configured_remote_over_same_named_local_directory() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(&["remote", "add", "origin", &remote_path], local.path());
    assert_cli_success(&output, "remote add should succeed");
    std::fs::create_dir(local.path().join("origin"))
        .expect("failed to create path-shaped remote-name directory");

    let output = run_libra_command(&["ls-remote", "origin"], local.path());
    assert_cli_success(
        &output,
        "ls-remote origin should resolve the configured remote",
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected configured remote refs despite local origin/ directory, got: {stdout}"
    );
}

#[test]
fn ls_remote_heads_pattern_filters_refs() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(
        &["ls-remote", "--heads", &remote_path, "main"],
        outside.path(),
    );
    assert_cli_success(&output, "ls-remote --heads main should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected main branch in filtered output, got: {stdout}"
    );
    assert!(
        !stdout.contains("\tHEAD"),
        "--heads should not include HEAD, got: {stdout}"
    );
}

#[test]
fn ls_remote_heads_and_tags_returns_union() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let tag_output = run_libra_command(&["tag", "v1.0"], remote.path());
    assert_cli_success(&tag_output, "tag creation should succeed");
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(
        &["ls-remote", "--heads", "--tags", &remote_path],
        outside.path(),
    );
    assert_cli_success(&output, "ls-remote --heads --tags should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected branch ref in union output, got: {stdout}"
    );
    assert!(
        stdout.contains("\trefs/tags/v1.0"),
        "expected tag ref in union output, got: {stdout}"
    );
    assert!(
        !stdout.contains("\tHEAD"),
        "combined heads/tags filters should exclude HEAD, got: {stdout}"
    );
}

#[test]
fn ls_remote_tags_lists_local_libra_tags() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let tag_output = run_libra_command(&["tag", "v1.0"], remote.path());
    assert_cli_success(&tag_output, "tag creation should succeed");
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(&["ls-remote", "--tags", &remote_path], outside.path());
    assert_cli_success(&output, "ls-remote --tags should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/tags/v1.0"),
        "expected local Libra tag ref, got: {stdout}"
    );
}

fn issue1263_storage_backends() -> Vec<&'static str> {
    #[allow(unused_mut)]
    let mut backends = Vec::new();
    #[cfg(feature = "storage-sqlite")]
    backends.push("sqlite");
    #[cfg(feature = "storage-redb")]
    backends.push("redb");
    assert!(!backends.is_empty(), "a storage backend must be compiled");
    backends
}

fn run_issue1263_command(args: &[&str], cwd: &Path, backend: &str) -> std::process::Output {
    run_libra_command_with_env(args, cwd, &[("LIBRA_STORAGE_BACKEND", backend)])
}

fn create_issue1263_committed_repo(backend: &str) -> tempfile::TempDir {
    let repo = tempdir().expect("failed to create Issue 1263 repository");
    assert_cli_success(
        &run_issue1263_command(&["init"], repo.path(), backend),
        "init Issue 1263 repository",
    );
    assert_cli_success(
        &run_issue1263_command(&["config", "user.name", "Test User"], repo.path(), backend),
        "configure Issue 1263 user.name",
    );
    assert_cli_success(
        &run_issue1263_command(
            &["config", "user.email", "test@example.com"],
            repo.path(),
            backend,
        ),
        "configure Issue 1263 user.email",
    );
    std::fs::write(repo.path().join("tracked.txt"), "tracked\n")
        .expect("failed to write Issue 1263 tracked file");
    assert_cli_success(
        &run_issue1263_command(&["add", "tracked.txt"], repo.path(), backend),
        "add Issue 1263 tracked file",
    );
    assert_cli_success(
        &run_issue1263_command(
            &["commit", "-m", "base", "--no-verify"],
            repo.path(),
            backend,
        ),
        "commit Issue 1263 base",
    );
    repo
}

fn issue1263_head_oid(repo: &Path, backend: &str) -> String {
    let output = run_issue1263_command(&["rev-parse", "HEAD"], repo, backend);
    assert_cli_success(&output, "resolve Issue 1263 HEAD");
    String::from_utf8(output.stdout)
        .expect("HEAD OID should be UTF-8")
        .trim()
        .to_string()
}

#[test]
fn ls_remote_issue1263_default_tag_order_is_bytewise() {
    for backend in issue1263_storage_backends() {
        let remote = create_issue1263_committed_repo(backend);
        for tag in ["mark", "mark1.1", "mark1.2", "mark1.10"] {
            assert_cli_success(
                &run_issue1263_command(&["tag", tag], remote.path(), backend),
                "create Issue 1263 tag",
            );
        }
        let head_oid = issue1263_head_oid(remote.path(), backend);
        let remote_path = remote.path().to_string_lossy().to_string();
        let outside = tempdir().expect("failed to create Issue 1263 caller directory");

        let output = run_issue1263_command(
            &["ls-remote", "--tags", &remote_path],
            outside.path(),
            backend,
        );
        assert_cli_success(&output, "ls-remote Issue 1263 default tag order");
        let stdout = String::from_utf8(output.stdout).expect("ls-remote output should be UTF-8");
        let expected = ["mark", "mark1.1", "mark1.10", "mark1.2"]
            .map(|tag| format!("{head_oid}\trefs/tags/{tag}\n"))
            .concat();
        assert_eq!(stdout, expected, "default order on {backend}");

        let output = run_issue1263_command(
            &[
                "ls-remote",
                "--tags",
                "--sort=version:refname",
                &remote_path,
            ],
            outside.path(),
            backend,
        );
        assert_cli_success(&output, "ls-remote Issue 1263 explicit version order");
        let stdout = String::from_utf8(output.stdout).expect("ls-remote output should be UTF-8");
        let expected = ["mark", "mark1.1", "mark1.2", "mark1.10"]
            .map(|tag| format!("{head_oid}\trefs/tags/{tag}\n"))
            .concat();
        assert_eq!(stdout, expected, "explicit version order on {backend}");
    }
}

#[tokio::test]
async fn ls_remote_issue1263_filtered_symref_matches_git() {
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_write,
    };

    for backend in issue1263_storage_backends() {
        let remote = create_issue1263_committed_repo(backend);
        let head_oid = issue1263_head_oid(remote.path(), backend);
        assert_cli_success(
            &run_issue1263_command(&["tag", "unrelated"], remote.path(), backend),
            "create filtered-out Issue 1263 tag",
        );

        let store = open_git_store_read_write(&remote.path().join(".libra"))
            .await
            .expect("open Issue 1263 git store");
        store
            .update_ref_cas(
                &RefKey::RemoteHead {
                    remote: "origin".to_string(),
                },
                None,
                Some(&RefTarget::Symbolic("main".to_string())),
                &[],
            )
            .await
            .expect("insert Issue 1263 remote HEAD");
        store
            .update_ref_cas(
                &RefKey::RemoteBranch {
                    remote: "origin".to_string(),
                    name: "refs/remotes/origin/main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(head_oid.clone())),
                &[],
            )
            .await
            .expect("insert Issue 1263 remote branch");
        drop(store);

        let remote_path = remote.path().to_string_lossy().to_string();
        let outside = tempdir().expect("failed to create Issue 1263 caller directory");
        let output = run_issue1263_command(
            &["ls-remote", "--symref", &remote_path, "HEAD"],
            outside.path(),
            backend,
        );
        assert_cli_success(&output, "ls-remote Issue 1263 filtered symrefs");
        let stdout = String::from_utf8(output.stdout).expect("ls-remote output should be UTF-8");
        let expected = format!(
            "ref: refs/heads/main\tHEAD\n\
             {head_oid}\tHEAD\n\
             ref: refs/remotes/origin/main\trefs/remotes/origin/HEAD\n\
             {head_oid}\trefs/remotes/origin/HEAD\n"
        );
        assert_eq!(stdout, expected, "filtered symref output on {backend}");
    }
}

#[test]
fn ls_remote_tags_lists_peeled_annotated_tag_for_local_libra_remote() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let tag_output = run_libra_command(&["tag", "-m", "Release v1.0", "v1.0"], remote.path());
    assert_cli_success(&tag_output, "annotated tag creation should succeed");
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(&["ls-remote", "--tags", &remote_path], outside.path());
    assert_cli_success(&output, "ls-remote --tags should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/tags/v1.0\n"),
        "expected annotated tag object ref, got: {stdout}"
    );
    assert!(
        stdout.contains("\trefs/tags/v1.0^{}\n"),
        "expected peeled annotated tag ref, got: {stdout}"
    );

    let refs_output = run_libra_command(
        &["ls-remote", "--tags", "--refs", &remote_path],
        outside.path(),
    );
    assert_cli_success(&refs_output, "ls-remote --tags --refs should succeed");

    let refs_stdout = String::from_utf8_lossy(&refs_output.stdout);
    assert!(
        !refs_stdout.contains("\trefs/tags/v1.0^{}\n"),
        "--refs should suppress peeled annotated tag refs, got: {refs_stdout}"
    );
}

#[test]
fn ls_remote_tags_recursively_peels_nested_annotated_tag_for_local_libra_remote() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let tag_output = run_libra_command(&["tag", "-m", "Inner release", "inner"], remote.path());
    assert_cli_success(&tag_output, "inner annotated tag creation should succeed");
    let (commit_hash, inner_tag_hash, outer_tag_hash) = create_nested_annotated_tag(remote.path());
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(&["ls-remote", "--tags", &remote_path], outside.path());
    assert_cli_success(&output, "ls-remote --tags should succeed");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("{outer_tag_hash}\trefs/tags/outer\n")),
        "expected outer annotated tag object ref, got: {stdout}"
    );
    assert!(
        stdout.contains(&format!("{commit_hash}\trefs/tags/outer^{{}}\n")),
        "expected outer peeled ref to final commit, got: {stdout}"
    );
    assert!(
        !stdout.contains(&format!("{inner_tag_hash}\trefs/tags/outer^{{}}\n")),
        "peeled ref should not stop at the inner tag object, got: {stdout}"
    );
}

fn create_nested_annotated_tag(repo: &Path) -> (String, String, String) {
    use libra::storage::{
        git_store::{RefKey, RefTarget},
        runtime::open_git_store_read_write,
    };

    let _hash_guard = set_hash_kind_for_test(HashKind::Sha1);
    let runtime = tokio::runtime::Runtime::new().expect("failed to create tokio runtime");
    runtime.block_on(async {
        let storage_path = repo.join(ROOT_DIR);
        let store = open_git_store_read_write(&storage_path)
            .await
            .expect("failed to open repository git store");
        let inner_target = store
            .get_ref(&RefKey::Tag {
                name: "refs/tags/inner".to_string(),
            })
            .await
            .expect("failed to query inner tag ref")
            .expect("inner tag ref should exist");
        let RefTarget::Direct(inner_tag_hash) = inner_target else {
            panic!("inner tag ref should be direct");
        };
        let inner_tag_id = ObjectHash::from_str(&inner_tag_hash).expect("inner tag hash is valid");
        let main_target = store
            .get_ref(&RefKey::LocalBranch {
                name: "main".to_string(),
            })
            .await
            .expect("failed to resolve main branch")
            .expect("expected committed main branch");
        let RefTarget::Direct(commit_hash) = main_target else {
            panic!("main branch should be direct");
        };
        let outer_tag = GitTag::new(
            inner_tag_id,
            ObjectType::Tag,
            "outer".to_string(),
            Signature::new(
                SignatureType::Tagger,
                "Test User".to_string(),
                "test@example.com".to_string(),
            ),
            "Outer release".to_string(),
        );
        let storage = ClientStorage::try_init(storage_path.join("objects")).expect("storage");
        save_object_to_storage(&storage, &outer_tag, &outer_tag.id)
            .expect("failed to save outer tag object");
        let outer_tag_hash = outer_tag.id.to_string();
        store
            .update_ref_cas(
                &RefKey::Tag {
                    name: "refs/tags/outer".to_string(),
                },
                None,
                Some(&RefTarget::Direct(outer_tag_hash.clone())),
                &[],
            )
            .await
            .expect("failed to insert outer tag ref");

        (commit_hash, inner_tag_hash, outer_tag_hash)
    })
}

#[test]
fn ls_remote_json_reports_entries() {
    let remote = create_committed_repo_via_cli();
    let outside = tempdir().expect("failed to create outside cwd");
    let remote_path = remote.path().to_string_lossy().to_string();

    let output = run_libra_command(
        &["--json=compact", "ls-remote", &remote_path],
        outside.path(),
    );
    assert_cli_success(&output, "json ls-remote should succeed");

    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "ls-remote");
    let entries = json["data"]["entries"]
        .as_array()
        .expect("entries should be an array");
    assert!(
        entries
            .iter()
            .any(|entry| entry["refname"] == "refs/heads/main"),
        "expected refs/heads/main in entries: {json}"
    );
}

#[test]
fn ls_remote_issue1044_defaults_single_remote() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", &remote_path], local.path()),
        "remote add upstream should succeed",
    );

    let output = run_libra_command(&["ls-remote"], local.path());
    assert_eq!(
        output.status.code(),
        Some(0),
        "expected exit 0 when sole non-origin remote exists: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("\trefs/heads/main"),
        "expected refs/heads/main in stdout, got: {stdout}"
    );
}

#[test]
fn ls_remote_issue1044_prints_from_line() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", &remote_path], local.path()),
        "remote add upstream should succeed",
    );

    let output = run_libra_command(&["ls-remote"], local.path());
    assert_cli_success(&output, "ls-remote with sole remote should succeed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let expected = format!("From {remote_path}");
    assert_eq!(
        stderr.trim(),
        expected,
        "expected exact From line on stderr, got: {stderr:?}"
    );
}

#[test]
fn ls_remote_issue1044_quiet_hides_from() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", &remote_path], local.path()),
        "remote add upstream should succeed",
    );

    let output = run_libra_command(&["--quiet", "ls-remote"], local.path());
    assert_cli_success(&output, "ls-remote --quiet should succeed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("From "),
        "stderr must not contain 'From ' under --quiet, got: {stderr:?}"
    );
}

#[test]
fn ls_remote_issue1044_no_remote_exit_128() {
    let local = create_committed_repo_via_cli();

    let output = run_libra_command(&["ls-remote"], local.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "expected exit 128 when no remote is configured, got: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("fatal: No remote configured to list refs from."),
        "expected git-compatible no-remote message, got: {stderr:?}"
    );
}

#[test]
fn ls_remote_issue1044_many_with_origin() {
    let origin_repo = create_committed_repo_via_cli();
    let upstream_repo = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let origin_path = origin_repo.path().to_string_lossy().to_string();
    let upstream_path = upstream_repo.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", &upstream_path], local.path()),
        "remote add upstream should succeed",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &origin_path], local.path()),
        "remote add origin should succeed",
    );

    let output = run_libra_command(&["ls-remote"], local.path());
    assert_cli_success(
        &output,
        "ls-remote should pick origin among multiple remotes",
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        stderr.trim(),
        format!("From {origin_path}"),
        "expected From line for origin URL, got: {stderr:?}"
    );
}

#[test]
fn ls_remote_issue1044_explicit_repo_no_from() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &remote_path], local.path()),
        "remote add origin should succeed",
    );

    let output = run_libra_command(&["ls-remote", "origin"], local.path());
    assert_cli_success(&output, "ls-remote origin should succeed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("From "),
        "stderr must not contain 'From ' when repository is explicit, got: {stderr:?}"
    );
}

#[test]
fn ls_remote_issue1044_two_non_origin_exit_128() {
    let first = create_committed_repo_via_cli();
    let second = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let first_path = first.path().to_string_lossy().to_string();
    let second_path = second.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "alpha", &first_path], local.path()),
        "remote add alpha should succeed",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "beta", &second_path], local.path()),
        "remote add beta should succeed",
    );

    let output = run_libra_command(&["ls-remote"], local.path());
    assert_eq!(
        output.status.code(),
        Some(128),
        "expected exit 128 when multiple non-origin remotes exist, got: {output:?}"
    );
}

#[test]
fn ls_remote_issue1044_json_omits_from() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let remote_path = remote.path().to_string_lossy().to_string();

    assert_cli_success(
        &run_libra_command(&["remote", "add", "upstream", &remote_path], local.path()),
        "remote add upstream should succeed",
    );

    let output = run_libra_command(&["--json", "ls-remote"], local.path());
    assert_cli_success(&output, "--json ls-remote should succeed");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("From "),
        "stderr must not contain 'From ' under --json, got: {stderr:?}"
    );
    let json = parse_json_stdout(&output);
    assert_eq!(json["data"]["remote"], "upstream");
}

// ---------------------------------------------------------------------------
// Issue #1044 I1044-02: local `--upload-pack=<program>`
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn write_executable_helper(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let path = dir.join(name);
    fs::write(&path, body).expect("write helper script");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod helper script");
    path
}

#[cfg(unix)]
fn pkt_line(payload: &str) -> String {
    format!("{:04x}{}", payload.len() + 4, payload)
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_argv() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success(), "git init --bare failed: {init:?}");
    let bare_abs = fs::canonicalize(&bare).expect("canonicalize bare repo");

    let local = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", bare.to_str().unwrap()],
            local.path(),
        ),
        "remote add origin",
    );

    let argv_file = tmp.path().join("argv.txt");
    let oid = "1".repeat(40);
    let adv = format!(
        "{}{}",
        pkt_line(&format!("{oid} refs/heads/main\n")),
        "0000"
    );
    let helper = write_executable_helper(
        tmp.path(),
        "helper-argv.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nprintf '%s' '{}'\n",
            argv_file.display(),
            argv_file.display(),
            adv
        ),
    );
    let helper_s = helper.to_string_lossy().into_owned();
    let flag = format!("--upload-pack={helper_s}");

    let out = run_libra_command(&["ls-remote", &flag], local.path());
    assert_cli_success(&out, "ls-remote --upload-pack with default origin");

    let recorded: Vec<String> = fs::read_to_string(&argv_file)
        .expect("read argv file")
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        recorded,
        vec![helper_s, bare_abs.to_string_lossy().into_owned()],
        "helper must receive exactly [program_path, abs_bare_repo_path]"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_flush() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let oid = "2".repeat(40);
    let adv = format!(
        "{}{}{}",
        pkt_line(&format!(
            "{oid} HEAD\0symref=HEAD:refs/heads/main symref=refs/heads/alias:refs/heads/main\n"
        )),
        pkt_line(&format!("{oid} refs/heads/main\n")),
        "0000"
    );
    let adv_file = tmp.path().join("adv.pkt");
    fs::write(&adv_file, adv.as_bytes()).unwrap();
    let helper = write_executable_helper(
        tmp.path(),
        "helper-flush.sh",
        &format!(
            "#!/bin/sh\nin=$(cat)\nif [ \"$in\" = \"0000\" ]; then\n  cat \"{}\"\nelse\n  exit 9\nfi\n",
            adv_file.display()
        ),
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(
        &["ls-remote", "--symref", &flag, bare.to_str().unwrap()],
        local.path(),
    );
    assert_cli_success(&out, "ls-remote --upload-pack flush check");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("{oid}\trefs/heads/main")),
        "stdout must contain advertised refs/heads/main line, got:\n{stdout}"
    );
    assert!(
        stdout.contains("ref: refs/heads/main\tHEAD"),
        "stdout must contain advertised symref line, got:\n{stdout}"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_output_limit() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let helper = write_executable_helper(
        tmp.path(),
        "helper-huge.sh",
        "#!/bin/sh\npython3 -c 'import sys; sys.stdout.buffer.write(b\"0\" * (16777216 + 1024))'\n",
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "exceeding 16 MiB advertisement limit must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_malformed_pkt_line() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let helper = write_executable_helper(
        tmp.path(),
        "helper-malformed.sh",
        "#!/bin/sh\nprintf 'zzzzbadpkt'\n",
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "malformed pkt-line must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_network_url_rejected() {
    let tmp = tempdir().unwrap();
    let local = create_committed_repo_via_cli();
    let helper = write_executable_helper(tmp.path(), "helper-unused.sh", "#!/bin/sh\nexit 0\n");
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(
        &["ls-remote", &flag, "https://example.invalid/repo.git"],
        local.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "https:// URL with --upload-pack must exit 129, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #1044 I1044-03: `--upload-pack` failure contract & argument hygiene
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_missing() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let missing = tmp.path().join("no-such-upload-pack-helper");
    let flag = format!("--upload-pack={}", missing.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "missing --upload-pack program must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_helper_nonzero() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let oid = "3".repeat(40);
    let adv = format!(
        "{}{}",
        pkt_line(&format!("{oid} refs/heads/main\n")),
        "0000"
    );
    let helper = write_executable_helper(
        tmp.path(),
        "helper-nonzero.sh",
        &format!("#!/bin/sh\nprintf '%s' '{adv}'\nexit 3\n"),
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "helper exiting with status 3 after complete advertisement must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_dash_rejected() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["ls-remote", "--upload-pack=-x", bare.to_str().unwrap()],
        local.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "leading-dash --upload-pack program path must exit 129, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_dash_not_spawned() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let marker = tmp.path().join("dash-spawned.marker");
    let bin_dir = tmp.path().join("bin");
    fs::create_dir_all(&bin_dir).expect("create fake bin dir");
    write_executable_helper(
        &bin_dir,
        "-x",
        &format!("#!/bin/sh\ntouch \"{}\"\nprintf '0000'\n", marker.display()),
    );
    let path_env = format!("{}:/usr/bin:/bin", bin_dir.display());
    let out = run_libra_command_with_env(
        &["ls-remote", "--upload-pack=-x", bare.to_str().unwrap()],
        local.path(),
        &[("PATH", &path_env)],
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "leading-dash program must be rejected with 129, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !marker.exists(),
        "leading-dash program must never be spawned (marker file must not exist)"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_metachar_literal() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let out = run_libra_command(
        &[
            "ls-remote",
            "--upload-pack=./helper;touch pwned",
            bare.to_str().unwrap(),
        ],
        local.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "missing literal metacharacter program path must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_metachar_no_side_effect() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let out = run_libra_command(
        &[
            "ls-remote",
            "--upload-pack=./helper;touch pwned",
            bare.to_str().unwrap(),
        ],
        local.path(),
    );
    assert_eq!(out.status.code(), Some(128));
    assert!(
        !local.path().join("pwned").exists(),
        "shell metacharacters in --upload-pack must not execute shell commands"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_file_url() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());
    let bare_abs = fs::canonicalize(&bare).expect("canonicalize bare repo");
    let file_url = url::Url::from_file_path(&bare_abs)
        .expect("convert bare repo path to file:// URL")
        .to_string();

    let local = create_committed_repo_via_cli();
    let argv_file = tmp.path().join("file-url-argv.txt");
    let oid = "4".repeat(40);
    let adv = format!(
        "{}{}",
        pkt_line(&format!("{oid} refs/heads/main\n")),
        "0000"
    );
    let helper = write_executable_helper(
        tmp.path(),
        "helper-file-url.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nprintf '%s' '{adv}'\n",
            argv_file.display(),
            argv_file.display(),
        ),
    );
    let helper_s = helper.to_string_lossy().into_owned();
    let flag = format!("--upload-pack={helper_s}");

    let out = run_libra_command(&["ls-remote", &flag, &file_url], local.path());
    assert_cli_success(&out, "ls-remote --upload-pack with file:// URL");

    let recorded: Vec<String> = fs::read_to_string(&argv_file)
        .expect("read argv file")
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        recorded,
        vec![helper_s, bare_abs.to_string_lossy().into_owned()],
        "helper must receive resolved absolute path for file:// URL"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_ssh_url_rejected() {
    let tmp = tempdir().unwrap();
    let local = create_committed_repo_via_cli();
    let helper = write_executable_helper(tmp.path(), "helper-ssh-unused.sh", "#!/bin/sh\nexit 0\n");
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, "ssh://host/repo"], local.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "ssh:// URL with --upload-pack must exit 129, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #1044 I1044-06: reap oversized, malformed, and silent upload-pack helpers
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn process_exists_via_kill_zero(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("run kill -0")
        .success()
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_limit_kills_child() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let pid_file = tmp.path().join("limit-helper.pid");
    let helper = write_executable_helper(
        tmp.path(),
        "helper-limit-hang.py",
        &format!(
            "#!/usr/bin/env python3\nimport os, signal, sys, time\nsignal.signal(signal.SIGPIPE, signal.SIG_IGN)\nwith open({:?}, 'w') as f:\n    f.write(str(os.getpid()))\n    f.flush()\nchunk = b'0' * 65536\nwritten = 0\nwhile written < 16777216 + 131072:\n    try:\n        sys.stdout.buffer.write(chunk)\n        sys.stdout.buffer.flush()\n    except BrokenPipeError:\n        break\n    written += len(chunk)\ntime.sleep(60)\n",
            pid_file.to_string_lossy()
        ),
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "oversized advertisement must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pid = fs::read_to_string(&pid_file)
        .expect("helper must have written its pid")
        .trim()
        .to_string();
    assert!(!pid.is_empty(), "pid file must be non-empty");
    assert!(
        !process_exists_via_kill_zero(&pid),
        "oversized helper pid {pid} must be killed and reaped before ls-remote returns"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_malformed_kills_child() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let pid_file = tmp.path().join("malformed-helper.pid");
    let helper = write_executable_helper(
        tmp.path(),
        "helper-malformed-hang.py",
        &format!(
            "#!/usr/bin/env python3\nimport os, signal, sys, time\nsignal.signal(signal.SIGPIPE, signal.SIG_IGN)\nwith open({:?}, 'w') as f:\n    f.write(str(os.getpid()))\n    f.flush()\nsys.stdout.buffer.write(b'zzzzbadpkt\\n')\nsys.stdout.buffer.flush()\ntime.sleep(60)\n",
            pid_file.to_string_lossy()
        ),
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "malformed pkt-line helper must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pid = fs::read_to_string(&pid_file)
        .expect("helper must have written its pid")
        .trim()
        .to_string();
    assert!(!pid.is_empty(), "pid file must be non-empty");
    assert!(
        !process_exists_via_kill_zero(&pid),
        "malformed-pkt helper pid {pid} must be killed and reaped before ls-remote returns"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_idle_timeout() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let helper =
        write_executable_helper(tmp.path(), "helper-silent.sh", "#!/bin/sh\nexec sleep 60\n");
    let flag = format!("--upload-pack={}", helper.display());
    let started = std::time::Instant::now();
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(15),
        "silent helper must time out within 15s, took {elapsed:?}"
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "silent helper idle timeout must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_idle_timeout_kills_child() {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("bare.git");
    let init = std::process::Command::new("git")
        .args(["init", "--bare", bare.to_str().unwrap()])
        .output()
        .expect("git init --bare");
    assert!(init.status.success());

    let local = create_committed_repo_via_cli();
    let pid_file = tmp.path().join("silent-helper.pid");
    let helper = write_executable_helper(
        tmp.path(),
        "helper-silent-pid.sh",
        &format!(
            "#!/bin/sh\nprintf '%s' \"$$\" > \"{}\"\nexec sleep 60\n",
            pid_file.display()
        ),
    );
    let flag = format!("--upload-pack={}", helper.display());
    let out = run_libra_command(&["ls-remote", &flag, bare.to_str().unwrap()], local.path());
    assert_eq!(
        out.status.code(),
        Some(128),
        "silent helper must exit 128, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pid = fs::read_to_string(&pid_file)
        .expect("silent helper must have written its pid")
        .trim()
        .to_string();
    assert!(!pid.is_empty(), "pid file must be non-empty");
    assert!(
        !process_exists_via_kill_zero(&pid),
        "silent helper pid {pid} must not exist after ls-remote returns"
    );
}

#[test]
fn issue1264_ls_remote_symref_git_directory_and_gitfile_match_git_v0() {
    let fixture = tempdir().expect("issue1264 ls-remote fixture");
    let root = fixture.path();
    let src = root.join("src");
    git_success(root, &["init", "-b", "main", "src"]);
    git_success(&src, &["config", "user.name", "Issue1264 Tester"]);
    git_success(&src, &["config", "user.email", "issue1264@example.invalid"]);
    git_success(&src, &["config", "commit.gpgsign", "false"]);
    fs::write(src.join("f.txt"), "content\n").expect("write source file");
    git_success(&src, &["add", "f.txt"]);
    git_success(&src, &["commit", "-m", "source"]);
    git_success(&src, &["tag", "v1"]);
    git_success(&src, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
    git_success(
        &src,
        &[
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ],
    );
    git_success(
        root,
        &[
            "clone",
            "--separate-git-dir",
            "realgitdir",
            "src",
            "separate",
        ],
    );
    let separate = root.join("separate");

    let git_bytes = |repo: &Path, args: &[&str]| {
        let output = Command::new("git")
            .current_dir(repo)
            .args(args)
            .output()
            .expect("run Git source assertion");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let snapshot = |repo: &Path| {
        (
            git_bytes(repo, &["rev-parse", "HEAD"]),
            git_bytes(
                repo,
                &["for-each-ref", "--format=%(objectname) %(refname)"],
            ),
            git_bytes(repo, &["count-objects", "-v"]),
            git_bytes(repo, &["ls-files", "--stage"]),
            git_bytes(repo, &["status", "--porcelain=v1", "--untracked-files=all"]),
            fs::read(repo.join("f.txt")).expect("read source worktree file"),
        )
    };
    let src_before = snapshot(&src);
    let separate_before = snapshot(&separate);
    let gitfile_before = fs::read(separate.join(".git")).expect("read source gitfile");

    for source in [
        "./src/.git".to_string(),
        separate.join(".git").to_string_lossy().into_owned(),
    ] {
        let expected = Command::new("git")
            .current_dir(root)
            .args([
                "-c",
                "protocol.version=0",
                "ls-remote",
                "--symref",
                &source,
            ])
            .output()
            .expect("run Git ls-remote oracle");
        assert!(
            expected.status.success(),
            "Git oracle rejected {source}: {}",
            String::from_utf8_lossy(&expected.stderr)
        );
        let actual = run_libra_command(&["ls-remote", "--symref", &source], root);
        assert_cli_success(&actual, &format!("issue1264 ls-remote {source}"));
        assert_eq!(
            actual.stdout, expected.stdout,
            "local Git source must match Git v0 HEAD ordering and resolved symbolic refs"
        );
    }

    let broken = root.join("broken");
    fs::create_dir_all(&broken).expect("create broken gitfile worktree");
    fs::write(broken.join(".git"), "gitdir: ../missing-gitdir\n").expect("write broken gitfile");
    let broken_before = collect_relative_files(&broken);
    let failed = run_libra_command(&["ls-remote", "./broken/.git"], root);
    assert!(!failed.status.success(), "broken gitfile ls-remote must fail");
    assert_eq!(
        collect_relative_files(&broken),
        broken_before,
        "ls-remote must not create or convert anything in its source"
    );

    assert_eq!(snapshot(&src), src_before, "direct Git source mutated");
    assert_eq!(
        snapshot(&separate),
        separate_before,
        "separate-gitdir source mutated"
    );
    assert_eq!(
        fs::read(separate.join(".git")).expect("reread source gitfile"),
        gitfile_before
    );
}

// ---------------------------------------------------------------------------
// Issue #1044 I1044-04: missing `.git` path opens sibling Libra repo (ls-remote only)
// ---------------------------------------------------------------------------

fn collect_relative_files(root: &Path) -> Vec<std::path::PathBuf> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else if let Ok(rel) = path.strip_prefix(base) {
                    out.push(rel.to_path_buf());
                }
            }
        }
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files.sort();
    files
}

#[test]
fn ls_remote_issue1044_missing_git_opens_libra() {
    let repo = create_committed_repo_via_cli();
    let head_out = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_out, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head_out.stdout).trim().to_string();

    let outside = tempdir().unwrap();
    let dot_git = repo.path().join(".git");
    assert!(!dot_git.exists(), "fixture must only contain .libra");

    let out = run_libra_command(&["ls-remote", dot_git.to_str().unwrap()], outside.path());
    assert_cli_success(&out, "ls-remote R/.git should open sibling .libra");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("{head_oid}\trefs/heads/main")),
        "expected refs/heads/main for sibling Libra repo, got:\n{stdout}"
    );
}

#[test]
fn ls_remote_issue1044_real_git_not_redirected() {
    let repo = create_committed_repo_via_cli();
    let libra_head =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], repo.path()).stdout)
            .trim()
            .to_string();

    // Create a real Git repository at `R/.git` with its own distinct commit on main.
    let git_init = std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(repo.path())
        .output()
        .expect("git init");
    assert!(git_init.status.success(), "git init failed: {git_init:?}");
    fs::write(repo.path().join("git-only.txt"), "real git commit\n").unwrap();
    let git_add = std::process::Command::new("git")
        .args(["add", "git-only.txt"])
        .current_dir(repo.path())
        .output()
        .expect("git add");
    assert!(git_add.status.success());
    let git_commit = std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-m",
            "git commit",
        ])
        .current_dir(repo.path())
        .output()
        .expect("git commit");
    assert!(
        git_commit.status.success(),
        "git commit failed: {git_commit:?}"
    );
    let git_head_out = std::process::Command::new("git")
        .args(["rev-parse", "refs/heads/main"])
        .current_dir(repo.path())
        .output()
        .expect("git rev-parse");
    assert!(git_head_out.status.success());
    let git_head = String::from_utf8_lossy(&git_head_out.stdout)
        .trim()
        .to_string();
    assert_ne!(
        git_head, libra_head,
        "real .git and sibling .libra must have distinct HEAD OIDs"
    );

    let outside = tempdir().unwrap();
    let dot_git = repo.path().join(".git");
    let out = run_libra_command(&["ls-remote", dot_git.to_str().unwrap()], outside.path());
    assert_cli_success(&out, "ls-remote on real R/.git");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!("{git_head}\trefs/heads/main")),
        "real R/.git must return Git repo OID {git_head}, got:\n{stdout}"
    );
}

#[test]
fn ls_remote_issue1044_dot_git_origin_from_line() {
    let repo = create_committed_repo_via_cli();
    let dot_git = repo.path().join(".git").to_string_lossy().into_owned();
    assert_cli_success(
        &run_libra_command(&["remote", "add", "origin", &dot_git], repo.path()),
        "remote add origin R/.git",
    );

    let out = run_libra_command(&["ls-remote"], repo.path());
    assert_cli_success(&out, "ls-remote with origin=R/.git");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr,
        format!("From {dot_git}\n"),
        "From line must print the original R/.git URL"
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_dangling_symlink_not_redirected() {
    use std::os::unix::fs::symlink;

    let repo = create_committed_repo_via_cli();
    let dot_git = repo.path().join(".git");
    symlink(repo.path().join("does-not-exist-target"), &dot_git)
        .expect("create dangling .git symlink");

    let outside = tempdir().unwrap();
    let out = run_libra_command(&["ls-remote", dot_git.to_str().unwrap()], outside.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "dangling .git symlink must not redirect to sibling .libra, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn ls_remote_issue1044_upload_pack_keeps_dot_git_argv() {
    let repo = create_committed_repo_via_cli();
    let repo_abs = fs::canonicalize(repo.path()).expect("canonicalize repo");
    let dot_git_abs = repo_abs.join(".git");
    assert!(!dot_git_abs.exists());

    let tmp = tempdir().unwrap();
    let argv_file = tmp.path().join("dot-git-argv.txt");
    let oid = "5".repeat(40);
    let adv = format!(
        "{}{}",
        pkt_line(&format!("{oid} refs/heads/main\n")),
        "0000"
    );
    let helper = write_executable_helper(
        tmp.path(),
        "helper-dot-git.sh",
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$0\" > \"{}\"\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> \"{}\"; done\nprintf '%s' '{adv}'\n",
            argv_file.display(),
            argv_file.display(),
        ),
    );
    let helper_s = helper.to_string_lossy().into_owned();
    let flag = format!("--upload-pack={helper_s}");

    let out = run_libra_command(
        &["ls-remote", &flag, dot_git_abs.to_str().unwrap()],
        repo.path(),
    );
    assert_cli_success(&out, "ls-remote --upload-pack on missing R/.git");
    let recorded: Vec<String> = fs::read_to_string(&argv_file)
        .expect("read argv file")
        .lines()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        recorded,
        vec![helper_s, dot_git_abs.to_string_lossy().into_owned()],
        "--upload-pack must pass absolute R/.git, not parent directory"
    );
}

#[test]
fn ls_remote_issue1044_file_url_not_redirected() {
    let repo = create_committed_repo_via_cli();
    let repo_abs = fs::canonicalize(repo.path()).expect("canonicalize repo");
    let dot_git_abs = repo_abs.join(".git");
    let file_url = url::Url::from_file_path(&dot_git_abs)
        .expect("convert R/.git to file:// URL")
        .to_string();

    let outside = tempdir().unwrap();
    let out = run_libra_command(&["ls-remote", &file_url], outside.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "file:// URL for missing R/.git must not redirect, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1044_get_url_keeps_original() {
    let repo = create_committed_repo_via_cli();
    let dot_git = repo.path().join(".git").to_string_lossy().into_owned();
    let outside = tempdir().unwrap();

    let out = run_libra_command(&["ls-remote", "--get-url", &dot_git], outside.path());
    assert_cli_success(&out, "ls-remote --get-url R/.git");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{dot_git}\n"),
        "--get-url must print the original R/.git URL"
    );
}

#[test]
fn ls_remote_issue1044_json_url_keeps_original() {
    let repo = create_committed_repo_via_cli();
    let dot_git = repo.path().join(".git").to_string_lossy().into_owned();
    let outside = tempdir().unwrap();

    let out = run_libra_command(&["--json", "ls-remote", &dot_git], outside.path());
    assert_cli_success(&out, "--json ls-remote R/.git");
    let json = parse_json_stdout(&out);
    assert_eq!(
        json["data"]["url"], dot_git,
        "--json url field must keep original R/.git URL"
    );
}

#[test]
fn ls_remote_issue1044_alias_not_in_fetch() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();

    let out = run_libra_command(&["fetch", &dot_git], local.path());
    assert!(
        !out.status.success(),
        "fetch R/.git must fail when R/.git is missing, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1044_fetch_refs_unchanged() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();

    let before = run_libra_command(&["show-ref"], local.path());
    assert_cli_success(&before, "show-ref before fetch");

    let fetch_out = run_libra_command(&["fetch", &dot_git], local.path());
    assert!(!fetch_out.status.success(), "fetch R/.git must fail");

    let after = run_libra_command(&["show-ref"], local.path());
    assert_cli_success(&after, "show-ref after fetch");
    assert_eq!(
        before.stdout, after.stdout,
        "local refs must remain unchanged after failed fetch R/.git"
    );
}

#[test]
fn ls_remote_issue1044_alias_not_in_push() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();

    let out = run_libra_command(&["push", &dot_git, "main"], local.path());
    assert!(
        !out.status.success(),
        "push R/.git main must fail when R/.git is missing, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1044_push_refs_unchanged() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();

    let before = run_libra_command(&["show-ref"], remote.path());
    assert_cli_success(&before, "remote show-ref before push");

    let push_out = run_libra_command(&["push", &dot_git, "main"], local.path());
    assert!(!push_out.status.success(), "push R/.git main must fail");

    let after = run_libra_command(&["show-ref"], remote.path());
    assert_cli_success(&after, "remote show-ref after push");
    assert_eq!(
        before.stdout, after.stdout,
        "target Libra repo refs must remain unchanged after failed push R/.git"
    );
}

#[test]
fn ls_remote_issue1044_push_objects_unchanged() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();
    let objects_dir = remote.path().join(ROOT_DIR).join("objects");

    let before = collect_relative_files(&objects_dir);

    let push_out = run_libra_command(&["push", &dot_git, "main"], local.path());
    assert!(!push_out.status.success(), "push R/.git main must fail");

    let after = collect_relative_files(&objects_dir);
    assert_eq!(
        before, after,
        "target Libra repo objects directory must remain unchanged after failed push R/.git"
    );
}

#[test]
fn ls_remote_issue1044_alias_not_in_pull() {
    let remote = create_committed_repo_via_cli();
    let local = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();

    let out = run_libra_command(&["pull", &dot_git], local.path());
    assert!(
        !out.status.success(),
        "pull R/.git must fail when R/.git is missing, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1044_alias_not_in_clone() {
    let remote = create_committed_repo_via_cli();
    let dot_git = remote.path().join(".git").to_string_lossy().into_owned();
    let tmp = tempdir().unwrap();
    let dest = tmp.path().join("cloned");

    let out = run_libra_command(&["clone", &dot_git, dest.to_str().unwrap()], tmp.path());
    assert!(
        !out.status.success(),
        "clone R/.git <dest> must fail when R/.git is missing, stdout={}, stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// Issue #1048 I1048-02: `ext::` caller policy and rejection contract
// ---------------------------------------------------------------------------

fn i1048_make_marker_stub(dir: &std::path::Path) -> (String, std::path::PathBuf) {
    let marker = dir.join("child-spawned.marker");
    #[cfg(unix)]
    let stub = {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("ext-stub.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho spawned > \"{}\"\n", marker.display()),
        )
        .expect("write ext stub script");
        let mut perms = std::fs::metadata(&script).expect("stat stub").permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).expect("chmod stub");
        script
    };
    #[cfg(not(unix))]
    let stub = {
        let script = dir.join("ext-stub.cmd");
        std::fs::write(
            &script,
            format!("@echo spawned > \"{}\"\r\n", marker.display()),
        )
        .expect("write ext stub script");
        script
    };
    (format!("ext::{} %s", stub.display()), marker)
}

#[test]
fn ls_remote_issue1048_ls_remote_denied_exit_129() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["ls-remote", "ext::git %s ../pushee"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1048_ls_remote_denied_cli003() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(&["ls-remote", "ext::git %s ../pushee"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-003") && stderr.contains("transport 'ext' not allowed"),
        "expected LBR-CLI-003 and transport 'ext' not allowed, got stderr: {stderr}"
    );
}

#[test]
fn ls_remote_issue1048_fetch_denied_exit_129() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["fetch", "extr"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ls_remote_issue1048_fetch_denied_cli003() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["fetch", "extr"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-003") && stderr.contains("transport 'ext' not allowed"),
        "expected LBR-CLI-003 and transport 'ext' not allowed, got stderr: {stderr}"
    );
}

#[test]
fn ls_remote_issue1048_ls_remote_denied_no_child() {
    let repo = create_committed_repo_via_cli();
    let stub_dir = tempdir().expect("stub dir");
    let (ext_url, marker) = i1048_make_marker_stub(stub_dir.path());
    let out = run_libra_command(&["ls-remote", &ext_url], repo.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(
        !marker.exists(),
        "denied ext:: ls-remote must not spawn child process"
    );
}

#[test]
fn ls_remote_issue1048_fetch_denied_no_child() {
    let repo = create_committed_repo_via_cli();
    let stub_dir = tempdir().expect("stub dir");
    let (ext_url, marker) = i1048_make_marker_stub(stub_dir.path());
    assert_cli_success(
        &run_libra_command(&["remote", "add", "extr", &ext_url], repo.path()),
        "remote add extr",
    );
    let out = run_libra_command(&["fetch", "extr"], repo.path());
    assert_eq!(out.status.code(), Some(129));
    assert!(
        !marker.exists(),
        "denied ext:: fetch must not spawn child process"
    );
}

// ---------------------------------------------------------------------------
// Issue #1048 I1048-10: `ext::` JSON error_code parity with human error codes
// ---------------------------------------------------------------------------

fn i1048_last_json_error_code(stderr: &[u8]) -> String {
    let values: Vec<serde_json::Value> = serde_json::Deserializer::from_slice(stderr)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()
        .unwrap_or_else(|err| {
            panic!(
                "expected valid JSON error stream on stderr ({err}): {}",
                String::from_utf8_lossy(stderr)
            )
        });
    let err_obj = values
        .iter()
        .rev()
        .find(|v| v.get("ok") == Some(&serde_json::Value::Bool(false)))
        .unwrap_or_else(|| {
            panic!(
                "expected JSON error envelope with ok=false on stderr, got: {}",
                String::from_utf8_lossy(stderr)
            )
        });
    err_obj["error_code"]
        .as_str()
        .unwrap_or_else(|| panic!("missing error_code in JSON envelope: {err_obj}"))
        .to_string()
}

#[test]
fn ls_remote_issue1048_ls_remote_denied_json() {
    let repo = create_committed_repo_via_cli();
    let out = run_libra_command(
        &["--json", "ls-remote", "ext::git %s ../pushee"],
        repo.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(i1048_last_json_error_code(&out.stderr), "LBR-CLI-003");
}

#[test]
fn ls_remote_issue1048_fetch_denied_json() {
    let repo = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "extr", "ext::git %s ../pushee"],
            repo.path(),
        ),
        "remote add extr",
    );
    let out = run_libra_command(&["--json", "fetch", "extr"], repo.path());
    assert_eq!(
        out.status.code(),
        Some(129),
        "expected exit 129, stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(i1048_last_json_error_code(&out.stderr), "LBR-CLI-003");
}

// ── I1048-11: namespace_reference listing & atomic single-ref CAS ──

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_projection_lists_full_names() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let ns = parse_namespace("namespace")
        .expect("parse namespace")
        .expect("non-empty");
    let outcome =
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&head_oid))
            .await
            .expect("insert namespaced branch");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    let outcome =
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/tags/v1", None, Some(&head_oid))
            .await
            .expect("insert namespaced tag");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    conn.close().await.expect("close conn");

    let caller = tempdir().expect("caller dir");
    let out = run_libra_command(
        &["ls-remote", repo.path().to_str().expect("repo path")],
        caller.path(),
    );
    assert_cli_success(&out, "ls-remote local repo with namespace refs");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(&format!(
            "{head_oid}\trefs/namespaces/namespace/refs/heads/main"
        )),
        "expected full namespaced branch ref in ls-remote output:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!(
            "{head_oid}\trefs/namespaces/namespace/refs/tags/v1"
        )),
        "expected full namespaced tag ref in ls-remote output:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_projection_isolated() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let ns = parse_namespace("team-a")
        .expect("parse namespace")
        .expect("non-empty");
    let outcome =
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&head_oid))
            .await
            .expect("insert namespaced branch");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    conn.close().await.expect("close conn");

    let caller = tempdir().expect("caller dir");
    let out = run_libra_command(
        &["ls-remote", repo.path().to_str().expect("repo path")],
        caller.path(),
    );
    assert_cli_success(&out, "ls-remote local repo");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let default_branch_lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.ends_with("\trefs/heads/main"))
        .collect();
    assert_eq!(
        default_branch_lines,
        vec![format!("{head_oid}\trefs/heads/main")],
        "default branch must stay unprefixed and isolated from namespace refs:\n{stdout}"
    );
    assert!(
        stdout
            .lines()
            .any(|line| line == format!("{head_oid}\trefs/namespaces/team-a/refs/heads/main")),
        "namespaced ref must appear separately under refs/namespaces/team-a/:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_projection_matches_git_namespace_rules() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();
    let head = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head, "rev-parse HEAD");
    let head_oid = String::from_utf8_lossy(&head.stdout).trim().to_string();

    let ns_direct = parse_namespace("foo/bar")
        .expect("parse foo/bar")
        .expect("non-empty");
    let ns_collapsed = parse_namespace("foo//bar")
        .expect("parse foo//bar")
        .expect("non-empty");
    assert_eq!(ns_direct, ns_collapsed);
    assert_eq!(ns_direct.canonical_key(), "foo/bar");
    assert_eq!(
        ns_direct.ref_prefix(),
        "refs/namespaces/foo/refs/namespaces/bar/"
    );

    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let outcome = cas_update_namespace_ref_with_conn(
        &conn,
        &ns_collapsed,
        "refs/heads/main",
        None,
        Some(&head_oid),
    )
    .await
    .expect("insert nested namespace ref");
    assert_eq!(outcome, NamespaceRefCasOutcome::Applied);
    conn.close().await.expect("close conn");

    let caller = tempdir().expect("caller dir");
    let out = run_libra_command(
        &["ls-remote", repo.path().to_str().expect("repo path")],
        caller.path(),
    );
    assert_cli_success(&out, "ls-remote nested namespace");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| {
            line == format!("{head_oid}\trefs/namespaces/foo/refs/namespaces/bar/refs/heads/main")
        }),
        "expected Git-normalized nested namespace ref in ls-remote output:\n{stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn namespace_reference_cas_atomic() {
    use libra::internal::protocol::namespace::{
        NamespaceRefCasOutcome, cas_update_namespace_ref_with_conn, get_namespace_ref_with_conn,
        parse_namespace,
    };
    use sea_orm::Database;

    let repo = create_committed_sqlite_repo_via_cli();
    let oid_1 = "1".repeat(40);
    let oid_2 = "2".repeat(40);
    let oid_stale = "9".repeat(40);

    let db_path = repo.path().join(".libra").join("libra.db");
    let conn = Database::connect(format!("sqlite://{}?mode=rw", db_path.display()))
        .await
        .expect("open repo sqlite db");
    let ns = parse_namespace("cas-ns")
        .expect("parse cas-ns")
        .expect("non-empty");

    // Create with None expected_old succeeds.
    assert_eq!(
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", None, Some(&oid_1))
            .await
            .expect("create"),
        NamespaceRefCasOutcome::Applied
    );

    // Update with stale expected_old conflicts and preserves the original OID.
    assert_eq!(
        cas_update_namespace_ref_with_conn(
            &conn,
            &ns,
            "refs/heads/main",
            Some(&oid_stale),
            Some(&oid_2),
        )
        .await
        .expect("stale update"),
        NamespaceRefCasOutcome::Conflict {
            current_oid: Some(oid_1.clone()),
        }
    );
    assert_eq!(
        get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
            .await
            .expect("get after stale update"),
        Some(oid_1.clone()),
        "stale CAS update must preserve the original OID"
    );

    // Delete with stale expected_old also conflicts and preserves the original OID.
    assert_eq!(
        cas_update_namespace_ref_with_conn(&conn, &ns, "refs/heads/main", Some(&oid_stale), None)
            .await
            .expect("stale delete"),
        NamespaceRefCasOutcome::Conflict {
            current_oid: Some(oid_1.clone()),
        }
    );
    assert_eq!(
        get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
            .await
            .expect("get after stale delete"),
        Some(oid_1.clone())
    );

    // Update with matching old OID succeeds.
    assert_eq!(
        cas_update_namespace_ref_with_conn(
            &conn,
            &ns,
            "refs/heads/main",
            Some(&oid_1),
            Some(&oid_2),
        )
        .await
        .expect("matching update"),
        NamespaceRefCasOutcome::Applied
    );
    assert_eq!(
        get_namespace_ref_with_conn(&conn, &ns, "refs/heads/main")
            .await
            .expect("get after matching update"),
        Some(oid_2)
    );
    conn.close().await.expect("close conn");
}
