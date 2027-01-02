//! Tests clone command setup to ensure objects, refs, and working copies are created correctly.
//!
//! All tests in this file are **L2 (network)**: they require
//! `LIBRA_TEST_GITHUB_LIVE=1`, `LIBRA_TEST_GITHUB_TOKEN`, and
//! `LIBRA_TEST_GITHUB_NAMESPACE` to create and push to a temporary GitHub
//! repository. Without the explicit live-test flag and credentials, the tests
//! are skipped so normal acceptance runs do not depend on external GitHub state.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::OnceLock,
    time::{Duration, Instant},
};

use libra::{command, command::clone::CloneArgs, internal::head::Head, utils::test};
use serial_test::serial;
use tempfile::tempdir;

// ---------------------------------------------------------------------------
// GitHub test-repo lifecycle helpers
// ---------------------------------------------------------------------------

struct GitHubTestRepo {
    full_name: String,
    https_url: String,
    token: String,
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_clone_ssh_publickey_auth_diagnostic() {
    use super::{
        SSH_PUBLICKEY_AUTH_OUTPUT_MODES, assert_ssh_publickey_auth_failure,
        create_ssh_publickey_auth_failure_script,
    };

    let root = tempdir().expect("failed to create SSH auth fixture root");
    let ssh = create_ssh_publickey_auth_failure_script(root.path());
    for mode in SSH_PUBLICKEY_AUTH_OUTPUT_MODES {
        let destination = root.path().join(format!("clone-{mode}"));
        let destination_arg = destination.to_string_lossy().to_string();
        assert_ssh_publickey_auth_failure(
            &["clone", "git@fixture.invalid:repo", &destination_arg],
            root.path(),
            &ssh,
            mode,
        );
        assert!(
            !destination.exists(),
            "failed SSH authentication must clean the clone destination in {mode} mode"
        );
    }
}

impl Drop for GitHubTestRepo {
    fn drop(&mut self) {
        // Safety: only delete repos whose name starts with "libra-test-"
        if !self.full_name.contains("/libra-test-") {
            return;
        }
        let _ = reqwest::blocking::Client::new()
            .delete(format!("https://api.github.com/repos/{}", self.full_name))
            .header("Authorization", format!("Bearer {}", self.token))
            .header("User-Agent", "libra-test")
            .header("Accept", "application/vnd.github+json")
            .send();
    }
}

static GITHUB_REPO: OnceLock<Option<GitHubTestRepo>> = OnceLock::new();
const LIVE_GITHUB_SKIP_MESSAGE: &str = "skipped (set LIBRA_TEST_GITHUB_LIVE=1, LIBRA_TEST_GITHUB_TOKEN, and LIBRA_TEST_GITHUB_NAMESPACE)";

/// Return whether the GitHub-backed clone tests should contact GitHub.
///
/// Test coverage: every clone scenario below flows through `github_test_repo`,
/// so the boundary between deterministic local acceptance and opt-in network
/// validation is exercised before any GitHub API call or authenticated push.
fn live_github_clone_tests_enabled() -> bool {
    std::env::var("LIBRA_TEST_GITHUB_LIVE")
        .ok()
        .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}

/// Get or lazily create the shared temporary GitHub repo.
/// Returns `None` (and tests skip) when the live flag or env vars are absent.
fn github_test_repo() -> Option<&'static GitHubTestRepo> {
    GITHUB_REPO
        .get_or_init(|| {
            if !live_github_clone_tests_enabled() {
                return None;
            }

            let token = std::env::var("LIBRA_TEST_GITHUB_TOKEN")
                .ok()
                .filter(|v| !v.is_empty())?;
            let namespace = std::env::var("LIBRA_TEST_GITHUB_NAMESPACE")
                .ok()
                .filter(|v| !v.is_empty())?;
            Some(setup_github_repo(&token, &namespace))
        })
        .as_ref()
}

/// Resolve the shared GitHub fixture from an async test without dropping
/// `reqwest::blocking` internals inside Tokio's worker runtime.
///
/// Test coverage: every `#[tokio::test]` in this file calls this helper before
/// invoking `clone::execute`; missing credentials still return `None` so the L2
/// network scenarios skip cleanly, while configured environments exercise the
/// real GitHub repository setup on a blocking thread.
async fn github_test_repo_for_async_test() -> Option<&'static GitHubTestRepo> {
    tokio::task::spawn_blocking(github_test_repo)
        .await
        .expect("GitHub test-repo setup task panicked")
}

fn setup_github_repo(token: &str, namespace: &str) -> GitHubTestRepo {
    let suffix = &uuid::Uuid::new_v4().to_string()[..6];
    let repo_name = format!("libra-test-{suffix}");
    let full_name = format!("{namespace}/{repo_name}");

    // Create repo via GitHub API
    let client = reqwest::blocking::Client::new();
    let resp = client
        .post("https://api.github.com/user/repos")
        .header("Authorization", format!("Bearer {token}"))
        .header("User-Agent", "libra-test")
        .header("Accept", "application/vnd.github+json")
        .json(&serde_json::json!({
            "name": repo_name,
            "auto_init": false,
            "private": false,
        }))
        .send()
        .expect("failed to create GitHub repo");
    assert!(
        resp.status().is_success(),
        "GitHub repo creation failed: {}",
        resp.text().unwrap_or_default()
    );

    let https_url = format!("https://github.com/{full_name}.git");

    // Push test data: main branch with a commit, then dev branch with another commit.
    let work_dir = tempfile::tempdir().expect("failed to create workdir for push");
    let wd = work_dir.path();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(wd)
            .args(args)
            .output()
            .expect("git command failed");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    let auth_url = format!("https://x-access-token:{token}@github.com/{full_name}.git");

    git(&["init"]);
    git(&["config", "user.name", "Libra Test"]);
    git(&["config", "user.email", "test@libra.dev"]);
    fs::write(wd.join("README.md"), "libra clone test repo").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "initial commit"]);

    // Detect the default branch name (may be main or master).
    let head_out = git(&["rev-parse", "--abbrev-ref", "HEAD"]);
    let default_branch = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
    // Ensure we are on 'main'.
    if default_branch != "main" {
        git(&["branch", "-M", "main"]);
    }
    git(&["remote", "add", "origin", &auth_url]);
    git(&["push", "-u", "origin", "main"]);

    // Create dev branch with an extra commit.
    git(&["checkout", "-b", "dev"]);
    fs::write(wd.join("dev.txt"), "dev branch content").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "dev commit"]);
    git(&["push", "-u", "origin", "dev"]);

    GitHubTestRepo {
        full_name,
        https_url,
        token: token.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Clone tests
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial(cwd)]
async fn test_clone_branch() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: false,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "dev"),
        _ => panic!("should be branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_bare_repository() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());
    let repo_dir = temp_path.path().join("bare-clone.git");

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(repo_dir.to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: false,
        bare: true,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(
        repo_dir.join("libra.db").exists(),
        "bare clone should create libra.db at repo root"
    );
    assert!(
        repo_dir.join("info").join("exclude").exists(),
        "bare clone should create info/exclude"
    );
    assert!(
        repo_dir.join("objects").exists(),
        "bare clone should have objects directory"
    );
    assert!(
        !repo_dir.join(".libra").exists(),
        "bare clone should not create nested .libra"
    );

    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "dev"),
        _ => panic!("bare clone should still update HEAD to a branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_branch_single_branch() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: true,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "dev"),
        _ => panic!("should be branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_default_branch() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: None,
        single_branch: false,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "main"),
        _ => panic!("should be branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_default_branch_single_branch() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: None,
        single_branch: true,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "main"),
        _ => panic!("should be branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_to_existing_empty_dir() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());
    let repo_path = temp_path.path().join("clone-target");
    fs::create_dir(&repo_path).unwrap();

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(repo_path.to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: false,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(repo_path.join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "dev"),
        _ => panic!("should be branch"),
    };
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_to_existing_dir() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let repo_path = temp_path.path().join("clone-target");
    fs::create_dir(&repo_path).unwrap();
    let dummy_file = repo_path.join("exists.txt");
    fs::write(&dummy_file, "test").unwrap();

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(repo_path.to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: false,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(!repo_path.join(".libra").exists());
    assert!(dummy_file.exists(), "pre-existing file should still exist");
    assert_eq!(fs::read_to_string(&dummy_file).unwrap(), "test");
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_to_dir_with_existing_file_name() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    let conflict_path = temp_path.path().join("clone-target");
    fs::write(&conflict_path, "test").unwrap();

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(conflict_path.to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: false,
        bare: false,
        depth: None,
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(
        conflict_path.is_file(),
        "pre-existing file should remain a file"
    );
    assert_eq!(fs::read_to_string(&conflict_path).unwrap(), "test");
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_with_depth() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: None,
        single_branch: false,
        bare: false,
        depth: Some(1),
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "main"),
        _ => panic!("should be branch"),
    };
    // M-TEST T5: append T1 integrity assertions (live GitHub, depth 1).
    assert_depth_clone_integrity(temp_path.path(), "1", true);
}

#[tokio::test]
#[serial(cwd)]
async fn test_clone_with_depth_and_branch() {
    let repo = match github_test_repo_for_async_test().await {
        Some(r) => r,
        None => {
            eprintln!("{LIVE_GITHUB_SKIP_MESSAGE}");
            return;
        }
    };
    let temp_path = tempdir().unwrap();
    let _guard = test::ChangeDirGuard::new(temp_path.path());

    command::clone::execute(CloneArgs {
        no_single_branch: false,
        origin: None,
        local: false,
        no_local: false,
        reject_shallow: false,
        no_reject_shallow: false,
        separate_git_dir: None,
        revision: None,
        config: Vec::new(),
        no_hardlinks: false,
        reference: vec![],
        reference_if_able: vec![],
        shared: false,
        no_shared: false,
        dissociate: false,
        mirror: false,
        filter: Vec::new(),
        ref_storage_format: None,
        template: None,
        sparse: false,
        shallow_since: None,
        shallow_exclude: vec![],
        deps_of: vec![],
        deps_depth_limit: None,
        bundle_uri: None,
        no_bundle_uri: false,
        recurse_submodules: None,
        no_recurse_submodules: false,
        shallow_submodules: false,
        no_shallow_submodules: false,
        remote_submodules: false,
        also_filter_submodules: false,
        no_also_filter_submodules: false,
        jobs: None,
        upload_pack: None,
        no_checkout: false,
        no_progress: false,
        remote_repo: repo.https_url.clone(),
        local_path: Some(temp_path.path().to_str().unwrap().to_string()),
        branch: Some("dev".to_string()),
        single_branch: true,
        bare: false,
        depth: Some(5),
        tags: false,
        no_tags: false,
    })
    .await;

    assert!(temp_path.path().join(".libra").exists());
    match Head::current().await {
        Head::Branch(b) => assert_eq!(b, "dev"),
        _ => panic!("should be branch"),
    };
    // M-TEST T5: fixture `dev` has two commits, so depth 5 is untruncated.
    assert_depth_clone_integrity(temp_path.path(), "2", false);
}

/// M-TEST T1 integrity checks shared by live (T5) and local depth clones.
fn assert_depth_clone_integrity(
    repo: &std::path::Path,
    expected_count: &str,
    expect_shallow: bool,
) {
    use super::{assert_cli_success, run_libra_command};

    let count = run_libra_command(&["rev-list", "--count", "HEAD"], repo);
    assert_cli_success(&count, "rev-list --count HEAD");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        expected_count,
        "rev-list --count HEAD"
    );
    assert_cli_success(&run_libra_command(&["fsck"], repo), "fsck");
    assert_cli_success(&run_libra_command(&["log", "-1", "--oneline"], repo), "log");
    let shallow_flag = run_libra_command(&["rev-parse", "--is-shallow-repository"], repo);
    assert_cli_success(&shallow_flag, "rev-parse --is-shallow-repository");
    let is_shallow = String::from_utf8_lossy(&shallow_flag.stdout).trim() == "true";
    assert_eq!(
        is_shallow,
        expect_shallow,
        "shallow marker mismatch (file exists={})",
        repo.join(".libra").join("shallow").is_file()
    );
}

#[test]
fn clone_no_progress_flag_is_accepted() {
    let temp = tempdir().unwrap();
    // `--no-progress` parses and reaches the runtime (the fetch progress
    // suppression is covered by fetch's `apply_no_progress` unit test, which
    // clone reuses). With a bogus source it fails connecting, NOT at clap.
    let output = crate::command::run_libra_command(
        &["clone", "--no-progress", "/nonexistent/libra/repo", "dest"],
        temp.path(),
    );
    assert!(!output.status.success(), "clone of a bogus source fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument"),
        "--no-progress is accepted by the parser: {stderr}"
    );
}

fn run_libra_with_stderr_file(
    args: &[&str],
    cwd: &Path,
    stderr_path: &Path,
) -> std::process::Output {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    let global_db = home.join(".libra").join("config.db");
    let system_db = home.join(".libra").join("system-config.db");
    fs::create_dir_all(&config_home).expect("create isolated config directory");
    let stderr = fs::File::create(stderr_path).expect("create stderr capture file");

    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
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
        .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(stderr));
    if let Some(llvm_profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", llvm_profile_file);
    }
    command
        .output()
        .expect("failed to execute libra binary with stderr file")
}

#[test]
fn test_clone_boolean_progress_does_not_consume_url() {
    use super::{assert_cli_success, run_libra_command};

    let parent = tempdir().unwrap();
    let src = committed_named_repo(parent.path(), "progress-src");
    let src_head = run_libra_command(&["rev-parse", "HEAD"], &src);
    assert_cli_success(&src_head, "source rev-parse HEAD");
    let expected = String::from_utf8_lossy(&src_head.stdout).trim().to_string();
    let url = format!("file://{}", src.display());

    // (case name, extra clone flags, whether a `%` line is expected)
    let cases: &[(&str, &[&str], bool)] = &[
        ("progress", &["--progress"], true),
        ("no-progress", &["--no-progress"], false),
        ("progress-none", &["--progress=none"], false),
        ("progress-text", &["--progress=text"], true),
        (
            "progress-text-no-progress",
            &["--progress=text", "--no-progress"],
            false,
        ),
        ("progress-auto", &["--progress=auto"], false),
        ("quiet", &["--quiet", "--progress"], false),
        ("json", &["--json", "--progress"], false),
        ("machine", &["--machine", "--progress"], false),
        // Existing mode-value spelling must remain accepted for compatibility.
        ("progress-legacy-text", &["--progress", "text"], true),
    ];

    for &(name, extra, expect_percent) in cases {
        let destination = parent.path().join(format!("{name}-dest"));
        let stderr_path = parent.path().join(format!("{name}.stderr"));
        let mut args = vec!["clone"];
        args.extend_from_slice(extra);
        args.push(url.as_str());
        args.push(destination.to_str().expect("dest path"));
        let out = run_libra_with_stderr_file(&args, parent.path(), &stderr_path);
        assert_cli_success(&out, name);
        let stderr = fs::read_to_string(&stderr_path).expect("read captured stderr");
        assert_eq!(
            stderr.contains('%'),
            expect_percent,
            "{name}: unexpected progress output on redirected stderr: {stderr}"
        );
    }

    let global_progress_dest = parent.path().join("progress-global-dest");
    let global_progress_stderr = parent.path().join("progress-global.stderr");
    let global_progress = run_libra_with_stderr_file(
        &[
            "--color=never",
            "--progress",
            "clone",
            url.as_str(),
            global_progress_dest.to_str().expect("global dest path"),
        ],
        parent.path(),
        &global_progress_stderr,
    );
    assert_cli_success(&global_progress, "global flags before --progress clone");
    let global_stderr =
        fs::read_to_string(&global_progress_stderr).expect("read global progress stderr");
    assert!(
        global_stderr.contains('%'),
        "a global flag before --progress clone must still preserve boolean progress: {global_stderr}"
    );

    let json_progress_dest = parent.path().join("progress-json-dest");
    let json_progress_stderr = parent.path().join("progress-json.stderr");
    let json_progress = run_libra_with_stderr_file(
        &[
            "clone",
            "--progress=json",
            url.as_str(),
            json_progress_dest.to_str().expect("json dest path"),
        ],
        parent.path(),
        &json_progress_stderr,
    );
    assert_cli_success(&json_progress, "clone --progress=json");
    let json_stderr = fs::read_to_string(&json_progress_stderr).expect("read json progress stderr");
    let json_lines: Vec<&str> = json_stderr
        .lines()
        .filter(|line| line.trim_start().starts_with('{'))
        .collect();
    assert!(
        !json_lines.is_empty(),
        "--progress=json must emit NDJSON progress events: {json_stderr}"
    );
    for line in &json_lines {
        serde_json::from_str::<serde_json::Value>(line)
            .unwrap_or_else(|error| panic!("invalid NDJSON progress line {line:?}: {error}"));
    }
    assert!(
        json_stderr.contains("\"event\":\"progress\""),
        "--progress=json must emit a progress event: {json_stderr}"
    );
    assert!(
        json_stderr.contains("\"event\":\"progress_done\""),
        "--progress=json must emit a completion event: {json_stderr}"
    );

    let json_no_progress_dest = parent.path().join("progress-json-none-dest");
    let json_no_progress_stderr = parent.path().join("progress-json-none.stderr");
    let json_no_progress = run_libra_with_stderr_file(
        &[
            "clone",
            "--progress=json",
            "--no-progress",
            url.as_str(),
            json_no_progress_dest.to_str().expect("json none dest path"),
        ],
        parent.path(),
        &json_no_progress_stderr,
    );
    assert_cli_success(&json_no_progress, "clone --progress=json --no-progress");
    let json_none =
        fs::read_to_string(&json_no_progress_stderr).expect("read suppressed json progress stderr");
    for line in json_none
        .lines()
        .filter(|line| line.trim_start().starts_with('{'))
    {
        let event: serde_json::Value = serde_json::from_str(line)
            .unwrap_or_else(|error| panic!("invalid NDJSON {line:?}: {error}"));
        let name = event.get("event").and_then(|value| value.as_str());
        assert!(
            !matches!(name, Some("progress" | "progress_done")),
            "--no-progress must suppress all NDJSON progress events: {line}"
        );
    }

    let cloned_head =
        run_libra_command(&["rev-parse", "HEAD"], &parent.path().join("progress-dest"));
    assert_cli_success(&cloned_head, "cloned rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&cloned_head.stdout).trim(),
        expected,
        "clone --progress must not consume the URL as the mode value"
    );
}

#[test]
fn test_clone_help_documents_boolean_progress() {
    use super::run_libra_command;

    let temp = tempdir().unwrap();
    let output = run_libra_command(&["clone", "--help"], temp.path());
    assert!(
        output.status.success(),
        "clone --help should succeed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let help = String::from_utf8_lossy(&output.stdout);
    assert!(
        help.contains("--progress=<MODE>"),
        "clone help must document the explicit mode spelling: {help}"
    );
    assert!(
        help.contains("libra clone --progress"),
        "clone help must include the boolean --progress example: {help}"
    );
}

#[test]
fn clone_no_single_branch_countermands_single_branch() {
    let temp = tempdir().unwrap();
    // `--single-branch --no-single-branch` (last wins) is NOT a clap conflict:
    // `--no-single-branch` countermands `--single-branch` via the symmetric
    // override, so it parses and fails later connecting to the bogus source,
    // not at clap. `--no-single-branch` (clone all branches) is the default.
    let output = crate::command::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "--no-single-branch",
            "/nonexistent/libra/repo",
            "dest",
        ],
        temp.path(),
    );
    assert!(!output.status.success(), "clone of a bogus source fails");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("unexpected argument") && !stderr.contains("cannot be used with"),
        "--single-branch --no-single-branch parses (override, no conflict): {stderr}"
    );
}

#[test]
fn test_clone_short_n_skips_checkout() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let src_head = run_libra_command(&["rev-parse", "HEAD"], src.path());
    assert_cli_success(&src_head, "source rev-parse HEAD");
    let expected = String::from_utf8_lossy(&src_head.stdout).trim().to_string();

    let work = tempdir().unwrap();
    let dst = work.path().join("short-n-dst");
    let url = format!("file://{}", src.path().display());
    let out = run_libra_command(
        &["clone", "-n", url.as_str(), dst.to_str().expect("dst path")],
        work.path(),
    );
    assert_cli_success(&out, "clone -n");

    // AC2: nothing but repository metadata was materialized. Checked before any
    // later command runs inside the destination, because the shared test
    // harness creates its fake `HOME` as `.libra-test-home` in the child cwd.
    let mut entries: Vec<String> = std::fs::read_dir(&dst)
        .expect("read clone destination")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    entries.sort();
    assert_eq!(
        entries,
        vec![".libra".to_string()],
        "clone -n must leave only `.libra` in the destination"
    );

    // AC1: the short flag still records the source HEAD.
    let cloned = run_libra_command(&["rev-parse", "HEAD"], &dst);
    assert_cli_success(&cloned, "cloned rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&cloned.stdout).trim(),
        expected,
        "clone -n must set HEAD to the source commit"
    );

    // AC3: exactly one merged output line mentions `Clon`.
    let merged = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let clon_lines = merged.lines().filter(|line| line.contains("Clon")).count();
    assert_eq!(
        clon_lines, 1,
        "clone -n should print exactly one line mentioning Clon: {merged}"
    );

    // AC4: the help text advertises the short flag.
    let help = run_libra_command(&["clone", "--help"], work.path());
    assert_cli_success(&help, "clone --help");
    let help_stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        help_stdout.contains("-n, --no-checkout"),
        "clone help must document `-n, --no-checkout`: {help_stdout}"
    );
}

#[test]
fn no_checkout_skips_working_tree() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    // Source repo with a committed `tracked.txt`, used as a local clone source.
    let src = create_committed_repo_via_cli();
    let work = tempdir().unwrap();

    // `clone --no-checkout` sets up .libra/refs/HEAD but does NOT populate the
    // working tree with the tracked file.
    let dst = work.path().join("dst");
    let out = crate::command::run_libra_command(
        &[
            "clone",
            "--no-checkout",
            src.path().to_str().unwrap(),
            dst.to_str().unwrap(),
        ],
        work.path(),
    );
    assert_cli_success(&out, "clone --no-checkout");
    assert!(dst.join(".libra").exists(), ".libra is created");
    assert!(
        !dst.join("tracked.txt").exists(),
        "--no-checkout leaves the tracked file unchecked-out"
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &dst);
    assert_cli_success(&head, "HEAD is resolvable after --no-checkout clone");

    // Control: a normal clone of the same source DOES check out the file.
    let dst2 = work.path().join("dst2");
    let out2 = run_libra_command(
        &[
            "clone",
            src.path().to_str().unwrap(),
            dst2.to_str().unwrap(),
        ],
        work.path(),
    );
    assert_cli_success(&out2, "normal clone");
    assert!(
        dst2.join("tracked.txt").exists(),
        "a normal clone checks out the tracked file"
    );
}

#[test]
fn origin_flag_names_the_remote() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let work = tempdir().unwrap();
    let dst = work.path().join("dst");

    // `clone -o upstream` names the remote `upstream` instead of `origin`.
    let out = run_libra_command(
        &[
            "clone",
            "-o",
            "upstream",
            src.path().to_str().unwrap(),
            dst.to_str().unwrap(),
        ],
        work.path(),
    );
    assert_cli_success(&out, "clone -o upstream");

    // The remote, branch tracking config, and remote-tracking ref all use the
    // chosen name; nothing is created under `origin`.
    let upstream_url = run_libra_command(&["config", "get", "remote.upstream.url"], &dst);
    assert_cli_success(&upstream_url, "remote.upstream.url is set");
    let origin_url = run_libra_command(&["config", "get", "remote.origin.url"], &dst);
    assert!(
        !origin_url.status.success(),
        "no remote.origin.url is created under -o upstream"
    );
    let branch_remote = run_libra_command(&["config", "get", "branch.main.remote"], &dst);
    assert_eq!(
        String::from_utf8_lossy(&branch_remote.stdout).trim(),
        "upstream",
        "branch.main.remote tracks the named remote"
    );
    let refs = run_libra_command(
        &["for-each-ref", "refs/remotes/", "--format=%(refname)"],
        &dst,
    );
    assert!(
        String::from_utf8_lossy(&refs.stdout).contains("refs/remotes/upstream/main"),
        "tracking ref uses the named remote"
    );

    // `-o <name> --no-tags` records the tag preference under the named remote,
    // not under `origin`.
    let dst2 = work.path().join("dst2");
    let out2 = run_libra_command(
        &[
            "clone",
            "-o",
            "upstream",
            "--no-tags",
            src.path().to_str().unwrap(),
            dst2.to_str().unwrap(),
        ],
        work.path(),
    );
    assert_cli_success(&out2, "clone -o upstream --no-tags");
    let tagopt = run_libra_command(&["config", "get", "remote.upstream.tagOpt"], &dst2);
    assert_eq!(
        String::from_utf8_lossy(&tagopt.stdout).trim(),
        "--no-tags",
        "tagOpt is recorded under the named remote"
    );
    let origin_tagopt = run_libra_command(&["config", "get", "remote.origin.tagOpt"], &dst2);
    assert!(
        !origin_tagopt.status.success(),
        "no remote.origin.tagOpt is created under -o upstream"
    );

    // Invalid remote names are usage errors (exit 129) and create no destination
    // (validation runs before touching the filesystem). Covers a name with a
    // space and a ref-format-invalid name (a `.lock` suffix) that has no
    // whitespace/control characters.
    for (idx, bad_name) in ["bad name", "feat.lock", "bad~name"].iter().enumerate() {
        let bad_dst = work.path().join(format!("bad{idx}"));
        let bad = run_libra_command(
            &[
                "clone",
                "-o",
                bad_name,
                src.path().to_str().unwrap(),
                bad_dst.to_str().unwrap(),
            ],
            work.path(),
        );
        assert_eq!(
            bad.status.code(),
            Some(129),
            "invalid -o name {bad_name:?} is rejected"
        );
        assert!(
            !bad_dst.exists(),
            "no destination is created for invalid -o name {bad_name:?}"
        );
    }
}

/// This test covers the accepted `--local` / `--no-local` / `-l` spellings
/// when the source is a local Libra repository. Git-source transport semantics
/// are covered by `test_clone_local_path_ignores_shallow_options_matrix`.
#[test]
fn test_clone_local_flag_accepted_for_local_source() {
    use git_internal::{hash::HashKind, internal::index::Index};

    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    fs::write(sp.join("f.txt"), "hello\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], sp).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp)
            .status
            .success(),
        "commit"
    );
    let source_str = sp.to_str().unwrap();

    let dest_root = tempdir().expect("dest root");
    // Each flag form clones the local source successfully and gets the commit.
    for (idx, flag) in ["--local", "--no-local", "-l"].iter().enumerate() {
        let dest = dest_root.path().join(format!("clone{idx}"));
        let dest_str = dest.to_str().unwrap();
        let out = run_libra_command(&["clone", flag, source_str, dest_str], dest_root.path());
        assert!(
            out.status.success(),
            "clone {flag} should succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(dest.join(".libra").exists(), "{flag}: clone created a repo");
        let index = Index::load_with_hash_kind(HashKind::Sha1, dest.join(".libra/index"))
            .expect("load cloned index");
        let entry = index.get("f.txt", 0).expect("cloned file index entry");
        let metadata = fs::symlink_metadata(dest.join("f.txt")).expect("cloned file stat");
        assert_eq!(u64::from(entry.size), metadata.len(), "{flag}: index size");
        assert_eq!(
            entry.ctime.to_string() == "0:0",
            !cfg!(unix),
            "{flag}: index ctime"
        );
        assert_eq!(
            entry.mtime.to_string() == "0:0",
            !cfg!(unix),
            "{flag}: index mtime"
        );
        let log = run_libra_command(&["log", "--oneline"], &dest);
        assert!(
            String::from_utf8_lossy(&log.stdout).contains("c1"),
            "{flag}: cloned history present"
        );
    }

    // `--local --no-local` (mutually overriding) is accepted, last one wins.
    let dest = dest_root.path().join("clone-both");
    let out = run_libra_command(
        &[
            "clone",
            "--local",
            "--no-local",
            source_str,
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "clone --local --no-local should succeed"
    );
}

/// Issue #1280: a valid `.libra` worktree store must shadow a second bare
/// store at the source root. Otherwise discovery advertises worktree refs while
/// object transfer walks the unrelated root `objects/` directory.
#[test]
fn clone_mixed_libra_worktree_shadows_root_bare_store() {
    use crate::command::{
        assert_cli_success, assert_no_objects_written, count_objects_snapshot,
        parse_cli_error_stderr, repo_storage_db_path, run_libra_command,
    };

    let root = tempdir().expect("Issue 1280 fixture root");

    let rev_parse = |repo: &Path, spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], repo);
        assert_cli_success(&out, &format!("rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let assert_objects = |repo: &Path, spec: &str, expected_contents: &str, context: &str| {
        let commit_spec = spec.to_string();
        let tree_spec = format!("{spec}^{{tree}}");
        let blob_spec = format!("{spec}:f.txt");
        for (object_spec, expected_type) in [
            (commit_spec.as_str(), "commit"),
            (tree_spec.as_str(), "tree"),
            (blob_spec.as_str(), "blob"),
        ] {
            let oid = rev_parse(repo, object_spec);
            let exists = run_libra_command(&["--offline", "cat-file", "-e", &oid], repo);
            assert_cli_success(
                &exists,
                &format!("{context}: {expected_type} {oid} is present locally"),
            );
            let object_type = run_libra_command(&["cat-file", "-t", object_spec], repo);
            assert_cli_success(
                &object_type,
                &format!("{context}: cat-file -t {object_spec}"),
            );
            assert_eq!(
                String::from_utf8_lossy(&object_type.stdout).trim(),
                expected_type,
                "{context}: object type for {object_spec}"
            );
        }
        let contents = run_libra_command(&["cat-file", "-p", &blob_spec], repo);
        assert_cli_success(&contents, &format!("{context}: read source blob"));
        assert_eq!(
            String::from_utf8_lossy(&contents.stdout),
            expected_contents,
            "{context}: blob contents"
        );
    };
    let assert_clone = |repo: &Path,
                        expected_head: &str,
                        expected_contents: &str,
                        origin_tracking: bool,
                        context: &str| {
        assert_eq!(
            rev_parse(repo, "HEAD"),
            expected_head,
            "{context}: cloned HEAD"
        );
        assert_eq!(
            rev_parse(repo, "refs/heads/main"),
            expected_head,
            "{context}: cloned main ref"
        );
        let symbolic_head = run_libra_command(&["symbolic-ref", "HEAD"], repo);
        assert_cli_success(&symbolic_head, &format!("{context}: symbolic-ref HEAD"));
        assert_eq!(
            String::from_utf8_lossy(&symbolic_head.stdout).trim(),
            "refs/heads/main",
            "{context}: symbolic HEAD"
        );
        if origin_tracking {
            assert_eq!(
                rev_parse(repo, "refs/remotes/origin/main"),
                expected_head,
                "{context}: origin tracking ref"
            );
        }
        assert_objects(repo, "HEAD", expected_contents, context);
    };
    let create_source = |name: &str, contents: &str| {
        let source = root.path().join(name);
        fs::create_dir(&source).expect("create source directory");
        assert_cli_success(
            &run_libra_command(&["init", "-b", "main"], &source),
            "init source",
        );
        for (key, value) in [("user.name", "Issue 1280"), ("user.email", "i1280@test")] {
            assert_cli_success(
                &run_libra_command(&["config", "set", key, value], &source),
                "configure source identity",
            );
        }
        fs::write(source.join("f.txt"), contents).expect("write source file");
        assert_cli_success(
            &run_libra_command(&["add", "f.txt"], &source),
            "add source file",
        );
        assert_cli_success(
            &run_libra_command(&["commit", "-m", "source commit", "--no-verify"], &source),
            "commit source file",
        );
        source
    };

    // Ordinary-worktree and pure-bare controls retain their existing behavior.
    let ordinary = create_source("ordinary", "ordinary\n");
    let ordinary_head = rev_parse(&ordinary, "HEAD");
    let ordinary_clone = root.path().join("ordinary-clone");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                ordinary.to_str().expect("ordinary source"),
                ordinary_clone.to_str().expect("ordinary clone"),
            ],
            root.path(),
        ),
        "ordinary worktree control clone",
    );
    assert_clone(
        &ordinary_clone,
        &ordinary_head,
        "ordinary\n",
        true,
        "ordinary worktree control",
    );

    let pure_bare = root.path().join("pure-bare");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                ordinary.to_str().expect("ordinary source"),
                pure_bare.to_str().expect("pure bare"),
            ],
            root.path(),
        ),
        "create pure bare control",
    );
    assert_clone(
        &pure_bare,
        &ordinary_head,
        "ordinary\n",
        false,
        "pure bare control",
    );
    let pure_bare_clone = root.path().join("pure-bare-clone");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                pure_bare.to_str().expect("pure bare source"),
                pure_bare_clone.to_str().expect("pure bare clone"),
            ],
            root.path(),
        ),
        "clone from pure bare control",
    );
    assert_clone(
        &pure_bare_clone,
        &ordinary_head,
        "ordinary\n",
        true,
        "pure bare source control",
    );

    // Add a distinct bare store at the worktree root. Its marker and objects/
    // directory are required to make this a discriminating mixed-layout test.
    let mixed = create_source("mixed", "mixed\n");
    let mixed_head = rev_parse(&mixed, "HEAD");
    assert_cli_success(
        &run_libra_command(&["init", "--bare", "."], &mixed),
        "add root bare store to mixed source",
    );
    assert!(mixed.join(".libra/objects").is_dir());
    assert!(mixed.join("objects").is_dir());
    let root_db = repo_storage_db_path(&mixed);
    assert!(
        root_db.exists(),
        "mixed fixture must have root bare metadata: {}",
        root_db.display()
    );
    let (object_prefix, object_suffix) = mixed_head.split_at(2);
    let loose_object = Path::new(object_prefix).join(object_suffix);
    assert!(
        mixed.join(".libra/objects").join(&loose_object).is_file(),
        "worktree commit must be in .libra/objects"
    );
    assert!(
        !mixed.join("objects").join(&loose_object).exists(),
        "root bare store must not contain the advertised worktree commit"
    );
    let root_sentinel = mixed.join("objects/i1280-root-bare-sentinel");
    fs::write(&root_sentinel, "root bare store must remain unchanged\n")
        .expect("write root bare sentinel");

    let source_refs = run_libra_command(&["show-ref"], &mixed);
    assert_cli_success(&source_refs, "snapshot mixed source refs");
    let source_refs = source_refs.stdout;
    let source_symbolic_head = run_libra_command(&["symbolic-ref", "HEAD"], &mixed);
    assert_cli_success(&source_symbolic_head, "snapshot mixed symbolic HEAD");
    let source_symbolic_head = source_symbolic_head.stdout;
    let source_object_snapshot = count_objects_snapshot(&mixed);
    let mixed_source = mixed.to_str().expect("mixed source path");

    let default_clone = root.path().join("mixed-default");
    assert_cli_success(
        &run_libra_command(
            &["clone", ".", default_clone.to_str().expect("default clone")],
            &mixed,
        ),
        "relative default clone from mixed source",
    );
    assert_clone(
        &default_clone,
        &mixed_head,
        "mixed\n",
        true,
        "mixed relative default clone",
    );

    let bare_clone = root.path().join("mixed-bare");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                mixed_source,
                bare_clone.to_str().expect("mixed bare clone"),
            ],
            root.path(),
        ),
        "absolute bare clone from mixed source",
    );
    assert_clone(
        &bare_clone,
        &mixed_head,
        "mixed\n",
        false,
        "mixed absolute bare clone",
    );

    // This is the exact setup used by upstream t0001-init.sh#37.
    let relative_bare_clone = root.path().join("mixed-relative-bare");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                ".",
                relative_bare_clone
                    .to_str()
                    .expect("mixed relative bare clone"),
            ],
            &mixed,
        ),
        "relative bare clone from mixed source",
    );
    assert_clone(
        &relative_bare_clone,
        &mixed_head,
        "mixed\n",
        false,
        "mixed relative bare clone",
    );

    let no_local_clone = root.path().join("mixed-no-local");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                mixed_source,
                no_local_clone.to_str().expect("mixed no-local clone"),
            ],
            root.path(),
        ),
        "absolute no-local clone from mixed source",
    );
    assert_clone(
        &no_local_clone,
        &mixed_head,
        "mixed\n",
        true,
        "mixed absolute no-local clone",
    );

    for objects_dir in [
        default_clone.join(".libra/objects"),
        bare_clone.join("objects"),
        relative_bare_clone.join("objects"),
        no_local_clone.join(".libra/objects"),
    ] {
        assert!(
            !objects_dir.join("i1280-root-bare-sentinel").exists(),
            "clone must not adopt root bare objects: {}",
            objects_dir.display()
        );
    }

    // The same source selection is used by a later fetch in a third repository.
    let fetcher = root.path().join("fetcher");
    fs::create_dir(&fetcher).expect("create fetcher");
    assert_cli_success(
        &run_libra_command(&["init", "-b", "main"], &fetcher),
        "init third repository",
    );
    assert_cli_success(
        &run_libra_command(&["remote", "add", "mixed", mixed_source], &fetcher),
        "add mixed remote",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", "mixed"], &fetcher),
        "fetch from mixed source",
    );
    assert_eq!(
        rev_parse(&fetcher, "refs/remotes/mixed/main"),
        mixed_head,
        "fetch uses the mixed worktree main ref"
    );
    assert_objects(
        &fetcher,
        "refs/remotes/mixed/main",
        "mixed\n",
        "mixed fetch",
    );

    // Preserve the existing invalid-source classification and zero destination.
    let invalid = root.path().join("invalid");
    fs::create_dir(&invalid).expect("create invalid source");
    let invalid_dest = root.path().join("invalid-dest");
    let invalid_clone = run_libra_command(
        &[
            "--json",
            "clone",
            invalid.to_str().expect("invalid source"),
            invalid_dest.to_str().expect("invalid destination"),
        ],
        root.path(),
    );
    assert_eq!(invalid_clone.status.code(), Some(128), "{invalid_clone:?}");
    let (_, report) = parse_cli_error_stderr(&invalid_clone.stderr);
    assert_eq!(report.error_code, "LBR-REPO-001", "{report:?}");
    assert_eq!(report.category, "repo", "{report:?}");
    assert_eq!(report.exit_code, 128, "{report:?}");
    assert!(
        !invalid_dest.exists(),
        "invalid clone creates no destination"
    );

    // Clone/fetch are source-read-only, including the shadowed root bare store.
    let after_refs = run_libra_command(&["show-ref"], &mixed);
    assert_cli_success(&after_refs, "read mixed refs after clone/fetch");
    assert_eq!(after_refs.stdout, source_refs, "mixed refs are unchanged");
    assert_eq!(
        rev_parse(&mixed, "HEAD"),
        mixed_head,
        "mixed HEAD is unchanged"
    );
    let after_symbolic_head = run_libra_command(&["symbolic-ref", "HEAD"], &mixed);
    assert_cli_success(
        &after_symbolic_head,
        "read mixed symbolic HEAD after clone/fetch",
    );
    assert_eq!(
        after_symbolic_head.stdout, source_symbolic_head,
        "mixed symbolic HEAD is unchanged"
    );
    assert_no_objects_written(
        &mixed,
        &source_object_snapshot,
        "mixed worktree source after clone/fetch",
    );
    assert_eq!(
        fs::read(&root_sentinel).expect("read root bare sentinel"),
        b"root bare store must remain unchanged\n",
        "mixed root bare store is unchanged"
    );
    assert_eq!(
        fs::read(mixed.join("f.txt")).expect("read mixed worktree file"),
        b"mixed\n",
        "mixed worktree file is unchanged"
    );
}

/// `--reject-shallow` allows cloning a non-shallow source (even when `--depth`
/// produces a shallow destination) and rejects cloning from a shallow local
/// Libra source before creating the destination directory (CFP-08).
#[test]
fn test_clone_reject_shallow_rejects_local_libra_depth() {
    use super::{read_shallow_oids, run_libra_command};

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    for i in 0..3 {
        fs::write(sp.join("f.txt"), format!("v{i}\n")).expect("write f");
        assert!(
            run_libra_command(&["add", "f.txt"], sp).status.success(),
            "add"
        );
        assert!(
            run_libra_command(&["commit", "-m", &format!("c{i}"), "--no-verify"], sp)
                .status
                .success(),
            "commit c{i}"
        );
    }
    let source_str = sp.to_str().unwrap();

    let dest_root = tempdir().expect("dest root");
    // A full `--reject-shallow` clone of a non-shallow source succeeds.
    let full = dest_root.path().join("full");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            source_str,
            full.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "--reject-shallow on a non-shallow source succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(full.join(".libra").exists(), "full clone created");

    // CFP-08: local Libra sources now support `--depth`, so `--reject-shallow
    // --depth 2` against a non-shallow source succeeds and records `.libra/shallow`
    // (matching Git 2.56.0).
    let shallow = dest_root.path().join("shallow");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            "--depth",
            "2",
            &format!("file://{source_str}"),
            shallow.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "--reject-shallow --depth 2 from non-shallow local Libra source succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        read_shallow_oids(&shallow).len(),
        1,
        "shallow local Libra clone must record one shallow boundary"
    );

    // Cloning from that shallow local Libra source with `--reject-shallow` must
    // fail closed and leave no destination directory behind (both `file://` and
    // plain path).
    for (label, src_arg) in [
        ("file://", format!("file://{}", shallow.display())),
        ("plain path", shallow.to_str().unwrap().to_string()),
    ] {
        let rejected = dest_root
            .path()
            .join(format!("rejected-{}", label.replace([':', '/', ' '], "_")));
        let out = run_libra_command(
            &[
                "clone",
                "--reject-shallow",
                &src_arg,
                rejected.to_str().unwrap(),
            ],
            dest_root.path(),
        );
        assert_eq!(
            out.status.code(),
            Some(128),
            "--reject-shallow from shallow local Libra source ({label}) must fail: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !rejected.join(".libra").exists(),
            "rejected shallow clone ({label}) must not leave a target behind"
        );
    }
}

/// `--reference` / `--reference-if-able` / `--shared` / `--dissociate` (`CFP-14`):
/// - Required `--reference` fails cleanly when the path is missing (no repo created).
/// - Valid `--reference` + `--dissociate` succeeds without the stale `--reference has no effect` warning.
/// - `--reference-if-able` silently ignores a missing path with no warning.
#[test]
fn test_clone_object_alternates_flags_are_noops() {
    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    fs::write(sp.join("f.txt"), "x\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], sp).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp)
            .status
            .success(),
        "commit"
    );
    let source_str = sp.to_str().unwrap();
    let dest_root = tempdir().expect("dest root");

    // Required --reference with nonexistent repo fails cleanly without creating destination.
    let d_missing = dest_root.path().join("d-missing");
    let out_missing = run_libra_command(
        &[
            "clone",
            "--reference",
            "/nonexistent/repo",
            source_str,
            d_missing.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        !out_missing.status.success(),
        "clone with missing required --reference must fail"
    );
    assert!(
        !d_missing.exists(),
        "failed --reference clone must not leave destination directory"
    );

    // Valid --reference + --dissociate: clone succeeds without stale no-op warning.
    let d1 = dest_root.path().join("d1");
    let out = run_libra_command(
        &[
            "clone",
            "--reference",
            source_str,
            "--dissociate",
            source_str,
            d1.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "clone with --reference/--dissociate succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(d1.join(".libra").exists(), "clone created");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr.contains("--reference has no effect"),
        "CFP-14 must not emit stale '--reference has no effect' warning, got: {stderr}"
    );
    assert!(
        !d1.join(".libra/objects/info/alternates").exists(),
        "--dissociate must not leave an alternates file"
    );

    // --reference-if-able alone is silently ignored (graceful) — no warning.
    let d2 = dest_root.path().join("d2");
    let out = run_libra_command(
        &[
            "clone",
            "--reference-if-able",
            "/nonexistent/repo",
            source_str,
            d2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "clone with --reference-if-able succeeds"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("have no effect"),
        "--reference-if-able is silently ignored (no warning)"
    );

    // -s/--shared now REGISTERS the source as an alternate for a LOCAL Libra
    // source (lore.md 2.11) — no longer a no-op. The clone succeeds and the
    // source becomes a protected shared store.
    let d3 = dest_root.path().join("d3");
    let out = run_libra_command(
        &["clone", "-s", source_str, d3.to_str().unwrap()],
        dest_root.path(),
    );
    assert!(out.status.success(), "clone with --shared succeeds");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("registered")
            && String::from_utf8_lossy(&out.stderr).contains("object alternate"),
        "--shared registers the alternate: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let alts = run_libra_command(&["alternates", "list"], &d3);
    assert!(
        String::from_utf8_lossy(&alts.stdout)
            .replace('\\', "/")
            .contains(".libra/objects"),
        "clone d3 borrows from the source"
    );
}

/// `clone --mirror` produces a bare repository whose `refs/heads/*` mirror all of
/// the fetched branches verbatim (no `refs/remotes/*` tracking refs), keeps tags,
/// and records the `remote.origin.mirror=true` marker (but NOT an inert
/// `+refs/*:refs/*` fetch refspec, which Libra's fetch would not honor).
#[test]
fn test_clone_mirror_maps_all_refs_and_sets_config() {
    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    fs::write(sp.join("f.txt"), "x\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], sp).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp)
            .status
            .success(),
        "commit"
    );
    assert!(
        run_libra_command(&["branch", "feature"], sp)
            .status
            .success(),
        "branch"
    );
    assert!(
        run_libra_command(&["tag", "v1"], sp).status.success(),
        "tag"
    );
    let source_str = sp.to_str().unwrap();

    let dest_root = tempdir().expect("dest root");
    let mirror = dest_root.path().join("mirror");
    let out = run_libra_command(
        &["clone", "--mirror", source_str, mirror.to_str().unwrap()],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "mirror clone succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let refs =
        String::from_utf8_lossy(&run_libra_command(&["show-ref"], &mirror).stdout).to_string();
    assert!(
        refs.contains("refs/heads/main"),
        "main mirrored to refs/heads: {refs}"
    );
    assert!(
        refs.contains("refs/heads/feature"),
        "feature mirrored to refs/heads: {refs}"
    );
    assert!(refs.contains("refs/tags/v1"), "tag kept: {refs}");
    assert!(
        !refs.contains("refs/remotes/"),
        "a mirror keeps no remote-tracking refs: {refs}"
    );

    let config = String::from_utf8_lossy(&run_libra_command(&["config", "--list"], &mirror).stdout)
        .to_string();
    assert!(
        config.contains("remote.origin.mirror=true"),
        "mirror marker config set: {config}"
    );
    assert!(
        config.contains("+refs/*:refs/*"),
        "mirror fetch refspec recorded: {config}"
    );
    // --mirror implies --bare: no working tree checked out.
    assert!(
        !mirror.join("f.txt").exists(),
        "mirror is bare (no working-tree checkout)"
    );
}

/// M-MIRROR (issues/474 CL-12): `--mirror` maps every advertised namespace
/// verbatim (`refs/heads`, `refs/tags`, `refs/notes`, `refs/mr`), records the
/// Git mirror config, and preserves a detached source HEAD (t5601:116-160).
#[test]
fn test_clone_mirror_all_namespaces_matrix() {
    use super::{assert_cli_success, create_gdeep_git_repo, git_success, run_libra_command};

    let gdeep = create_gdeep_git_repo();
    git_success(gdeep.dir.path(), &["config", "user.email", "t@t"]);
    git_success(gdeep.dir.path(), &["config", "user.name", "t"]);
    git_success(gdeep.dir.path(), &["notes", "add", "-m", "n1"]);

    let parent = tempfile::tempdir().unwrap();
    let dest = parent.path().join("mirror");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--mirror",
                gdeep.dir.path().to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "M1 clone --mirror",
    );
    let refs = String::from_utf8_lossy(&run_libra_command(&["show-ref"], &dest).stdout).to_string();
    assert!(refs.contains("refs/heads/main"), "M1 heads: {refs}");
    assert!(refs.contains("refs/heads/dev"), "M1 dev: {refs}");
    assert!(refs.contains("refs/tags/v1"), "M1 tags: {refs}");
    assert!(refs.contains("refs/mr/1"), "M1 merge-request ref: {refs}");
    assert!(refs.contains("refs/notes/commits"), "M1 notes ref: {refs}");
    assert!(
        !refs.contains("refs/remotes/"),
        "M1 must not keep tracking refs: {refs}"
    );
    assert_eq!(
        refs.matches("refs/tags/v1").count(),
        1,
        "M3 tag must not be duplicated: {refs}"
    );

    let config = String::from_utf8_lossy(&run_libra_command(&["config", "--list"], &dest).stdout)
        .to_string();
    assert!(
        config.contains("remote.origin.mirror=true"),
        "M2 mirror marker: {config}"
    );
    assert!(
        config.contains("+refs/*:refs/*"),
        "M2 mirror fetch refspec: {config}"
    );

    let detached_oid = super::git_rev_parse(gdeep.dir.path(), "HEAD");
    git_success(gdeep.dir.path(), &["checkout", "--detach"]);
    let dest2 = parent.path().join("detached");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--mirror",
                gdeep.dir.path().to_str().unwrap(),
                dest2.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "M4 clone detached mirror",
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &dest2);
    assert_cli_success(&head, "M4 rev-parse HEAD");
    let got = String::from_utf8_lossy(&head.stdout).trim().to_string();
    assert_eq!(
        got, detached_oid,
        "M4 HEAD must stay on the detached commit"
    );
}

/// `--filter`/`--shallow-since`/`--shallow-exclude` are accepted but ignored
/// (Libra has no partial-clone/promisor support and its fetch only does `--depth`
/// shallow), so a COMPLETE clone is performed and each given flag emits a warning.
#[test]
fn test_clone_unsupported_fetch_optimizations_warn_and_full_clone() {
    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    fs::write(sp.join("f.txt"), "x\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], sp).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp)
            .status
            .success(),
        "commit"
    );
    let source_str = sp.to_str().unwrap();
    let dest_root = tempdir().expect("dest root");

    // --filter: full clone (the blob is present) + a warning.
    let d1 = dest_root.path().join("d1");
    let out = run_libra_command(
        &[
            "clone",
            "--filter",
            "blob:none",
            source_str,
            d1.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "clone with --filter succeeds (full clone): {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        d1.join("f.txt").exists(),
        "a full clone is performed (the filtered-out blob is still present)"
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--filter is ignored"),
        "--filter warns it is ignored"
    );

    // --shallow-since + --shallow-exclude (multi): full clone + warnings.
    let d2 = dest_root.path().join("d2");
    let out = run_libra_command(
        &[
            "clone",
            "--shallow-since",
            "2020-01-01",
            "--shallow-exclude",
            "v1",
            "--shallow-exclude",
            "v2",
            source_str,
            d2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(out.status.success(), "clone with --shallow-* succeeds");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("--shallow-since is ignored"),
        "--shallow-since warns"
    );
    assert!(
        stderr.contains("--shallow-exclude is ignored"),
        "--shallow-exclude warns"
    );
}

/// A Git clone reports the fetch transfer counts `objects_fetched` and
/// `bytes_received` in its `--json` output (both > 0 for a non-empty source).
#[test]
fn test_clone_json_reports_fetch_transfer_counts() {
    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert!(
        run_libra_command(&["init"], sp).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    fs::write(sp.join("f.txt"), "hello\n").expect("write f");
    assert!(
        run_libra_command(&["add", "f.txt"], sp).status.success(),
        "add"
    );
    assert!(
        run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp)
            .status
            .success(),
        "commit"
    );
    let source_str = sp.to_str().unwrap();

    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("clone");
    let out = run_libra_command(
        &["clone", "--json", source_str, dest.to_str().unwrap()],
        dest_root.path(),
    );
    assert!(
        out.status.success(),
        "clone --json should succeed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("clone --json emits valid JSON");
    let data = &json["data"];
    let objects = data["objects_fetched"]
        .as_u64()
        .expect("objects_fetched is present and numeric");
    let bytes = data["bytes_received"]
        .as_u64()
        .expect("bytes_received is present and numeric");
    assert!(
        objects > 0,
        "a non-empty source transfers objects: {objects}"
    );
    assert!(bytes > 0, "a non-empty source transfers bytes: {bytes}");
}

/// FM-01 (M-MAT T2): cloning a Libra source materializes executable entries
/// with their execute bit and keeps ordinary files non-executable.
#[cfg(unix)]
#[test]
fn test_clone_preserves_executable_bit_from_libra_source() {
    use std::os::unix::fs::PermissionsExt;

    use super::run_libra_command;

    let source = tempdir().expect("source dir");
    let source_path = source.path();
    assert!(
        run_libra_command(&["init"], source_path).status.success(),
        "init source"
    );
    run_libra_command(&["config", "set", "user.name", "t"], source_path);
    run_libra_command(&["config", "set", "user.email", "t@t"], source_path);
    let script = source_path.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho run\n").expect("write script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod script");
    fs::write(source_path.join("plain.txt"), "plain\n").expect("write plain");
    assert!(
        run_libra_command(&["add", "run.sh", "plain.txt"], source_path)
            .status
            .success(),
        "stage files"
    );
    assert!(
        run_libra_command(&["commit", "-m", "modes", "--no-verify"], source_path)
            .status
            .success(),
        "commit files"
    );

    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("clone");
    let output = run_libra_command(
        &[
            "clone",
            source_path.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(
        output.status.success(),
        "clone failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::symlink_metadata(dest.join("run.sh"))
            .expect("cloned script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "cloned 100755 entry must be executable"
    );
    assert_eq!(
        fs::symlink_metadata(dest.join("plain.txt"))
            .expect("cloned plain metadata")
            .permissions()
            .mode()
            & 0o777,
        0o644,
        "cloned 100644 entry must not be executable"
    );
}

#[test]
fn issue1264_clone_git_directory_and_gitfile_sources() {
    use super::{assert_cli_success, git_rev_parse, git_success, run_libra_command};

    let fixture = tempdir().expect("issue1264 clone fixture");
    let root = fixture.path();
    let src = root.join("src");
    git_success(root, &["init", "-b", "main", "src"]);
    git_success(&src, &["config", "user.name", "Issue1264 Tester"]);
    git_success(&src, &["config", "user.email", "issue1264@example.invalid"]);
    git_success(&src, &["config", "commit.gpgsign", "false"]);

    let mut source_oids = Vec::new();
    for number in 1..=3 {
        fs::write(src.join("f.txt"), format!("c{number}\n")).expect("write source file");
        git_success(&src, &["add", "f.txt"]);
        git_success(&src, &["commit", "-m", &format!("c{number}")]);
        source_oids.push(git_rev_parse(&src, "HEAD"));
    }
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
    let relative = root.join("relative");
    fs::create_dir_all(&relative).expect("create relative gitfile worktree");
    fs::write(relative.join(".git"), "gitdir: ../realgitdir\n").expect("write relative gitfile");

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
            git_bytes(repo, &["for-each-ref", "--format=%(objectname) %(refname)"]),
            git_bytes(repo, &["count-objects", "-v"]),
            git_bytes(repo, &["ls-files", "--stage"]),
            git_bytes(repo, &["status", "--porcelain=v1", "--untracked-files=all"]),
            fs::read(repo.join("f.txt")).expect("read source worktree file"),
        )
    };
    let src_before = snapshot(&src);
    let separate_before = snapshot(&separate);
    let separate_gitfile_before = fs::read(separate.join(".git")).expect("read absolute gitfile");
    let relative_gitfile_before = fs::read(relative.join(".git")).expect("read relative gitfile");
    let expected_index = git_bytes(&src, &["ls-files", "--stage"]);
    let expected_history = source_oids
        .iter()
        .rev()
        .fold(String::new(), |mut text, oid| {
            text.push_str(oid);
            text.push('\n');
            text
        });
    let mut expected_destination_refs = None;

    for (source, destination_name) in [
        ("src/.git", "dst-direct"),
        ("src", "dst-root"),
        ("separate/.git", "dst-gitfile"),
        ("relative/.git", "dst-relative-gitfile"),
    ] {
        let destination = root.join(destination_name);
        let output = run_libra_command(&["clone", source, destination_name], root);
        assert_cli_success(&output, &format!("issue1264 clone {source}"));

        let head = run_libra_command(&["rev-parse", "HEAD"], &destination);
        assert_cli_success(&head, "issue1264 cloned HEAD");
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            source_oids.last().expect("source head").as_str(),
            "wrong HEAD for {source}"
        );
        let history = run_libra_command(&["rev-list", "HEAD"], &destination);
        assert_cli_success(&history, "issue1264 cloned history");
        assert_eq!(
            history.stdout,
            expected_history.as_bytes(),
            "history for {source}"
        );
        for oid in &source_oids {
            let object = run_libra_command(&["cat-file", "-t", oid], &destination);
            assert_cli_success(&object, "issue1264 cloned source object");
            assert_eq!(object.stdout, b"commit\n", "object {oid} for {source}");
        }
        let index = run_libra_command(&["ls-files", "--stage"], &destination);
        assert_cli_success(&index, "issue1264 cloned index");
        assert_eq!(index.stdout, expected_index, "index for {source}");
        assert_eq!(
            fs::read(destination.join("f.txt")).expect("read cloned worktree file"),
            b"c3\n",
            "worktree for {source}"
        );
        let refs = run_libra_command(
            &["for-each-ref", "--format=%(objectname) %(refname)"],
            &destination,
        );
        assert_cli_success(&refs, "issue1264 cloned refs");
        if let Some(expected) = &expected_destination_refs {
            assert_eq!(&refs.stdout, expected, "equivalent refs for {source}");
        } else {
            expected_destination_refs = Some(refs.stdout);
        }
    }

    let shallow = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--depth=2",
            "src/.git",
            "dst-shallow",
        ],
        root,
    );
    assert_cli_success(&shallow, "issue1264 shallow clone from direct .git");
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &root.join("dst-shallow"));
    assert_cli_success(&count, "issue1264 shallow count");
    assert_eq!(count.stdout, b"2\n");

    let broken = root.join("broken");
    fs::create_dir_all(&broken).expect("create broken gitfile worktree");
    fs::write(broken.join(".git"), "gitdir: ../missing-gitdir\n").expect("write broken gitfile");
    let broken_pointer = fs::read(broken.join(".git")).expect("read broken gitfile");
    let failed = run_libra_command(&["clone", "broken/.git", "dst-broken"], root);
    assert!(!failed.status.success(), "broken gitfile clone must fail");
    assert!(
        !root.join("dst-broken").exists(),
        "failed clone must remove destination"
    );
    assert_eq!(
        fs::read(broken.join(".git")).expect("reread broken gitfile"),
        broken_pointer,
        "failed clone must not rewrite its source pointer"
    );
    assert!(
        !broken.join(".libra").exists(),
        "failed clone must not convert source"
    );

    assert_eq!(
        snapshot(&src),
        src_before,
        "Git directory/root source mutated"
    );
    assert_eq!(
        snapshot(&separate),
        separate_before,
        "separate-gitdir source mutated"
    );
    assert_eq!(
        fs::read(separate.join(".git")).expect("reread absolute gitfile"),
        separate_gitfile_before
    );
    assert_eq!(
        fs::read(relative.join(".git")).expect("reread relative gitfile"),
        relative_gitfile_before
    );
}

/// M-BOUND: local Git `file://` / `--no-local` shallow clone writes the Git
/// shortest-distance union boundary. `--single-branch --no-tags` isolates the
/// walk from CL-05 branch/tag-range work.
#[test]
fn test_clone_depth_from_local_git_source_boundary_matrix() {
    use super::{
        assert_cli_success, create_gdeep_git_repo, create_linear_git_repo, git_success,
        read_shallow_oids, run_libra_command,
    };

    let (linear, linear_oids) = create_linear_git_repo(3);
    let c1 = &linear_oids[0];
    let c2 = &linear_oids[1];
    let c3 = &linear_oids[2];
    let linear_url = format!("file://{}", linear.path().display());
    let gdeep = create_gdeep_git_repo();
    git_success(gdeep.dir.path(), &["update-ref", "-d", "refs/mr/1"]);
    let gdeep_url = format!("file://{}", gdeep.dir.path().display());
    let dest_root = tempdir().expect("dest root");

    let b1 = dest_root.path().join("b1");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--no-tags",
            &linear_url,
            b1.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B1 clone --depth 1");
    assert_eq!(read_shallow_oids(&b1), vec![c3.clone()], "B1 shallow");
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &b1);
    assert_cli_success(&count, "B1 rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "1",
        "B1 count"
    );

    let b2 = dest_root.path().join("b2");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            "--no-single-branch",
            &gdeep_url,
            b2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B2 clone --no-single-branch");
    let mut expected_b2 = vec![gdeep.c1.clone(), gdeep.c3.clone(), gdeep.dev1.clone()];
    expected_b2.sort();
    assert_eq!(read_shallow_oids(&b2), expected_b2, "B2 shallow");

    let b3 = dest_root.path().join("b3");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "2",
            "--single-branch",
            "--no-tags",
            &linear_url,
            b3.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B3 clone --depth 2");
    assert_eq!(read_shallow_oids(&b3), vec![c2.clone()], "B3 shallow");
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &b3);
    assert_cli_success(&count, "B3 rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "2",
        "B3 count"
    );

    let b3_path = dest_root.path().join("b3-path");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "2",
            "--no-local",
            "--single-branch",
            "--no-tags",
            linear.path().to_str().unwrap(),
            b3_path.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B3 --no-local path");
    assert_eq!(
        read_shallow_oids(&b3_path),
        vec![c2.clone()],
        "B3 --no-local shallow"
    );

    let b5 = dest_root.path().join("b5");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "10",
            "--single-branch",
            "--no-tags",
            &linear_url,
            b5.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B5 depth past history");
    assert!(
        read_shallow_oids(&b5).is_empty(),
        "B5 must not write .libra/shallow"
    );
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &b5);
    assert_cli_success(&count, "B5 rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "3",
        "B5 full history"
    );

    let root_src = tempdir().expect("root source");
    git_success(root_src.path(), &["init", "-b", "main"]);
    git_success(root_src.path(), &["config", "user.name", "Root"]);
    git_success(root_src.path(), &["config", "user.email", "root@test"]);
    git_success(root_src.path(), &["config", "commit.gpgsign", "false"]);
    fs::write(root_src.path().join("only.txt"), "root\n").expect("write root");
    git_success(root_src.path(), &["add", "only.txt"]);
    git_success(root_src.path(), &["commit", "-m", "root"]);
    let root_oid =
        String::from_utf8_lossy(&super::git_output(root_src.path(), &["rev-parse", "HEAD"]).stdout)
            .trim()
            .to_string();
    let b4 = dest_root.path().join("b4");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--no-tags",
            &format!("file://{}", root_src.path().display()),
            b4.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "B4 single-root clone");
    assert_eq!(read_shallow_oids(&b4), vec![root_oid], "B4 shallow");

    let objects = run_libra_command(&["rev-list", "--objects", "--all"], &b1);
    assert_cli_success(&objects, "B6 objects");
    let object_text = String::from_utf8_lossy(&objects.stdout);
    assert!(
        !object_text.contains(c2),
        "B6 must not contain c2: {object_text}"
    );
    assert!(
        !object_text.contains(c1),
        "B6 must not contain c1: {object_text}"
    );
}

/// M-SCOPE: `--depth` implies `--single-branch` (S1), explicit `--single-branch`
/// (S2), `--no-single-branch` (S3), `-b` (S4), and a later source-only fetch
/// updates FETCH_HEAD only (S5).
#[test]
fn test_clone_depth_implies_single_branch_matrix() {
    use super::{assert_cli_success, create_gdeep_git_repo, run_libra_command};

    let gdeep = create_gdeep_git_repo();
    let url = format!("file://{}", gdeep.dir.path().display());
    let dest_root = tempdir().expect("scope dest root");

    let remote_refs = |repo: &std::path::Path| -> String {
        let out = run_libra_command(
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
            repo,
        );
        assert_cli_success(&out, "for-each-ref remotes");
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    let fetch_spec = |repo: &std::path::Path| -> String {
        let out = run_libra_command(&["config", "get", "remote.origin.fetch"], repo);
        assert_cli_success(&out, "config get remote.origin.fetch");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    let s1 = dest_root.path().join("s1");
    let out = run_libra_command(
        &["clone", "--depth", "1", &url, s1.to_str().unwrap()],
        dest_root.path(),
    );
    assert_cli_success(&out, "S1 clone --depth 1");
    let s1_refs = remote_refs(&s1);
    assert!(
        s1_refs.contains("refs/remotes/origin/main"),
        "S1 must have origin/main: {s1_refs}"
    );
    assert!(
        !s1_refs.contains("refs/remotes/origin/dev"),
        "S1 must not have origin/dev: {s1_refs}"
    );
    assert!(
        !s1_refs.contains("refs/remotes/origin/mr/"),
        "S1 must not have origin/mr: {s1_refs}"
    );
    assert_eq!(
        fetch_spec(&s1),
        "+refs/heads/main:refs/remotes/origin/main",
        "S1 fetch refspec"
    );

    let s2 = dest_root.path().join("s2");
    let out = run_libra_command(
        &[
            "clone",
            "--single-branch",
            gdeep.dir.path().to_str().unwrap(),
            s2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "S2 clone --single-branch path");
    let s2_refs = remote_refs(&s2);
    assert!(
        s2_refs.contains("refs/remotes/origin/main"),
        "S2 must have origin/main: {s2_refs}"
    );
    assert!(
        !s2_refs.contains("refs/remotes/origin/dev"),
        "S2 must not have origin/dev: {s2_refs}"
    );
    assert_eq!(
        fetch_spec(&s2),
        "+refs/heads/main:refs/remotes/origin/main",
        "S2 fetch refspec"
    );

    let s3 = dest_root.path().join("s3");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            "--no-single-branch",
            &url,
            s3.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "S3 clone --no-single-branch");
    let s3_refs = remote_refs(&s3);
    assert!(
        s3_refs.contains("refs/remotes/origin/main"),
        "S3 must have origin/main: {s3_refs}"
    );
    assert!(
        s3_refs.contains("refs/remotes/origin/dev"),
        "S3 must have origin/dev: {s3_refs}"
    );

    let s4 = dest_root.path().join("s4");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            "-b",
            "dev",
            &url,
            s4.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "S4 clone -b dev");
    let s4_refs = remote_refs(&s4);
    assert!(
        s4_refs.contains("refs/remotes/origin/dev"),
        "S4 must have origin/dev: {s4_refs}"
    );
    assert!(
        !s4_refs.contains("refs/remotes/origin/main"),
        "S4 must not have origin/main: {s4_refs}"
    );
    assert_eq!(
        fetch_spec(&s4),
        "+refs/heads/dev:refs/remotes/origin/dev",
        "S4 fetch refspec"
    );
    let head = run_libra_command(&["rev-parse", "--abbrev-ref", "HEAD"], &s4);
    assert_cli_success(&head, "S4 HEAD");
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        "dev",
        "S4 checks out dev"
    );

    let out = run_libra_command(&["fetch", "origin", "dev"], &s1);
    assert_cli_success(&out, "S5 fetch origin dev");
    let s5_refs = remote_refs(&s1);
    assert!(
        !s5_refs.contains("refs/remotes/origin/dev"),
        "S5 must not create origin/dev: {s5_refs}"
    );
    let fetch_head = fs::read_to_string(s1.join(".libra/FETCH_HEAD")).expect("S5 FETCH_HEAD");
    assert!(
        fetch_head.contains("branch 'dev'"),
        "S5 FETCH_HEAD must record dev: {fetch_head}"
    );
}

/// M-LOCAL: a plain local Git path ignores `--depth` / `--shallow-*` / `--filter`
/// with Git's warning text; `file://` and `--no-local` keep transport shallow;
/// local Libra sources stay D20.
#[test]
fn test_clone_local_path_ignores_shallow_options_matrix() {
    use super::{
        assert_cli_success, create_committed_repo_via_cli, create_linear_git_repo,
        read_shallow_oids, run_libra_command,
    };

    let (linear, _oids) = create_linear_git_repo(3);
    let src = linear.path();
    let dest_root = tempdir().expect("local-clone dest");

    let l1 = dest_root.path().join("l1");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            src.to_str().unwrap(),
            l1.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L1 plain path --depth 1");
    let l1_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        l1_err.contains("warning: --depth is ignored in local clones; use file:// instead."),
        "L1 Git warning: {l1_err}"
    );
    assert!(
        read_shallow_oids(&l1).is_empty(),
        "L1 must not write shallow"
    );
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &l1);
    assert_cli_success(&count, "L1 rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "3",
        "L1 complete history"
    );

    let l2 = dest_root.path().join("l2");
    let out = run_libra_command(
        &[
            "clone",
            "--shallow-since",
            "2000-01-01",
            "--shallow-exclude",
            "main",
            "--filter",
            "blob:none",
            src.to_str().unwrap(),
            l2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L2 ignored shallow opts");
    let l2_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        l2_err
            .contains("warning: --shallow-since is ignored in local clones; use file:// instead."),
        "L2 since warning: {l2_err}"
    );
    assert!(
        l2_err.contains(
            "warning: --shallow-exclude is ignored in local clones; use file:// instead."
        ),
        "L2 exclude warning: {l2_err}"
    );
    assert!(
        l2_err.contains("warning: --filter is ignored in local clones; use file:// instead."),
        "L2 filter warning: {l2_err}"
    );
    assert!(
        read_shallow_oids(&l2).is_empty(),
        "L2 must not write shallow"
    );

    let l3 = dest_root.path().join("l3");
    let out = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--depth",
            "2",
            src.to_str().unwrap(),
            l3.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L3 --no-local --depth 2");
    assert_eq!(
        read_shallow_oids(&l3).len(),
        1,
        "L3 transport shallow boundary"
    );
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &l3);
    assert_cli_success(&count, "L3 rev-list");
    assert_eq!(String::from_utf8_lossy(&count.stdout).trim(), "2", "L3 B3");

    let l3l = dest_root.path().join("l3l");
    let out = run_libra_command(
        &[
            "clone",
            "-l",
            "--depth",
            "1",
            src.to_str().unwrap(),
            l3l.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L3 -l --depth 1");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("warning: --depth is ignored in local clones; use file:// instead."),
        "L3 -l warning"
    );
    assert!(read_shallow_oids(&l3l).is_empty(), "L3 -l complete clone");

    let libra_src = create_committed_repo_via_cli();
    // Add a second commit so `--depth 1` genuinely truncates history on transport.
    fs::write(libra_src.path().join("second.txt"), "v2\n").expect("write second");
    assert_cli_success(
        &run_libra_command(&["add", "second.txt"], libra_src.path()),
        "add second.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "second", "--no-verify"], libra_src.path()),
        "commit second",
    );

    let l4_path = dest_root.path().join("l4-path");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            libra_src.path().to_str().unwrap(),
            l4_path.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L4 plain Libra --depth 1 uses local-clone semantics");
    let l4_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        l4_err.contains("warning: --depth is ignored in local clones; use file:// instead."),
        "L4 path warning: {l4_err}"
    );
    assert!(
        read_shallow_oids(&l4_path).is_empty(),
        "L4 plain path must not write shallow"
    );
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &l4_path);
    assert_cli_success(&count, "L4 path rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "2",
        "L4 plain path keeps complete history"
    );

    let l4_file = dest_root.path().join("l4-file");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            &format!("file://{}", libra_src.path().display()),
            l4_file.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L4 file:// Libra --depth 1 (CFP-08)");
    assert_eq!(
        read_shallow_oids(&l4_file).len(),
        1,
        "L4 file:// Libra --depth 1 writes shallow boundary"
    );
    let count = run_libra_command(&["rev-list", "--count", "HEAD"], &l4_file);
    assert_cli_success(&count, "L4 file:// rev-list");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        "1",
        "L4 file:// Libra --depth 1 truncates history to 1 commit"
    );

    let l5j = dest_root.path().join("l5-json");
    let out = run_libra_command(
        &[
            "--json",
            "clone",
            "--depth",
            "1",
            src.to_str().unwrap(),
            l5j.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L5 --json");
    let json = String::from_utf8_lossy(&out.stdout);
    assert!(
        json.contains("--depth is ignored in local clones; use file:// instead."),
        "L5 JSON warnings: {json}"
    );

    let l5q = dest_root.path().join("l5-quiet");
    let out = run_libra_command(
        &[
            "--quiet",
            "clone",
            "--depth",
            "1",
            src.to_str().unwrap(),
            l5q.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "L5 --quiet");
    let quiet_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        quiet_err.contains("warning: --depth is ignored in local clones; use file:// instead."),
        "L5 quiet still warns: {quiet_err}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("Cloned into"),
        "L5 quiet suppresses the success summary"
    );
}

/// M-SSRC: clone a Git-generated shallow source, reject-shallow, and corrupt
/// source metadata.
#[test]
fn test_clone_from_shallow_git_source_matrix() {
    use super::{
        assert_cli_success, create_linear_git_repo, git_success, read_shallow_oids,
        run_libra_command,
    };

    let (linear, oids) = create_linear_git_repo(3);
    let c3 = &oids[2];
    let dest_root = tempdir().expect("ssrc dest");
    let gshallow = dest_root.path().join("gshallow");
    git_success(
        dest_root.path(),
        &[
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--no-tags",
            &format!("file://{}", linear.path().display()),
            gshallow.to_str().unwrap(),
        ],
    );
    assert!(
        gshallow.join(".git").join("shallow").is_file(),
        "git must produce a shallow source"
    );

    let r1_path = dest_root.path().join("r1-path");
    let out = run_libra_command(
        &[
            "clone",
            gshallow.to_str().unwrap(),
            r1_path.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "R1 clone plain shallow path");
    assert_eq!(
        read_shallow_oids(&r1_path),
        vec![c3.clone()],
        "R1 path shallow"
    );
    assert_cli_success(
        &run_libra_command(&["log", "--oneline"], &r1_path),
        "R1 path log",
    );
    assert_cli_success(&run_libra_command(&["fsck"], &r1_path), "R1 path fsck");

    let r1_file = dest_root.path().join("r1-file");
    let out = run_libra_command(
        &[
            "clone",
            &format!("file://{}", gshallow.display()),
            r1_file.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "R1 clone file:// shallow");
    assert_eq!(
        read_shallow_oids(&r1_file),
        vec![c3.clone()],
        "R1 file shallow"
    );

    let r2 = dest_root.path().join("r2");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            gshallow.to_str().unwrap(),
            r2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(!out.status.success(), "R2 reject-shallow path");
    assert_eq!(out.status.code(), Some(128));
    let r2_err = String::from_utf8_lossy(&out.stderr);
    assert!(
        r2_err.contains("source repository is shallow, reject to clone."),
        "R2 Git text: {r2_err}"
    );
    assert!(!r2.join(".libra").exists(), "R2 must not leave a target");

    let r2_nl = dest_root.path().join("r2-nl");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            "--no-local",
            gshallow.to_str().unwrap(),
            r2_nl.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(!out.status.success(), "R2 reject-shallow --no-local");
    assert!(!r2_nl.join(".libra").exists());

    let r3 = dest_root.path().join("r3");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            linear.path().to_str().unwrap(),
            r3.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "R3 reject-shallow complete source");

    let r4 = dest_root.path().join("r4");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            &format!("file://{}", gshallow.display()),
            r4.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "R4 --depth 1 file:// shallow");
    assert_eq!(read_shallow_oids(&r4), vec![c3.clone()], "R4 boundary");
    assert_cli_success(&run_libra_command(&["log", "--oneline"], &r4), "R4 log");
    assert_cli_success(&run_libra_command(&["fsck"], &r4), "R4 fsck");
}

#[test]
fn test_clone_no_reject_shallow_overrides_reject_shallow() {
    use super::{assert_cli_success, create_linear_git_repo, git_success, run_libra_command};

    let (linear, _oids) = create_linear_git_repo(2);
    let root = tempdir().expect("no-reject-shallow destination root");
    let shallow = root.path().join("shallow");
    git_success(
        root.path(),
        &[
            "clone",
            "--depth",
            "1",
            "--single-branch",
            "--no-tags",
            &format!("file://{}", linear.path().display()),
            shallow.to_str().unwrap(),
        ],
    );
    assert!(
        shallow.join(".git").join("shallow").is_file(),
        "git must produce a shallow source"
    );

    // AC1: the later `--no-reject-shallow` wins, so the shallow source clones.
    let d1 = root.path().join("d1");
    let out = run_libra_command(
        &[
            "clone",
            "--reject-shallow",
            "--no-reject-shallow",
            shallow.to_str().unwrap(),
            d1.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --reject-shallow --no-reject-shallow");

    // AC2: the later `--reject-shallow` wins and the shallow source is refused.
    let d2 = root.path().join("d2");
    let out = run_libra_command(
        &[
            "clone",
            "--no-reject-shallow",
            "--reject-shallow",
            shallow.to_str().unwrap(),
            d2.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        !out.status.success(),
        "the later --reject-shallow must be honoured"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-REPO-003"),
        "expected the LBR-REPO-003 stable code: {stderr}"
    );
    assert!(
        !d2.join(".libra").exists(),
        "a refused clone must not leave a destination"
    );
}

#[test]
fn test_clone_separate_git_dir_and_bare_mutex() {
    use sha2::{Digest, Sha256};

    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    fn blob_hashes(dir: &std::path::Path, paths: &[String]) -> Vec<(String, String)> {
        paths
            .iter()
            .map(|path| {
                let out = run_libra_command(&["cat-file", "-p", &format!("HEAD:{path}")], dir);
                assert_cli_success(&out, "cat-file HEAD path");
                (path.clone(), hex::encode(Sha256::digest(&out.stdout)))
            })
            .collect()
    }

    fn worktree_hashes(root: &std::path::Path) -> Vec<(String, String)> {
        fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<(String, String)>) {
            for entry in std::fs::read_dir(dir).expect("read worktree dir") {
                let entry = entry.expect("worktree entry");
                let name = entry.file_name();
                if dir == base && name == ".libra" {
                    continue;
                }
                let path = entry.path();
                let file_type = entry.file_type().expect("worktree entry type");
                if file_type.is_dir() {
                    walk(base, &path, out);
                } else {
                    let relative = path
                        .strip_prefix(base)
                        .expect("relative worktree path")
                        .to_string_lossy()
                        .into_owned();
                    let bytes = std::fs::read(&path).expect("read worktree file");
                    out.push((relative, hex::encode(Sha256::digest(&bytes))));
                }
            }
        }
        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort();
        files
    }

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let url = format!("file://{}", src.path().display());

    // AC1/AC2/AC3: metadata in <G>, pointer at <W>/.libra, worktree checked out.
    let git_dir = root.path().join("meta");
    let work = root.path().join("w1");
    let out = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            git_dir.to_str().expect("git dir path"),
            url.as_str(),
            work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --separate-git-dir");
    assert!(
        super::repo_storage_db_path(&git_dir).is_file(),
        "AC1: the metadata database lives in <G>"
    );
    let pointer = std::fs::read_to_string(work.join(".libra")).expect("read the pointer file");
    let target = pointer
        .trim()
        .strip_prefix("gitdir:")
        .expect("pointer must start with `gitdir:`")
        .trim();
    assert_eq!(
        std::fs::canonicalize(target).expect("canonicalize pointer target"),
        std::fs::canonicalize(&git_dir).expect("canonicalize <G>"),
        "AC2: the pointer names <G>"
    );
    let names_out = run_libra_command(&["ls-tree", "-r", "--name-only", "HEAD"], src.path());
    assert_cli_success(&names_out, "source ls-tree");
    let names: Vec<String> = String::from_utf8_lossy(&names_out.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    let mut expected = blob_hashes(src.path(), &names);
    expected.sort();
    assert_eq!(
        worktree_hashes(&work),
        expected,
        "AC3: the initial checkout matches the source HEAD tree"
    );

    // AC4/AC5: `--bare` conflicts with `--separate-git-dir`.
    let bare_git = root.path().join("g2");
    let bare_work = root.path().join("w2");
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--separate-git-dir",
            bare_git.to_str().expect("git dir path"),
            url.as_str(),
            bare_work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert!(
        !out.status.success(),
        "--bare with --separate-git-dir must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "AC4: expected the LBR-CLI-002 stable code: {stderr}"
    );
    assert!(
        stderr.contains("options '--bare' and '--separate-git-dir' cannot be used together"),
        "AC5: expected Git's message: {stderr}"
    );
    assert!(
        !bare_git.exists() && !bare_work.exists(),
        "a refused clone must not create either directory"
    );

    // AC6/AC7: `--mirror` implies bare, so the same mutex applies.
    let mirror_git = root.path().join("g3");
    let mirror_work = root.path().join("w3");
    let out = run_libra_command(
        &[
            "clone",
            "--mirror",
            "--separate-git-dir",
            mirror_git.to_str().expect("git dir path"),
            url.as_str(),
            mirror_work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert!(
        !out.status.success(),
        "--mirror with --separate-git-dir must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("LBR-CLI-002"),
        "AC6: expected the LBR-CLI-002 stable code: {stderr}"
    );
    assert!(
        stderr.contains("options '--bare' and '--separate-git-dir' cannot be used together"),
        "AC7: expected Git's message: {stderr}"
    );

    // AC8: a missing source is rejected before anything is created.
    let missing_git = root.path().join("g4");
    let missing_work = root.path().join("w4");
    let out = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            missing_git.to_str().expect("git dir path"),
            root.path()
                .join("does-not-exist")
                .to_str()
                .expect("source path"),
            missing_work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert!(!out.status.success(), "a missing source must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-REPO-001"),
        "AC8: expected the LBR-REPO-001 stable code"
    );
    assert!(
        !missing_git.exists() && !missing_work.exists(),
        "a refused clone must not create either directory"
    );
}

#[test]
fn test_clone_separate_git_dir_pointer_commands() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let src_head = run_libra_command(&["rev-parse", "HEAD"], src.path());
    assert_cli_success(&src_head, "source rev-parse HEAD");
    let expected = String::from_utf8_lossy(&src_head.stdout).trim().to_string();

    let root = tempdir().unwrap();
    let git_dir = root.path().join("meta");
    let work = root.path().join("w1");
    let out = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            git_dir.to_str().expect("git dir path"),
            &format!("file://{}", src.path().display()),
            work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --separate-git-dir");

    // AC1: repository discovery follows the `gitdir:` pointer.
    let status = run_libra_command(&["status"], &work);
    assert_cli_success(&status, "AC1: status in a pointer worktree");

    // AC2: log walks the fetched history.
    let log = run_libra_command(&["log", "-n", "1"], &work);
    assert_cli_success(&log, "AC2: log -n 1 in a pointer worktree");
    assert!(
        String::from_utf8_lossy(&log.stdout).contains(&expected),
        "AC2: log must name the source HEAD commit"
    );

    // AC3: object reads resolve through the relocated metadata.
    let cat = run_libra_command(&["cat-file", "-t", "HEAD"], &work);
    assert_cli_success(&cat, "AC3: cat-file -t HEAD");
    assert_eq!(String::from_utf8_lossy(&cat.stdout), "commit\n");

    // AC4: the no-argument branch listing shows the checked-out branch.
    let branch = run_libra_command(&["branch"], &work);
    assert_cli_success(&branch, "AC4: branch in a pointer worktree");
    assert!(
        String::from_utf8_lossy(&branch.stdout).contains("main"),
        "AC4: branch must list main: {}",
        String::from_utf8_lossy(&branch.stdout)
    );

    // AC5: `alternates add <W>` records `<G>/objects`, not `<W>/.libra/objects`.
    let other = root.path().join("other");
    assert_cli_success(
        &run_libra_command(
            &["init", other.to_str().expect("other repo path")],
            root.path(),
        ),
        "init the alternates borrower",
    );
    let added = run_libra_command(
        &["alternates", "add", work.to_str().expect("workdir path")],
        &other,
    );
    assert_cli_success(&added, "AC5: alternates add");
    let alternates = std::fs::read_to_string(other.join(".libra/objects/info/alternates"))
        .expect("read the alternates file");
    let recorded: Vec<&str> = alternates
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        recorded.len(),
        1,
        "exactly one alternate must be recorded: {alternates}"
    );
    assert_eq!(
        std::fs::canonicalize(recorded[0]).expect("canonicalize the alternate"),
        std::fs::canonicalize(git_dir.join("objects")).expect("canonicalize <G>/objects"),
        "AC5: the alternate must point at <G>/objects"
    );
}

#[test]
fn test_clone_separate_git_dir_default_deny() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let git_dir = root.path().join("meta");
    let work = root.path().join("w1");
    let out = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            git_dir.to_str().expect("git dir path"),
            &format!("file://{}", src.path().display()),
            work.to_str().expect("workdir path"),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --separate-git-dir");

    // CFP-07 (#740): pointer-layout write commands (`restore`, `commit`,
    // `branch`, `checkout`) are now supported alongside read-only commands.
    std::fs::write(work.join("tracked.txt"), "dirty\n").expect("modify the tracked file");
    assert_cli_success(
        &run_libra_command(&["restore", "tracked.txt"], &work),
        "restore in pointer-layout worktree",
    );
    assert_eq!(
        std::fs::read_to_string(work.join("tracked.txt")).expect("restored file"),
        "tracked\n"
    );

    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Pointer Tester"], &work),
        "config user.name in pointer-layout worktree",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "pointer@example.com"], &work),
        "config user.email in pointer-layout worktree",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "--allow-empty", "-m", "x"], &work),
        "commit in pointer-layout worktree",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "newbranch"], &work),
        "branch creation in pointer-layout worktree",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "newbranch"], &work),
        "checkout in pointer-layout worktree",
    );
    assert_cli_success(
        &run_libra_command(&["status"], &work),
        "status stays allowed",
    );
    assert_cli_success(
        &run_libra_command(&["branch"], &work),
        "the bare branch listing stays allowed",
    );
}

#[test]
fn test_clone_revision_single_rev() {
    use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let root = tempdir().unwrap();
    let src = root.path().join("src");
    assert_cli_success(
        &run_libra_command(&["init", src.to_str().unwrap()], root.path()),
        "init source",
    );
    let identity: &[(&str, &str)] = &[
        ("LIBRA_COMMITTER_NAME", "t"),
        ("LIBRA_COMMITTER_EMAIL", "t@t"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@t"),
    ];
    let commit = |msg: &str| {
        assert_cli_success(
            &run_libra_command_with_env(&["commit", "--no-gpg-sign", "-m", msg], &src, identity),
            "commit",
        );
    };
    std::fs::write(src.join("a.txt"), "1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add s1");
    commit("s1");
    let s1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["tag", "v0"], &src), "tag v0");
    std::fs::write(src.join("a.txt"), "2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add s2");
    commit("s2");
    let s2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    // C2 on `side` is reachable only from that branch.
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &src),
        "switch side",
    );
    std::fs::write(src.join("b.txt"), "side\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &src), "add c2");
    commit("c2");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "back to main",
    );
    let url = format!("file://{}", src.display());

    // AC1/AC2/AC3/AC4: a bare revision clone of refs/heads/main.
    let bare = root.path().join("b");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--revision=refs/heads/main",
                "--bare",
                url.as_str(),
                bare.to_str().unwrap(),
            ],
            root.path(),
        ),
        "AC1: bare revision clone",
    );
    let head = run_libra_command(&["cat-file", "-p", "HEAD"], &bare);
    assert_cli_success(&head, "AC1: read the bare HEAD commit");
    let head_text = String::from_utf8_lossy(&head.stdout);
    assert!(head_text.contains("tree"), "AC1: HEAD is a commit");
    // HEAD resolves to S2, not to the side branch tip.
    let resolved = run_libra_command(&["rev-parse", "HEAD"], &bare);
    assert_cli_success(&resolved, "AC1: rev-parse HEAD");
    assert_eq!(
        String::from_utf8_lossy(&resolved.stdout).trim(),
        s2,
        "AC1: detached at S2"
    );

    // AC2: every object of the source is present iff reachable from S2.
    let all = run_libra_command(&["rev-list", "--objects", "--all"], &src);
    assert_cli_success(&all, "AC2: source object list");
    let reachable = run_libra_command(&["rev-list", "--objects", &s2], &src);
    assert_cli_success(&reachable, "AC2: S2 closure");
    let reachable_set: std::collections::HashSet<String> =
        String::from_utf8_lossy(&reachable.stdout)
            .lines()
            .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
            .collect();
    for line in String::from_utf8_lossy(&all.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        let exists = run_libra_command(&["cat-file", "-e", oid], &bare)
            .status
            .success();
        assert_eq!(
            exists,
            reachable_set.contains(oid),
            "AC2: object {oid} presence must match the requested closure"
        );
    }

    // AC3: no branch or tag rows survive (only built-in local rows).
    let branches = run_libra_command(&["branch", "--all"], &bare);
    let branches_out = String::from_utf8_lossy(&branches.stdout);
    assert!(
        !branches_out.contains("main") && !branches_out.contains("side"),
        "AC3: a revision clone keeps no branches: {branches_out}"
    );

    // AC4: no remote.origin.fetch configuration.
    let config = run_libra_command(&["config", "list"], &bare);
    let config_out = String::from_utf8_lossy(&config.stdout);
    assert!(
        !config_out.contains("remote.origin.fetch"),
        "AC4: no remote fetch refspec: {config_out}"
    );

    // AC5/AC6: a tag revision checks out S1 as a detached worktree.
    let work = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--revision=refs/tags/v0",
                url.as_str(),
                work.to_str().unwrap(),
            ],
            root.path(),
        ),
        "AC5: tag revision clone",
    );
    let status = run_libra_command(&["status", "--porcelain=v2", "--branch"], &work);
    assert_cli_success(&status, "AC5: status");
    let first_two: Vec<String> = String::from_utf8_lossy(&status.stdout)
        .lines()
        .take(2)
        .map(str::to_owned)
        .collect();
    assert_eq!(
        first_two,
        vec![
            format!("# branch.oid {s1}"),
            "# branch.head (detached)".to_string(),
        ]
    );

    // AC6: only the S1 closure is present.
    let reachable_s1 = run_libra_command(&["rev-list", "--objects", &s1], &src);
    assert_cli_success(&reachable_s1, "AC6: S1 closure");
    let s1_set: std::collections::HashSet<String> = String::from_utf8_lossy(&reachable_s1.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    for line in String::from_utf8_lossy(&all.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        let exists = run_libra_command(&["cat-file", "-e", oid], &work)
            .status
            .success();
        assert_eq!(
            exists,
            s1_set.contains(oid),
            "AC6: object {oid} presence must match the S1 closure"
        );
    }
}

#[test]
fn test_clone_revision_conflicts() {
    use crate::command::{create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let url = format!("file://{}", src.path().display());

    for extra in [vec!["--branch", "main"], vec!["--mirror"]] {
        let mut argv = vec!["clone", "--revision=refs/tags/v1"];
        argv.extend(extra.iter().copied());
        argv.push(url.as_str());
        let dest = root.path().join("out");
        argv.push(dest.to_str().unwrap());
        let out = run_libra_command(&argv, root.path());
        assert!(!out.status.success(), "--revision with {extra:?} must fail");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002")
                || String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-003"),
            "expected a CLI usage code: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn test_clone_config_overrides() {
    use crate::command::{
        assert_cli_success, create_committed_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    fn remotes(dir: &std::path::Path) -> Vec<String> {
        let out = run_libra_command(
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
            dir,
        );
        assert_cli_success(&out, "for-each-ref refs/remotes");
        let mut set: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().strip_prefix("refs/remotes/"))
            .filter_map(|rest| rest.split('/').next())
            .map(str::to_string)
            .collect();
        set.sort();
        set.dedup();
        set
    }

    let src = create_committed_repo_via_cli();
    let url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();

    // AC1: short and long forms both write the new repository's config.
    for (flag, dir) in [("-c", "d"), ("--config", "d1")] {
        let dest = root.path().join(dir);
        let out = run_libra_command(
            &[
                "clone",
                flag,
                "core.foo=bar",
                url.as_str(),
                dest.to_str().expect("dest"),
            ],
            root.path(),
        );
        assert_cli_success(&out, "AC1: clone with a config override");
        let got = run_libra_command(&["config", "get", "core.foo"], &dest);
        assert_cli_success(&got, "AC1: config get core.foo");
        assert_eq!(String::from_utf8_lossy(&got.stdout), "bar\n");
    }

    // AC2: repeated entries are stored in order.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-c",
                "a.b=1",
                "-c",
                "a.b=2",
                url.as_str(),
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC2: two entries",
    );
    let all = run_libra_command(&["config", "get", "--all", "a.b"], &d2);
    assert_cli_success(&all, "AC2: config get --all");
    assert_eq!(String::from_utf8_lossy(&all.stdout), "1\n2\n");

    // AC3: clone.defaultRemoteName applies before the initial fetch.
    let d3 = root.path().join("d3");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-c",
                "clone.defaultRemoteName=upstream",
                url.as_str(),
                d3.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC3: defaultRemoteName",
    );
    assert_eq!(remotes(&d3), vec!["upstream".to_string()]);

    // AC4: an explicit `--origin` wins over the config value.
    let d4 = root.path().join("d4");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-c",
                "clone.defaultRemoteName=inline",
                "--origin",
                "from_option",
                url.as_str(),
                d4.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC4: --origin wins",
    );
    assert_eq!(remotes(&d4), vec!["from_option".to_string()]);

    // AC5: the global config provides the default remote name.
    let global = root.path().join("global.db");
    let env: &[(&str, &str)] = &[(
        "LIBRA_CONFIG_GLOBAL_DB",
        global.to_str().expect("global db"),
    )];
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "config",
                "set",
                "--global",
                "clone.defaultRemoteName",
                "from_config",
            ],
            root.path(),
            env,
        ),
        "AC5: config set --global",
    );
    let d6 = root.path().join("d6");
    let out = run_libra_command_with_env(
        &["clone", url.as_str(), d6.to_str().expect("dest")],
        root.path(),
        env,
    );
    assert_cli_success(&out, "AC5: clone with the global default");
    assert_eq!(remotes(&d6), vec!["from_config".to_string()]);

    // AC6: an empty key is refused.
    let d5 = root.path().join("d5");
    let out = run_libra_command(
        &[
            "clone",
            "-c",
            "=v",
            url.as_str(),
            d5.to_str().expect("dest"),
        ],
        root.path(),
    );
    assert!(!out.status.success(), "AC6: an empty key must be refused");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-CLI-002"),
        "AC6: expected LBR-CLI-002: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn test_clone_local_hardlinks_and_no_local() {
    use std::os::unix::fs::MetadataExt;

    use crate::command::{
        assert_cli_success, create_committed_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    type ObjFile = (std::path::PathBuf, u64, u64, Vec<u8>);

    fn walk(base: &std::path::Path, dir: &std::path::Path, out: &mut Vec<ObjFile>) {
        for entry in std::fs::read_dir(dir).expect("read object dir") {
            let entry = entry.expect("object entry");
            let path = entry.path();
            let file_type = entry.file_type().expect("object type");
            if file_type.is_dir() {
                walk(base, &path, out);
                continue;
            }
            let relative = path.strip_prefix(base).expect("relative").to_path_buf();
            if relative == std::path::Path::new("info/alternates") {
                continue;
            }
            let meta = std::fs::metadata(&path).expect("metadata");
            let bytes = std::fs::read(&path).expect("read object");
            out.push((relative, meta.dev(), meta.ino(), bytes));
        }
    }

    fn object_files(root: &std::path::Path) -> Vec<ObjFile> {
        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort();
        files
    }

    let src = create_committed_repo_via_cli();
    let src_objects = src.path().join(".libra/objects");
    let source_files = object_files(&src_objects);
    assert!(!source_files.is_empty(), "the fixture must have objects");
    let url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();

    // AC1: `--local` and the default plain local path share inodes.
    for (flags, dir) in [(vec!["--local"], "d"), (vec![], "d1")] {
        let dest = root.path().join(dir);
        let mut argv = vec!["clone"];
        argv.extend(flags.iter().copied());
        argv.push(src.path().to_str().expect("src"));
        argv.push(dest.to_str().expect("dest"));
        assert_cli_success(&run_libra_command(&argv, root.path()), "AC1: local clone");
        for (relative, dev, ino, _bytes) in &source_files {
            let target = dest.join(".libra/objects").join(relative);
            let meta = std::fs::metadata(&target)
                .unwrap_or_else(|error| panic!("AC1: {} missing: {error}", target.display()));
            assert_eq!(
                (meta.dev(), meta.ino()),
                (*dev, *ino),
                "AC1: {} must share the source inode",
                relative.display()
            );
        }
    }

    // AC3: `--no-local` copies, never shares inodes.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                url.as_str(),
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC3: --no-local clone",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &d2),
        "AC3: destination is complete",
    );
    let source_inodes: std::collections::HashSet<(u64, u64)> = source_files
        .iter()
        .map(|(_, dev, ino, _)| (*dev, *ino))
        .collect();
    for (relative, dev, ino, _bytes) in object_files(&d2.join(".libra/objects")) {
        assert!(
            !source_inodes.contains(&(dev, ino)),
            "AC3: {} must not share the source inode",
            relative.display()
        );
    }

    // AC4: the injected first hard-link failure falls back to copying.
    let d3 = root.path().join("d3");
    let env: &[(&str, &str)] = &[
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_CLONE_HARDLINK_FAIL", "first"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "clone",
                src.path().to_str().expect("src"),
                d3.to_str().expect("dest"),
            ],
            root.path(),
            env,
        ),
        "AC4: fallback clone",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &d3),
        "AC4: destination is complete",
    );
    for (relative, dev, ino, _bytes) in object_files(&d3.join(".libra/objects")) {
        assert!(
            !source_inodes.contains(&(dev, ino)),
            "AC4: {} must be copied after the injected failure",
            relative.display()
        );
    }

    // AC5: an explicit `--local` fails hard when hard-linking fails.
    let d4 = root.path().join("d4");
    let out = run_libra_command_with_env(
        &[
            "clone",
            "--local",
            src.path().to_str().expect("src"),
            d4.to_str().expect("dest"),
        ],
        root.path(),
        env,
    );
    assert!(!out.status.success(), "AC5: explicit --local must fail");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("LBR-IO-002"),
        "AC5: expected LBR-IO-002: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn test_clone_local_rewrites_relative_alternates() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();

    // R owns the objects.
    let r = root.path().join("R");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().expect("src"),
                r.to_str().expect("R"),
            ],
            root.path(),
        ),
        "clone R",
    );

    // SA borrows R through a RELATIVE alternates entry and owns no objects.
    let sa = root.path().join("SA");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().expect("src"),
                sa.to_str().expect("SA"),
            ],
            root.path(),
        ),
        "clone SA",
    );
    for entry in std::fs::read_dir(sa.join(".libra/objects")).expect("read SA objects") {
        let entry = entry.expect("SA object entry");
        if entry.file_name() == "info" {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path).expect("clear SA objects");
        } else {
            std::fs::remove_file(&path).expect("clear SA objects");
        }
    }
    std::fs::write(
        sa.join(".libra/objects/info/alternates"),
        "../../../R/.libra/objects\n",
    )
    .expect("write the relative alternates");
    assert_cli_success(
        &run_libra_command(&["cat-file", "-p", "HEAD:tracked.txt"], &sa),
        "the relative alternates resolve inside SA",
    );

    // Cloning SA must rewrite the entry to an absolute path.
    let d8 = root.path().join("d8");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                sa.to_str().expect("SA"),
                d8.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC2: clone a source with relative alternates",
    );
    let alternates = std::fs::read_to_string(d8.join(".libra/objects/info/alternates"))
        .expect("read the destination alternates");
    let lines: Vec<&str> = alternates
        .lines()
        .filter(|l| !l.trim().is_empty())
        .collect();
    assert!(
        !lines.is_empty(),
        "the destination must keep the borrowed store"
    );
    for line in lines {
        assert!(
            std::path::Path::new(line.trim()).is_absolute(),
            "AC2: alternates entries must be absolute: {line}"
        );
    }
    let cat = run_libra_command(&["cat-file", "-p", "HEAD:tracked.txt"], &d8);
    assert_cli_success(
        &cat,
        "AC2: the borrowed blob is readable through the rewrite",
    );
}

#[cfg(unix)]
#[test]
fn test_clone_no_hardlinks_copies_objects() {
    use std::os::unix::fs::MetadataExt;

    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut Vec<(std::path::PathBuf, u64, u64, Vec<u8>)>,
    ) {
        for entry in std::fs::read_dir(dir).expect("read object dir") {
            let entry = entry.expect("object entry");
            let path = entry.path();
            let file_type = entry.file_type().expect("object type");
            if file_type.is_dir() {
                walk(base, &path, out);
                continue;
            }
            let relative = path.strip_prefix(base).expect("relative").to_path_buf();
            if relative == std::path::Path::new("info/alternates") {
                continue;
            }
            let meta = std::fs::metadata(&path).expect("metadata");
            let bytes = std::fs::read(&path).expect("read object");
            out.push((relative, meta.dev(), meta.ino(), bytes));
        }
    }

    let src = create_committed_repo_via_cli();
    let src_objects = src.path().join(".libra/objects");
    let mut source_files = Vec::new();
    walk(&src_objects, &src_objects, &mut source_files);
    source_files.sort();
    assert!(!source_files.is_empty());

    let root = tempdir().unwrap();
    let dest = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-hardlinks",
                src.path().to_str().expect("src"),
                dest.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC1: --no-hardlinks clone",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &dest),
        "AC1: destination complete",
    );

    let mut dest_files = Vec::new();
    walk(
        &dest.join(".libra/objects"),
        &dest.join(".libra/objects"),
        &mut dest_files,
    );
    dest_files.sort();
    assert_eq!(
        dest_files.len(),
        source_files.len(),
        "AC1: every source object must be copied"
    );
    for ((src_rel, _, _, src_bytes), (dest_rel, dev, ino, dest_bytes)) in
        source_files.iter().zip(dest_files.iter())
    {
        assert_eq!(src_rel, dest_rel, "AC1: object layout matches");
        assert_eq!(src_bytes, dest_bytes, "AC1: identical content");
        assert!(
            !(*dev
                == source_files
                    .iter()
                    .find(|(r, _, _, _)| r == src_rel)
                    .map(|(_, d, i, _)| (*d, *i))
                    .unwrap()
                    .0
                && *ino
                    == source_files
                        .iter()
                        .find(|(r, _, _, _)| r == src_rel)
                        .map(|(_, d, i, _)| (*d, *i))
                        .unwrap()
                        .1),
            "AC1: {} must not share the source inode",
            dest_rel.display()
        );
    }
}

#[cfg(unix)]
#[test]
fn test_clone_path_git_suffix_fallback() {
    use std::os::unix::fs::MetadataExt;

    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let src_head = run_libra_command(&["rev-parse", "HEAD"], src.path());
    assert_cli_success(&src_head, "source rev-parse HEAD");
    let expected = String::from_utf8_lossy(&src_head.stdout).trim().to_string();
    let bare_url = format!("file://{}", src.path().display());

    // AC1: `clone foo` finds the bare `foo.git` next to it.
    let t1 = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["clone", "--bare", bare_url.as_str(), "foo.git"],
            t1.path(),
        ),
        "create foo.git",
    );
    assert_cli_success(
        &run_libra_command(&["clone", "foo"], t1.path()),
        "AC1: clone foo resolves foo.git",
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &t1.path().join("foo"));
    assert_cli_success(&head, "AC1: cloned HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), expected);

    // AC2/AC3: a `file://` URL falls back too, and never hard-links.
    let t2 = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(
            &["clone", "--bare", bare_url.as_str(), "foo.git"],
            t2.path(),
        ),
        "create the second foo.git",
    );
    let dst = t2.path().join("dst");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &format!("file://{}/foo", t2.path().display()),
                dst.to_str().expect("dst"),
            ],
            t2.path(),
        ),
        "AC2: file:// falls back to foo.git",
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &dst);
    assert_cli_success(&head, "AC2: cloned HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), expected);

    fn walk(dir: &std::path::Path, out: &mut Vec<(u64, u64)>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let entry = entry.expect("entry");
            let path = entry.path();
            let file_type = entry.file_type().expect("type");
            if file_type.is_dir() {
                walk(&path, out);
            } else {
                let meta = std::fs::metadata(&path).expect("meta");
                out.push((meta.dev(), meta.ino()));
            }
        }
    }
    let mut source_inodes = Vec::new();
    walk(
        &t2.path().join("foo.git").join("objects"),
        &mut source_inodes,
    );
    let mut dest_inodes = Vec::new();
    walk(&dst.join(".libra/objects"), &mut dest_inodes);
    for inode in dest_inodes {
        assert!(
            !source_inodes.contains(&inode),
            "AC3: file:// must not hard-link objects"
        );
    }
}

#[test]
fn clone_reference_borrows_every_object() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let reference = root.path().join("R");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().expect("src"),
                reference.to_str().expect("reference"),
            ],
            root.path(),
        ),
        "clone the reference repository",
    );

    let dest = root.path().join("d");
    let out = run_libra_command(
        &[
            "clone",
            "--json",
            "--reference",
            reference.to_str().expect("reference"),
            &format!("file://{}", src.path().display()),
            dest.to_str().expect("dest"),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --reference --json");

    // AC2: nothing is transferred from the source.
    let payload = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(payload.trim()).expect("clone json");
    assert_eq!(
        value["data"]["objects_fetched"]
            .as_u64()
            .unwrap_or(u64::MAX),
        0,
        "AC2: --reference must not transfer objects: {payload}"
    );

    // AC3: the destination object store itself stays empty.
    fn count_files(dir: &std::path::Path) -> usize {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| {
                        let path = entry.path();
                        if path.is_dir() {
                            if entry.file_name() == "info" {
                                0
                            } else {
                                count_files(&path)
                            }
                        } else {
                            1
                        }
                    })
                    .sum()
            })
            .unwrap_or(0)
    }
    assert_eq!(
        count_files(&dest.join(".libra/objects")),
        0,
        "AC3: the destination object store is empty"
    );

    // AC4: objects are readable through the borrowed store.
    assert_cli_success(
        &run_libra_command(&["cat-file", "-p", "HEAD:tracked.txt"], &dest),
        "AC4: cat-file through the alternate",
    );
}

#[test]
fn clone_promisor_lazy_fetches_a_missing_object() {
    use crate::command::{
        assert_cli_success, create_committed_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let clone = |dir: &str| {
        let dest = root.path().join(dir);
        assert_cli_success(
            &run_libra_command(
                &[
                    "clone",
                    "--no-local",
                    &format!("file://{}", src.path().display()),
                    dest.to_str().expect("dest"),
                ],
                root.path(),
            ),
            "clone --no-local",
        );
        assert_cli_success(
            &run_libra_command(
                &["config", "set", "extensions.partialClone", "origin"],
                &dest,
            ),
            "mark the clone as partial",
        );
        // Empty the local object store: every object is remote now.
        let packs = dest.join(".libra/objects/pack");
        if packs.is_dir() {
            for entry in std::fs::read_dir(&packs).expect("read the pack dir") {
                let path = entry.expect("pack entry").path();
                let _ = std::fs::remove_file(path);
            }
        }
        dest
    };

    // AC1/AC2/AC4: the read fetches the closure on demand, once, and persists it.
    let d = clone("d");
    let env: &[(&str, &str)] = &[("LIBRA_TEST", "1")];
    let out = run_libra_command_with_env(&["cat-file", "-p", "HEAD:tracked.txt"], &d, env);
    assert_cli_success(&out, "AC1: cat-file through the promisor remote");
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lazy_lines = stderr
        .lines()
        .filter(|line| line.starts_with("libra-test: lazy-fetch"))
        .count();
    assert_eq!(lazy_lines, 1, "AC2: exactly one lazy fetch: {stderr}");
    assert!(
        run_libra_command(&["cat-file", "-p", "HEAD:tracked.txt"], &d)
            .status
            .success(),
        "AC4: the fetched objects are persisted"
    );
}

#[test]
fn clone_rejects_unimplemented_object_filters() {
    use crate::command::{create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    for (index, filter) in [
        "sparse:path=/tmp/sparse",
        "sparse:oid=",
        "combine:",
        "combine:blob:none+",
        "object:type=bogus",
        "tree:-1",
        "unknown:foo",
    ]
    .into_iter()
    .enumerate()
    {
        let dest = root.path().join(format!("r{index}"));
        let out = run_libra_command(
            &[
                "clone",
                "--no-local",
                "--bare",
                &format!("--filter={filter}"),
                src.path().to_str().expect("src"),
                dest.to_str().expect("dest"),
            ],
            root.path(),
        );
        assert!(!out.status.success(), "filter {filter} must be refused");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-UNSUPPORTED-001"),
            "filter {filter}: expected LBR-UNSUPPORTED-001: {stderr}"
        );
        assert!(
            !dest.exists(),
            "filter {filter} must not create the destination"
        );
    }
}

#[test]
fn clone_validates_sparse_oid_filters() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let clone_filter = |filter: &str, dir: &str| {
        let dest = root.path().join(dir);
        run_libra_command(
            &[
                "clone",
                "--no-local",
                "--bare",
                filter,
                src.path().to_str().expect("src"),
                dest.to_str().expect("dest"),
            ],
            root.path(),
        )
    };

    // CFP-11 AC1: a missing blob is an access error with Git's exact OID wording
    // (`'main:no-such-name'`, NOT `'sparse:oid=main:no-such-name'`) and must not
    // create the destination directory.
    let out = clone_filter("--filter=sparse:oid=main:no-such-name", "e1");
    assert!(!out.status.success(), "AC1: missing sparse blob must fail");
    assert!(!root.path().join("e1").exists(), "AC1: dst must not exist");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-003"), "AC1: {stderr}");
    assert!(
        stderr.contains("unable to access sparse blob in 'main:no-such-name'"),
        "AC1: expected exact Git wording without sparse:oid= prefix, got:\n{stderr}"
    );

    // CFP-11 AC2: a commit (not a blob) is a parse error with `'main'` wording.
    let out = clone_filter("--filter=sparse:oid=main", "e2");
    assert!(!out.status.success(), "AC2: a commit oid must fail");
    assert!(!root.path().join("e2").exists(), "AC2: dst must not exist");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("LBR-CLI-003"), "AC2: {stderr}");
    assert!(
        stderr.contains("unable to parse sparse filter data in 'main'"),
        "AC2: expected exact Git wording without sparse:oid= prefix, got:\n{stderr}"
    );

    // AC6: a well-formed rule blob is accepted.
    std::fs::write(src.path().join("only-one"), "/a.txt\n").expect("write the rule file");
    let add = run_libra_command(&["add", "only-one"], src.path());
    assert_cli_success(&add, "stage the rule file");
    let commit = run_libra_command(&["commit", "-m", "add the sparse rule file"], src.path());
    assert_cli_success(&commit, "commit the rule file");
    let out = clone_filter("--filter=sparse:oid=main:only-one", "e3");
    assert_cli_success(&out, "AC6: the rule blob is accepted");
}

#[test]
fn test_clone_filter_promisor_config_and_combine() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    std::fs::create_dir_all(src.path().join("sub")).expect("mkdir sub");
    std::fs::write(src.path().join("sub/inner.txt"), "inner\n").expect("write inner");
    assert_cli_success(
        &run_libra_command(&["add", "sub/inner.txt"], src.path()),
        "stage the nested file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add a nested directory"], src.path()),
        "commit the nested file",
    );
    let source_url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();

    let bare_clone = |name: &str, extra: &[&str]| {
        let dest = root.path().join(name);
        let mut argv = vec!["clone", "--bare"];
        argv.extend_from_slice(extra);
        argv.push(&source_url);
        let dest_str = dest.to_str().expect("dest").to_string();
        argv.push(&dest_str);
        assert_cli_success(
            &run_libra_command(&argv, root.path()),
            "bare blob:none clone",
        );
        dest
    };
    let config_get = |repo: &std::path::Path, key: &str| {
        let out = run_libra_command(&["config", "get", key], repo);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    // AC1/AC2/AC3: the promisor rows follow the effective remote name.
    let d = bare_clone("d", &["-o", "upstream", "--filter=blob:none"]);
    for (key, expected) in [
        ("remote.upstream.promisor", "true"),
        ("remote.upstream.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "upstream"),
    ] {
        assert_eq!(config_get(&d, key), expected, "AC1: {key}");
    }
    let d2 = bare_clone(
        "d2",
        &["-c", "clone.defaultRemoteName=cfg", "--filter=blob:none"],
    );
    for (key, expected) in [
        ("remote.cfg.promisor", "true"),
        ("remote.cfg.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "cfg"),
    ] {
        assert_eq!(config_get(&d2, key), expected, "AC2: {key}");
    }
    let d3 = bare_clone("d3", &["--filter=blob:none"]);
    for (key, expected) in [
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "origin"),
    ] {
        assert_eq!(config_get(&d3, key), expected, "AC3: {key}");
    }

    // AC4: commits and trees present, blobs absent, in all three clones.
    let listing = run_libra_command(&["rev-list", "--objects", "--all"], src.path());
    assert_cli_success(&listing, "AC4: list the source objects");
    let mut checked = 0usize;
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        if oid.len() < 8 {
            continue;
        }
        let kind = run_libra_command(&["cat-file", "-t", oid], src.path());
        let kind = String::from_utf8_lossy(&kind.stdout).trim().to_string();
        if kind.is_empty() {
            continue;
        }
        let expect_present = kind != "blob";
        for repo in [&d, &d2, &d3] {
            // `--offline` keeps the promisor lazy fetch from materialising the
            // blob during the existence check (CL-29).
            let present = run_libra_command(&["--offline", "cat-file", "-e", oid], repo)
                .status
                .success();
            assert_eq!(present, expect_present, "AC4: {oid} ({kind}) in {:?}", repo);
            checked += 1;
        }
    }
    assert!(checked > 0, "AC4: the object set must not be empty");

    // CFP-10 AC2: general `combine:` forms and repeated `--filter` combinations
    // are accepted and record their canonical combined filter spec.
    for (index, (spec, expected_cfg)) in [
        ("combine:blob:none+tree:2", "combine:blob:none+tree:2"),
        ("combine:tree:2+blob:none", "combine:tree:2+blob:none"),
        (
            "combine:blob:none+object:type=blob",
            "combine:blob:none+object:type=blob",
        ),
        (
            "combine:blob:none+blob:limit=1024",
            "combine:blob:none+blob:limit=1024",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let dest = root.path().join(format!("c{index}"));
        let out = run_libra_command(
            &[
                "clone",
                "--bare",
                &format!("--filter={spec}"),
                &source_url,
                dest.to_str().expect("dest"),
            ],
            root.path(),
        );
        assert_cli_success(&out, &format!("CFP-10 AC2 combine {spec}"));
        assert_eq!(
            config_get(&dest, "remote.origin.partialclonefilter"),
            expected_cfg,
            "CFP-10 AC2 config for {spec}"
        );
    }
    for (index, (first, second, expected_cfg)) in [
        ("tree:1", "tree:2", "combine:tree:1+tree:2"),
        ("tree:2", "blob:none", "combine:tree:2+blob:none"),
        (
            "blob:none",
            "object:type=blob",
            "combine:blob:none+object:type=blob",
        ),
        (
            "blob:none",
            "blob:limit=1024",
            "combine:blob:none+blob:limit=1024",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let dest = root.path().join(format!("m{index}"));
        let out = run_libra_command(
            &[
                "clone",
                "--bare",
                &format!("--filter={first}"),
                &format!("--filter={second}"),
                &source_url,
                dest.to_str().expect("dest"),
            ],
            root.path(),
        );
        assert_cli_success(&out, &format!("CFP-10 AC2 repeated ({first}, {second})"));
        assert_eq!(
            config_get(&dest, "remote.origin.partialclonefilter"),
            expected_cfg,
            "CFP-10 AC2 config for ({first}, {second})"
        );
    }

    // AC7: a remote that does not advertise `filter` fails closed.
    let dest = root.path().join("e3");
    let out = crate::command::run_libra_command_with_env(
        &[
            "clone",
            "--filter=blob:none",
            &source_url,
            dest.to_str().expect("dest"),
        ],
        root.path(),
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_UPLOAD_PACK_NO_FILTER", "1"),
        ],
    );
    // CL-24 rewrote this transition assertion: a remote without the capability
    // falls back to a full clone instead of refusing.
    assert!(
        out.status.success(),
        "AC7: the fallback clone succeeds: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn test_clone_combine_tree_depth_and_fallback() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    std::fs::create_dir_all(src.path().join("sub")).expect("mkdir sub");
    std::fs::write(src.path().join("sub/inner.txt"), "inner\n").expect("write inner");
    assert_cli_success(
        &run_libra_command(&["add", "sub/inner.txt"], src.path()),
        "stage the nested file",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add a nested directory"], src.path()),
        "commit the nested file",
    );
    let source_url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();

    // Collect the source's objects, their types, and each commit's root tree.
    let listing = run_libra_command(&["rev-list", "--objects", "--all"], src.path());
    assert_cli_success(&listing, "list the source objects");
    let mut commits = Vec::new();
    let mut blobs = Vec::new();
    let mut trees = Vec::new();
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        let kind = run_libra_command(&["cat-file", "-t", oid], src.path());
        match String::from_utf8_lossy(&kind.stdout).trim() {
            "commit" => commits.push(oid.to_string()),
            "blob" => blobs.push(oid.to_string()),
            "tree" => trees.push(oid.to_string()),
            _ => {}
        }
    }
    assert!(!commits.is_empty() && !blobs.is_empty(), "fixture kinds");
    let mut root_trees = Vec::new();
    for commit in &commits {
        let out = run_libra_command(&["rev-parse", &format!("{commit}^{{tree}}")], src.path());
        let tree = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !tree.is_empty() {
            root_trees.push(tree);
        }
    }
    assert!(!root_trees.is_empty(), "root trees");
    let non_root_trees = trees
        .iter()
        .filter(|tree| !root_trees.contains(tree))
        .cloned()
        .collect::<Vec<_>>();

    let clone_bare = |name: &str, filters: &[&str]| {
        let dest = root.path().join(name);
        let mut argv = vec!["clone", "--bare"];
        for filter in filters {
            argv.push(filter);
        }
        argv.push(&source_url);
        let dest_str = dest.to_str().expect("dest").to_string();
        argv.push(&dest_str);
        assert_cli_success(&run_libra_command(&argv, root.path()), "bare combine clone");
        dest
    };
    // `--offline` keeps the promisor lazy fetch from materialising an object
    // during the existence check (CL-29).
    let exists = |repo: &std::path::Path, oid: &str| {
        run_libra_command(&["--offline", "cat-file", "-e", oid], repo)
            .status
            .success()
    };

    // AC1: the canonical filter value is recorded.
    let d = clone_bare("d", &["--filter=blob:none", "--filter=tree:1"]);
    let out = run_libra_command(&["config", "get", "remote.origin.partialclonefilter"], &d);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "combine:blob:none+tree:1",
        "AC1"
    );

    // AC2/AC3/AC4/AC5: commits and root trees stay, deeper trees and blobs go.
    for commit in &commits {
        assert!(exists(&d, commit), "AC2: commit {commit}");
    }
    for tree in &root_trees {
        assert!(exists(&d, tree), "AC3: root tree {tree}");
    }
    for tree in &non_root_trees {
        assert!(
            !exists(&d, tree),
            "AC4: non-root tree {tree} must be absent"
        );
    }
    for blob in &blobs {
        assert!(!exists(&d, blob), "AC5: blob {blob} must be absent");
    }

    // AC6: the three equivalent forms produce the same object set as `d`.
    for (index, filters) in [
        vec!["--filter=combine:blob:none+tree:1"],
        vec!["--filter=combine:tree:1+blob:none"],
        vec!["--filter=tree:1", "--filter=blob:none"],
    ]
    .into_iter()
    .enumerate()
    {
        let repo = clone_bare(&format!("e{index}"), &filters);
        for oid in commits
            .iter()
            .chain(root_trees.iter())
            .chain(non_root_trees.iter())
            .chain(blobs.iter())
        {
            assert_eq!(
                exists(&repo, oid),
                exists(&d, oid),
                "AC6: {filters:?} must match the canonical clone for {oid}"
            );
        }
    }

    // AC7: without the `filter` capability every form falls back to a full clone.
    for (index, filters) in [
        vec!["--filter=blob:none"],
        vec!["--filter=blob:none", "--filter=tree:1"],
        vec!["--filter=tree:1", "--filter=blob:none"],
        vec!["--filter=combine:blob:none+tree:1"],
        vec!["--filter=combine:tree:1+blob:none"],
    ]
    .into_iter()
    .enumerate()
    {
        let dest = root.path().join(format!("f{index}"));
        let mut argv = vec!["clone", "--bare"];
        argv.extend(filters.iter().copied());
        argv.push(&source_url);
        let dest_str = dest.to_str().expect("dest").to_string();
        argv.push(&dest_str);
        let out = crate::command::run_libra_command_with_env(
            &argv,
            root.path(),
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_TEST_UPLOAD_PACK_NO_FILTER", "1"),
            ],
        );
        assert_cli_success(&out, "AC7: fallback clone");
        for oid in commits.iter().chain(trees.iter()).chain(blobs.iter()) {
            assert!(exists(&dest, oid), "AC7: {filters:?} must keep {oid}");
        }
    }

    // CFP-10 AC2: general combinations succeed and evaluate accurately on bare clones.
    for (index, sample) in [
        vec!["--filter=combine:blob:none+tree:2"],
        vec!["--filter=combine:blob:none+object:type=blob"],
        vec!["--filter=blob:none", "--filter=tree:2"],
        vec!["--filter=blob:none", "--filter=object:type=blob"],
    ]
    .into_iter()
    .enumerate()
    {
        let dest = root.path().join(format!("g{index}"));
        let mut argv = vec!["clone", "--bare"];
        argv.extend(sample.iter().copied());
        argv.push(&source_url);
        let dest_str = dest.to_str().expect("dest").to_string();
        argv.push(&dest_str);
        let out = run_libra_command(&argv, root.path());
        assert_cli_success(&out, &format!("CFP-10 AC2: {sample:?} must succeed"));
        for blob in &blobs {
            assert!(
                !exists(&dest, blob),
                "CFP-10 AC2: {sample:?} includes blob:none so blob {blob} must be absent"
            );
        }
    }
}

#[test]
fn test_clone_sparse_oid_filter_and_missing_boundary() {
    use crate::command::{assert_cli_success, run_libra_command};

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init source");
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    std::fs::write(sp.join("one.t"), "one\n").expect("write one.t");
    std::fs::write(sp.join("two.t"), "two\n").expect("write two.t");
    std::fs::write(sp.join("only-one"), "/one.t\n").expect("write only-one");
    assert_cli_success(&run_libra_command(&["add", "."], sp), "stage the fixture");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp),
        "commit the fixture",
    );

    let rev_parse = |spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], sp);
        assert_cli_success(&out, "rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let one_blob = rev_parse("HEAD:one.t");
    let two_blob = rev_parse("HEAD:two.t");
    let rules_blob = rev_parse("HEAD:only-one");
    assert!(
        one_blob != two_blob && one_blob != rules_blob && two_blob != rules_blob,
        "the three fixture blobs must differ"
    );

    let root = tempdir().expect("dest root");
    let dest = root.path().join("d");
    let source_url = format!("file://{}", sp.display());
    let clone = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=sparse:oid=main:only-one",
            &source_url,
            dest.to_str().expect("dest"),
        ],
        root.path(),
    );
    // AC1
    assert_cli_success(&clone, "AC1: sparse:oid clone");

    // AC2: commits and trees stay; only the matched blob is present.
    let listing = run_libra_command(&["rev-list", "--objects", "--all"], sp);
    assert_cli_success(&listing, "AC2: list the source objects");
    let mut checked = 0usize;
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        if oid.len() < 8 {
            continue;
        }
        let kind = run_libra_command(&["cat-file", "-t", oid], sp);
        let kind = String::from_utf8_lossy(&kind.stdout).trim().to_string();
        if kind.is_empty() {
            continue;
        }
        let present = run_libra_command(&["--offline", "cat-file", "-e", oid], &dest)
            .status
            .success();
        let expected = kind == "commit" || kind == "tree" || oid == one_blob;
        assert_eq!(present, expected, "AC2: {oid} ({kind})");
        checked += 1;
    }
    assert!(checked > 0, "AC2: the object set must not be empty");

    // AC3/AC6: the promisor rows record the filter verbatim.
    let get = |key: &str| {
        let out = run_libra_command(&["config", "get", key], &dest);
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    assert_eq!(get("remote.origin.promisor"), "true\n", "AC3");
    assert_eq!(
        get("remote.origin.partialclonefilter"),
        "sparse:oid=main:only-one\n",
        "AC6"
    );

    // AC4: the bare clone maps remote `refs/heads/*` directly to `refs/heads/*`
    // (DEFER-CLN-08 / CFP-01) with no `refs/remotes/origin/*` tracking refs.
    let show_ref = run_libra_command(&["show-ref"], &dest);
    let show_ref_stdout = String::from_utf8_lossy(&show_ref.stdout);
    assert!(
        show_ref_stdout.contains("refs/heads/main")
            && !show_ref_stdout.contains("refs/remotes/origin/"),
        "AC4: {show_ref_stdout}"
    );

    // AC5: the filtered-out blob is fetched on demand.
    let source_content = run_libra_command(&["cat-file", "-p", "HEAD:two.t"], sp);
    assert_cli_success(&source_content, "AC5: source content");
    let fetched = run_libra_command(&["cat-file", "-p", &two_blob], &dest);
    assert_cli_success(&fetched, "AC5: on-demand blob fetch");
    assert_eq!(
        fetched.stdout, source_content.stdout,
        "AC5: fetched contents"
    );
}

/// Run `libra` on a pty with stdout redirected to a file, returning whether the
/// child succeeded and everything the terminal (that is, stderr) saw.
fn run_libra_in_pty_with_stdout_file(
    args: &[&str],
    cwd: &std::path::Path,
    stdout_path: &std::path::Path,
) -> (bool, String) {
    run_libra_in_pty_with_stdout_file_and_env(args, cwd, stdout_path, &[])
}

fn run_libra_in_pty_with_stdout_file_and_env(
    args: &[&str],
    cwd: &std::path::Path,
    stdout_path: &std::path::Path,
    extra_env: &[(&str, &str)],
) -> (bool, String) {
    use std::io::Read;

    use portable_pty::{CommandBuilder, PtySize, native_pty_system};

    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME");

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");
    let quote = |arg: &str| format!("'{}'", arg.replace('\'', "'\\''"));
    let quoted = args
        .iter()
        .map(|arg| quote(arg))
        .collect::<Vec<_>>()
        .join(" ");
    let output = quote(&stdout_path.to_string_lossy());
    let script = format!("{quoted} >{output}");
    // ConPTY needs the full path of the Git for Windows shell.
    let (program, shell_args) = libra_core::utils::shell_cmd::git_posix_shell_invocation(&script)
        .expect("resolve shell for PTY redirection");
    let mut cmd = CommandBuilder::new(program);
    for arg in shell_args {
        cmd.arg(arg);
    }
    cmd.cwd(cwd);
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", &home);
    cmd.env("USERPROFILE", &home);
    cmd.env("XDG_CONFIG_HOME", &config_home);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = pair.slave.spawn_command(cmd).expect("spawn on the pty");
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader().expect("pty reader");
    #[cfg(windows)]
    let mut writer = pair.master.take_writer().expect("pty writer");
    let drain = std::thread::spawn(move || {
        let mut terminal = Vec::new();
        let mut buf = [0; 4096];
        #[cfg(windows)]
        let mut answered = false;
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            terminal.extend_from_slice(&buf[..n]);
            #[cfg(windows)]
            super::answer_cursor_query(&terminal, &mut writer, &mut answered);
        }
        terminal
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    let status = loop {
        match child.try_wait().expect("poll the PTY child") {
            Some(status) => break status,
            None if std::time::Instant::now() >= deadline => {
                child.kill().expect("terminate unresponsive PTY child");
                child.wait().expect("reap PTY child");
                panic!("PTY child did not exit within 90 seconds");
            }
            None => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    };
    drop(pair.master);
    let output = drain.join().expect("collect pty output");
    (
        status.success(),
        String::from_utf8_lossy(&output).into_owned(),
    )
}

#[test]
fn test_clone_partial_progress_and_e2e_lazy_fetch() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Source: commit 1 carries a.txt, commit 2 drops it, so a.txt's blob is
    // reachable from S1 only.
    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init source");
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    std::fs::write(sp.join("a.txt"), "alpha\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], sp), "stage a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp),
        "commit c1",
    );
    let s1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], sp);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    std::fs::remove_file(sp.join("a.txt")).expect("remove a.txt");
    std::fs::write(sp.join("b.txt"), "beta\n").expect("write b.txt");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "stage the removal");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], sp),
        "commit c2",
    );

    let blob = {
        let out = run_libra_command(&["rev-parse", &format!("{s1}:a.txt")], sp);
        assert_cli_success(&out, "resolve a.txt blob");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let source_stdout = {
        let out = run_libra_command(&["cat-file", "-p", &blob], sp);
        assert_cli_success(&out, "source stdout");
        out.stdout
    };

    let root = tempdir().expect("dest root");
    let source_url = format!("file://{}", sp.display());
    let bare_clone = |name: &str| {
        let dest = root.path().join(name);
        assert_cli_success(
            &run_libra_command(
                &[
                    "clone",
                    "--bare",
                    "--filter=blob:none",
                    &source_url,
                    dest.to_str().expect("dest"),
                ],
                root.path(),
            ),
            "bare blob:none clone",
        );
        dest
    };

    // AC1: the filtered blob is absent before any on-demand fetch.
    let d = bare_clone("d");
    assert!(
        !run_libra_command(&["--offline", "cat-file", "-e", &blob], &d)
            .status
            .success(),
        "AC1: a.txt must be missing"
    );

    // AC2/AC3: a non-terminal read fetches on demand and prints no progress.
    let fetched = run_libra_command(&["cat-file", "-p", &format!("{s1}:a.txt")], &d);
    assert_cli_success(&fetched, "AC2: on-demand rev:path fetch");
    assert_eq!(fetched.stdout, source_stdout, "AC2: stdout");
    assert!(
        !String::from_utf8_lossy(&fetched.stderr).contains("Receiving objects"),
        "AC3: auto progress on a non-terminal stays silent: {}",
        String::from_utf8_lossy(&fetched.stderr)
    );

    // AC4: the fetch persisted the blob.
    assert!(
        run_libra_command(&["--offline", "cat-file", "-e", &blob], &d)
            .status
            .success(),
        "AC4: the blob is local after the fetch"
    );

    // AC5: on a terminal, `auto` progress draws on stderr.
    let d2 = bare_clone("d2");
    let out_path = root.path().join("stdout-ac5");
    let (ok, terminal) = run_libra_in_pty_with_stdout_file(
        &[
            env!("CARGO_BIN_EXE_libra"),
            "cat-file",
            "-p",
            &format!("{s1}:a.txt"),
        ],
        &d2,
        &out_path,
    );
    assert!(ok, "AC5: the pty run succeeds: {terminal}");
    assert!(
        terminal.contains("Receiving objects"),
        "AC5: terminal progress: {terminal}"
    );

    // AC6: `--progress=none` keeps the terminal clean.
    let d3 = bare_clone("d3");
    let out_path = root.path().join("stdout-ac6");
    let (ok, terminal) = run_libra_in_pty_with_stdout_file(
        &[
            env!("CARGO_BIN_EXE_libra"),
            "--progress=none",
            "cat-file",
            "-p",
            &format!("{s1}:a.txt"),
        ],
        &d3,
        &out_path,
    );
    assert!(ok, "AC6: the pty run succeeds: {terminal}");
    assert!(
        !terminal.contains("Receiving objects"),
        "AC6: no progress: {terminal}"
    );

    // AC7/AC8: `--progress=text` draws on a redirected stderr, never on stdout.
    let d4 = bare_clone("d4");
    let forced = run_libra_command(
        &["--progress=text", "cat-file", "-p", &format!("{s1}:a.txt")],
        &d4,
    );
    assert_cli_success(&forced, "AC7: --progress=text fetch");
    assert!(
        String::from_utf8_lossy(&forced.stderr).contains("Receiving objects"),
        "AC7: stderr carries the progress: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert_eq!(forced.stdout, source_stdout, "AC8: stdout stays clean");
}

#[test]
fn test_clone_ref_storage_format() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let source_url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();
    let default_backend = format!(
        "{}\n",
        libra::storage::StorageBackendKind::compiled_default()
    );

    // Explicit `sqlite` and `redb` are accepted and default init/mirror report the active backend.
    let d = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--ref-storage-format=sqlite",
                &source_url,
                d.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "clone --ref-storage-format=sqlite",
    );
    let out = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &d);
    assert_cli_success(&out, "rev-parse --show-ref-storage-format on sqlite clone");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        default_backend,
        "default backend ref format"
    );

    // Mirror clone accepts `--ref-storage-format`.
    let m = root.path().join("m");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--mirror",
                "--ref-storage-format=sqlite",
                &source_url,
                m.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "mirror clone",
    );

    let i = root.path().join("i");
    std::fs::create_dir_all(&i).expect("mkdir i");
    assert_cli_success(&run_libra_command(&["init"], &i), "init");
    for repo in [&m, &i] {
        let out = run_libra_command(&["rev-parse", "--show-ref-storage-format"], repo);
        assert_cli_success(&out, "rev-parse default ref storage format");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            default_backend,
            "default backend format for {:?}",
            repo
        );
    }

    // CFP-13 AC1 (TC-0638): `--ref-storage-format=files` is accepted and reported by rev-parse.
    let files_dest = root.path().join("files-clone");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--ref-storage-format=files",
                &source_url,
                files_dest.to_str().expect("files dest"),
            ],
            root.path(),
        ),
        "clone --ref-storage-format=files",
    );
    let out = run_libra_command(&["rev-parse", "--show-ref-storage-format"], &files_dest);
    assert_cli_success(&out, "rev-parse on files clone");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "files\n");

    // CFP-13 AC1: `--ref-storage-format=reftable` is accepted during clone and persisted.
    let reftable_dest = root.path().join("reftable-clone");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--ref-storage-format=reftable",
                &source_url,
                reftable_dest.to_str().expect("reftable dest"),
            ],
            root.path(),
        ),
        "clone --ref-storage-format=reftable",
    );
    let stored_reftable = run_libra_command(
        &["config", "--get", "extensions.refstorage"],
        &reftable_dest,
    );
    assert_cli_success(&stored_reftable, "config get extensions.refstorage");
    assert_eq!(
        String::from_utf8_lossy(&stored_reftable.stdout).trim(),
        "reftable"
    );

    // CFP-13 AC2 (TC-0639): unknown format fails closed with Git diagnostic and leaves no dest dir.
    let bogus_dest = root.path().join("bogus-clone");
    let out = run_libra_command(
        &[
            "clone",
            "--ref-storage-format=garbage",
            &source_url,
            bogus_dest.to_str().expect("bogus dest"),
        ],
        root.path(),
    );
    assert!(!out.status.success(), "garbage must be refused");
    assert!(
        !bogus_dest.exists(),
        "failed clone --ref-storage-format=garbage must not leave destination directory"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("fatal: unknown ref storage format 'garbage'"),
        "expected Git diagnostic, got: {stderr}"
    );
    assert!(
        stderr.contains("LBR-CLI-002"),
        "expected LBR-CLI-002, got: {stderr}"
    );
}

#[test]
fn test_clone_single_branch_from_detached_head() {
    use crate::command::{assert_cli_success, run_libra_command};

    let source = tempdir().expect("source dir");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init source");
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    std::fs::write(sp.join("f.txt"), "one\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], sp), "stage f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], sp),
        "commit c1",
    );
    let detached_oid = {
        let out = run_libra_command(&["rev-parse", "HEAD"], sp);
        assert_cli_success(&out, "resolve c1");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // Advance `main` so the detached commit is not a branch tip.
    std::fs::write(sp.join("g.txt"), "two\n").expect("write g");
    assert_cli_success(&run_libra_command(&["add", "g.txt"], sp), "stage g");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], sp),
        "commit c2",
    );
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &detached_oid], sp),
        "detach the source HEAD",
    );
    let head_now = run_libra_command(&["rev-parse", "HEAD"], sp);
    assert_eq!(
        String::from_utf8_lossy(&head_now.stdout).trim(),
        detached_oid,
        "the fixture HEAD is detached at c1"
    );

    let source_url = format!("file://{}", sp.display());
    let root = tempdir().expect("dest root");
    let tracking_ref = "refs/remotes/origin/main";
    let has_tracking = |repo: &std::path::Path| {
        let out = run_libra_command(&["show-ref"], repo);
        String::from_utf8_lossy(&out.stdout).contains(tracking_ref)
    };

    // AC1/AC2: the clone reproduces the detached HEAD without inventing a ref.
    let d = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                &source_url,
                d.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "clone --single-branch from a detached source",
    );
    let status = run_libra_command(&["status", "--porcelain=v2", "--branch"], &d);
    let lines = String::from_utf8_lossy(&status.stdout);
    let mut first_two = lines.lines().take(2);
    assert_eq!(
        first_two.next(),
        Some(format!("# branch.oid {detached_oid}").as_str()),
        "AC1 oid"
    );
    assert_eq!(
        first_two.next(),
        Some("# branch.head (detached)"),
        "AC1 head"
    );
    assert!(!has_tracking(&d), "AC2: no refs/remotes/origin/main");
    let fetch_cfg = run_libra_command(&["config", "get", "--all", "remote.origin.fetch"], &d);
    assert!(
        String::from_utf8_lossy(&fetch_cfg.stdout).trim().is_empty(),
        "CFP-16 AC1: no remote.origin.fetch (and no _detached/*) should be written: {}",
        String::from_utf8_lossy(&fetch_cfg.stdout)
    );
    let origin_refs_before = run_libra_command(&["for-each-ref", "refs/remotes/origin"], &d);
    assert_cli_success(&origin_refs_before, "for-each-ref refs/remotes/origin");
    let non_head_before: Vec<&str> = std::str::from_utf8(&origin_refs_before.stdout)
        .unwrap_or("")
        .lines()
        .filter(|line| !line.ends_with("HEAD"))
        .collect();
    assert!(
        non_head_before.is_empty(),
        "CFP-16 AC1: refs/remotes/origin must be empty after clone: {non_head_before:?}"
    );

    // AC3 / CFP-16 AC2: a later fetch updates FETCH_HEAD and creates NO
    // `refs/remotes/origin/*` refs (neither main nor _detached/*).
    let fetch = run_libra_command(&["fetch"], &d);
    assert_cli_success(&fetch, "AC3: fetch succeeds");
    assert!(
        !has_tracking(&d),
        "AC3: fetch must not invent the tracking ref"
    );
    let origin_refs_after = run_libra_command(&["for-each-ref", "refs/remotes/origin"], &d);
    assert_cli_success(&origin_refs_after, "for-each-ref after fetch");
    let non_head_after: Vec<&str> = std::str::from_utf8(&origin_refs_after.stdout)
        .unwrap_or("")
        .lines()
        .filter(|line| !line.ends_with("HEAD"))
        .collect();
    assert!(
        non_head_after.is_empty(),
        "CFP-16 AC2: refs/remotes/origin must remain strictly empty after fetch: {non_head_after:?}"
    );
    let fetch_head = std::fs::read_to_string(d.join(".libra").join("FETCH_HEAD"))
        .expect("CFP-16 AC2: fetch writes FETCH_HEAD");
    assert!(
        fetch_head.contains(&detached_oid),
        "CFP-16 AC2: FETCH_HEAD must record remote HEAD {detached_oid}:\n{fetch_head}"
    );

    // AC4: the same query is positive when a branch is requested explicitly.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                "--branch",
                "main",
                &source_url,
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC4: explicit --branch main",
    );
    assert!(has_tracking(&d2), "AC4: the tracking ref exists");
}

#[test]
fn test_sparse_preflight_checkout_switch_reset_restore() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempdir().expect("repo");
    let rp = repo.path();
    assert_cli_success(&run_libra_command(&["init"], rp), "init");
    run_libra_command(&["config", "set", "user.name", "t"], rp);
    run_libra_command(&["config", "set", "user.email", "t@t"], rp);
    std::fs::write(rp.join("a.txt"), "one\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], rp), "stage a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s1", "--no-verify"], rp),
        "commit s1",
    );
    let s1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], rp);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    // `other` adds a file, `topic` rewrites a.txt away from both s1 and s2.
    assert_cli_success(
        &run_libra_command(&["branch", "other", &s1], rp),
        "create other",
    );
    assert_cli_success(&run_libra_command(&["switch", "other"], rp), "switch other");
    std::fs::write(rp.join("o.txt"), "other\n").expect("write o");
    assert_cli_success(&run_libra_command(&["add", "o.txt"], rp), "stage o");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "other", "--no-verify"], rp),
        "commit other",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], rp), "back to main");
    std::fs::write(rp.join("a.txt"), "two\n").expect("rewrite a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], rp), "stage s2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s2", "--no-verify"], rp),
        "commit s2",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic", &s1], rp),
        "create topic",
    );

    // The sparse checkout toggle is on from here on (CFP-17 AC1: checkout/switch/reset/restore
    // now honor active sparse-checkout rules instead of refusing with LBR-UNSUPPORTED-001).
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], rp),
        "enable sparse checkout",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckoutCone", "true"], rp),
        "enable cone mode",
    );
    std::fs::create_dir_all(rp.join(".libra/info")).expect("mkdir info");
    std::fs::write(rp.join(".libra/info/sparse-checkout"), "/*\n!/*/\n")
        .expect("write root-only sparse-checkout");
    std::fs::write(rp.join("a.txt"), "dirty\n").expect("dirty a");

    // Restore cleans dirty in-cone file.
    assert_cli_success(
        &run_libra_command(&["restore", "a.txt"], rp),
        "AC4: sparse restore a.txt succeeds",
    );
    assert_eq!(
        std::fs::read_to_string(rp.join("a.txt")).expect("read a.txt"),
        "two\n"
    );

    // Checkout and switch succeed in sparse checkout.
    assert_cli_success(
        &run_libra_command(&["checkout", "other"], rp),
        "AC1: sparse checkout other succeeds",
    );
    assert!(rp.join("o.txt").is_file(), "in-cone o.txt materialized");
    assert_cli_success(
        &run_libra_command(&["switch", "main"], rp),
        "AC2: sparse switch main succeeds",
    );
    assert!(!rp.join("o.txt").exists(), "o.txt removed on switch back");

    // Reset --hard succeeds in sparse checkout.
    assert_cli_success(
        &run_libra_command(&["reset", "--hard", "HEAD~1"], rp),
        "AC3: sparse reset --hard HEAD~1 succeeds",
    );
    assert_eq!(
        std::fs::read_to_string(rp.join("a.txt")).expect("read a.txt after reset"),
        "one\n"
    );
}

#[test]
fn test_sparse_preflight_merge_pull_rebase_cherry_pick_stash() {
    use crate::command::{assert_cli_success, run_libra_command};

    let repo = tempdir().expect("repo");
    let rp = repo.path();
    assert_cli_success(&run_libra_command(&["init"], rp), "init");
    run_libra_command(&["config", "set", "user.name", "t"], rp);
    run_libra_command(&["config", "set", "user.email", "t@t"], rp);
    std::fs::write(rp.join("a.txt"), "one\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], rp), "stage a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s1", "--no-verify"], rp),
        "commit s1",
    );
    let s1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], rp);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    assert_cli_success(
        &run_libra_command(&["branch", "other", &s1], rp),
        "create other",
    );
    assert_cli_success(
        &run_libra_command(&["branch", "topic", &s1], rp),
        "create topic",
    );
    assert_cli_success(&run_libra_command(&["switch", "topic"], rp), "switch topic");
    std::fs::write(rp.join("a.txt"), "topic\n").expect("rewrite a on topic");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], rp), "stage topic");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "topic", "--no-verify"], rp),
        "commit topic",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], rp), "back to main");
    std::fs::write(rp.join("a.txt"), "two\n").expect("rewrite a on main");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], rp), "stage s2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s2", "--no-verify"], rp),
        "commit s2",
    );

    assert_cli_success(
        &run_libra_command(&["config", "set", "core.sparseCheckout", "true"], rp),
        "enable sparse checkout",
    );

    // CFP-17: `merge` now supports general sparse merges (so conflicting `merge topic`
    // exits 1 with conflict markers rather than LBR-UNSUPPORTED-001); abort afterward.
    let merge_out = run_libra_command(&["merge", "topic"], rp);
    assert_eq!(
        merge_out.status.code(),
        Some(1),
        "AC1: conflicting sparse merge exits 1, stderr={}",
        String::from_utf8_lossy(&merge_out.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&merge_out.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC1: merge must no longer emit LBR-UNSUPPORTED-001"
    );
    assert_cli_success(&run_libra_command(&["merge", "--abort"], rp), "abort merge");

    for (label, argv) in [
        ("AC2", vec!["pull"]),
        ("AC3", vec!["rebase", "topic"]),
        ("AC4", vec!["cherry-pick", "topic"]),
        ("AC5", vec!["stash", "push"]),
    ] {
        if label == "AC5" {
            std::fs::write(rp.join("a.txt"), "dirty\n").expect("dirty a");
        }
        let out = run_libra_command(&argv, rp);
        assert!(!out.status.success(), "{label}: {argv:?} must be refused");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("LBR-UNSUPPORTED-001"),
            "{label}: {argv:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn test_clone_sparse_cone_materializes_top_level() {
    use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_stdin};

    let source = tempdir().expect("source");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init");
    run_libra_command(&["config", "set", "user.name", "t"], sp);
    run_libra_command(&["config", "set", "user.email", "t@t"], sp);
    std::fs::write(sp.join("a.txt"), "one\n").expect("write a");
    std::fs::create_dir_all(sp.join("sub")).expect("mkdir sub");
    std::fs::write(sp.join("sub/b.txt"), "bee\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "stage s1");
    let link_oid = run_libra_command_with_stdin(&["hash-object", "-w", "--stdin"], sp, "a.txt");
    assert_cli_success(&link_oid, "hash top-level symlink target");
    let link_oid = String::from_utf8_lossy(&link_oid.stdout).trim().to_string();
    let cacheinfo = format!("120000,{link_oid},link.txt");
    assert_cli_success(
        &run_libra_command(&["update-index", "--add", "--cacheinfo", &cacheinfo], sp),
        "stage top-level symlink entry",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s1", "--no-verify"], sp),
        "commit s1",
    );
    std::fs::write(sp.join("a.txt"), "two\n").expect("rewrite a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], sp), "stage s2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s2", "--no-verify"], sp),
        "commit s2",
    );
    let s2_a = {
        let out = run_libra_command(&["cat-file", "-p", "HEAD:a.txt"], sp);
        assert_cli_success(&out, "read S2:a.txt");
        out.stdout
    };

    let root = tempdir().expect("dest root");
    let d = root.path().join("d");
    let source_url = format!("file://{}", sp.display());
    assert_cli_success(
        &run_libra_command(
            &["clone", "--sparse", &source_url, d.to_str().expect("dest")],
            root.path(),
        ),
        "clone --sparse",
    );

    let get = |key: &str| {
        let out = run_libra_command(&["config", "get", key], &d);
        String::from_utf8_lossy(&out.stdout).to_string()
    };
    assert_eq!(get("core.sparseCheckout"), "true\n", "AC1");
    assert_eq!(get("core.sparseCheckoutCone"), "true\n", "AC2");

    assert_eq!(
        std::fs::read(d.join("a.txt")).expect("read a.txt"),
        s2_a,
        "AC3: the top-level file matches HEAD"
    );
    let link = d.join("link.txt");
    let link_meta =
        fs::symlink_metadata(&link).expect("top-level symlink entry must be materialized");
    #[cfg(windows)]
    {
        assert!(
            link_meta.is_file(),
            "core.symlinks=false writes a regular file"
        );
        assert!(!link_meta.file_type().is_symlink());
        assert_eq!(fs::read(&link).expect("read materialized link"), b"a.txt");
    }
    #[cfg(unix)]
    {
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(
            fs::read_link(&link).expect("read link target"),
            Path::new("a.txt")
        );
    }
    assert!(
        !d.join("sub").exists(),
        "AC4: the nested directory stays out"
    );

    let listed = run_libra_command(&["ls-files", "-t"], &d);
    assert_cli_success(&listed, "AC5: ls-files");
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        "H a.txt\nH link.txt\nS sub/b.txt\n",
        "AC5"
    );

    let status = run_libra_command(&["status", "--porcelain"], &d);
    assert_cli_success(&status, "AC6: status --porcelain");
    assert!(
        status.stdout.is_empty(),
        "AC6: sparse clone with top-level link entry must have clean status: {}",
        String::from_utf8_lossy(&status.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&status.stderr)
            .contains("core.sparseCheckout=true is not supported"),
        "AC6: no sparse warning: {}",
        String::from_utf8_lossy(&status.stderr)
    );

    let help = run_libra_command(&["clone", "--help"], sp);
    assert_cli_success(&help, "AC7: help");
    assert!(
        !String::from_utf8_lossy(&help.stdout).contains("declined D10"),
        "AC7: the help no longer claims --sparse is declined"
    );
}

#[test]
fn test_clone_sparse_partial_merge_lazy_fetch() {
    use crate::command::{assert_cli_success, run_libra_command};

    // Fixture M (Git t/t6421-merge-partial-clone.sh#2 shape): O carries three
    // files under dir/, A renames dir/ to folder/ (contents unchanged), B-dir
    // adds three files under dir/subdir/.
    let source = tempdir().expect("source");
    let mp = source.path();
    assert_cli_success(&run_libra_command(&["init"], mp), "init M");
    run_libra_command(&["config", "set", "user.name", "t"], mp);
    run_libra_command(&["config", "set", "user.email", "t@t"], mp);
    std::fs::create_dir_all(mp.join("dir/subdir")).expect("mkdir dir/subdir");
    std::fs::write(mp.join("dir/Makefile_TOP_O"), "TOP_O\n").expect("write TOP_O");
    std::fs::write(mp.join("dir/subdir/Makefile_SUB_O"), "SUB_O\n").expect("write SUB_O");
    std::fs::write(mp.join("dir/e_O"), "e_O\n").expect("write e_O");
    assert_cli_success(&run_libra_command(&["add", "-A"], mp), "stage O");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "O", "--no-verify"], mp),
        "commit O",
    );
    assert_cli_success(&run_libra_command(&["branch", "A"], mp), "create A");
    assert_cli_success(&run_libra_command(&["branch", "B-dir"], mp), "create B-dir");
    assert_cli_success(&run_libra_command(&["switch", "A"], mp), "switch A");
    std::fs::rename(mp.join("dir"), mp.join("folder")).expect("rename dir to folder");
    assert_cli_success(&run_libra_command(&["add", "-A"], mp), "stage the rename");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], mp),
        "commit A",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], mp), "back to main");
    assert_cli_success(&run_libra_command(&["switch", "B-dir"], mp), "switch B-dir");
    for name in ["newfile.java", "newfile.scala", "newfile.groovy"] {
        std::fs::write(mp.join("dir/subdir").join(name), format!("{name}\n")).expect("write new");
    }
    assert_cli_success(&run_libra_command(&["add", "-A"], mp), "stage B-dir");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B-dir", "--no-verify"], mp),
        "commit B-dir",
    );

    let rev_parse = |repo: &std::path::Path, spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], repo);
        assert_cli_success(&out, "rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let expected_new = [
        "dir/Makefile_TOP_O",
        "dir/e_O",
        "dir/subdir/Makefile_SUB_O",
        "dir/subdir/newfile.java",
        "dir/subdir/newfile.scala",
        "dir/subdir/newfile.groovy",
    ]
    .into_iter()
    .map(|path| rev_parse(mp, &format!("B-dir:{path}")))
    .collect::<std::collections::BTreeSet<_>>();

    let root = tempdir().expect("dest root");
    let source_url = format!("file://{}", mp.display());
    // A's tree as (path, mark) pairs for the cone check.
    let a_files = {
        let out = run_libra_command(&["ls-tree", "-r", "A", "--name-only"], mp);
        assert_cli_success(&out, "list A's tree");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|path| {
                let mark = if path.contains('/') { "S" } else { "H" };
                format!("{mark} {path}")
            })
            .collect::<Vec<_>>()
    };

    let d = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--sparse",
                "--filter=blob:none",
                "--branch",
                "A",
                &source_url,
                d.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC1: sparse partial clone",
    );
    // AC7: the combined clone is in cone mode.
    for key in ["core.sparseCheckout", "core.sparseCheckoutCone"] {
        let out = run_libra_command(&["config", "get", key], &d);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "true\n", "AC7: {key}");
    }
    // AC8: only the root files are inside the cone.
    let listed = run_libra_command(&["ls-files", "-t"], &d);
    assert_cli_success(&listed, "AC8: ls-files");
    let mut marks = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .map(str::to_string)
        .collect::<Vec<_>>();
    marks.sort();
    let mut expected_marks = a_files.clone();
    expected_marks.sort();
    assert_eq!(marks, expected_marks, "AC8: cone membership");

    let present = |repo: &std::path::Path, oid: &str| {
        run_libra_command(&["--offline", "cat-file", "-e", oid], repo)
            .status
            .success()
    };
    let listing = run_libra_command(&["rev-list", "--objects", "--all"], mp);
    assert_cli_success(&listing, "list M's objects");
    let all_oids = String::from_utf8_lossy(&listing.stdout)
        .lines()
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .filter(|oid| oid.len() >= 8)
        .collect::<Vec<_>>();
    let before = all_oids
        .iter()
        .map(|oid| (oid.clone(), present(&d, oid)))
        .collect::<std::collections::BTreeMap<_, _>>();

    run_libra_command(&["config", "set", "user.name", "t"], &d);
    run_libra_command(&["config", "set", "user.email", "t@t"], &d);
    assert_cli_success(
        &run_libra_command(&["config", "set", "merge.directoryRenames", "true"], &d),
        "enable directory renames",
    );
    // The merge commit must not need the vault key in the test sandbox.
    let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &d);
    let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &d);
    let merge = crate::command::run_libra_command_with_env(
        &["merge", "origin/B-dir"],
        &d,
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_TRACE_LAZY_FETCH", "1")],
    );
    assert_cli_success(&merge, "AC1: the rename merge succeeds");
    let lazy_lines = String::from_utf8_lossy(&merge.stderr)
        .lines()
        .filter(|line| line.starts_with("libra-test: lazy-fetch"))
        .map(str::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        lazy_lines,
        vec!["libra-test: lazy-fetch want=6".to_string()],
        "AC1: one batch of six objects: {}",
        String::from_utf8_lossy(&merge.stderr)
    );

    // AC2: exactly the six blobs the merge needed appeared.
    let newly_present = all_oids
        .iter()
        .filter(|oid| !before[*oid] && present(&d, oid))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(newly_present, expected_new, "AC2: the newly fetched blobs");

    // AC3: the rename landed the new files under folder/subdir/.
    let staged = run_libra_command(&["ls-files", "-s"], &d);
    assert_cli_success(&staged, "AC3: ls-files -s");
    let mut got = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&staged.stdout).lines() {
        let mut parts = line.split_whitespace();
        let _mode = parts.next();
        let oid = parts.next().unwrap_or_default().to_string();
        let _stage = parts.next();
        let path = parts.next().unwrap_or_default().to_string();
        if path.starts_with("folder/subdir/newfile.") {
            got.insert((path, oid));
        }
    }
    let want = ["java", "scala", "groovy"]
        .into_iter()
        .map(|ext| {
            (
                format!("folder/subdir/newfile.{ext}"),
                rev_parse(mp, &format!("B-dir:dir/subdir/newfile.{ext}")),
            )
        })
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(got, want, "AC3: the renamed additions");

    // AC4/AC5: the same merge in a non-sparse partial clone.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--filter=blob:none",
                "--branch",
                "A",
                &source_url,
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC4: non-sparse partial clone",
    );
    run_libra_command(&["config", "set", "user.name", "t"], &d2);
    run_libra_command(&["config", "set", "user.email", "t@t"], &d2);
    run_libra_command(&["config", "set", "merge.directoryRenames", "true"], &d2);
    let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &d2);
    let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &d2);
    let merge = crate::command::run_libra_command_with_env(
        &["merge", "origin/B-dir"],
        &d2,
        &[("LIBRA_TEST", "1"), ("LIBRA_TEST_TRACE_LAZY_FETCH", "1")],
    );
    assert_cli_success(&merge, "AC4: the non-sparse merge succeeds");
    assert!(
        String::from_utf8_lossy(&merge.stderr)
            .lines()
            .any(|line| line.starts_with("libra-test: lazy-fetch")),
        "AC4: missing objects were fetched on demand"
    );
    let staged = run_libra_command(&["ls-files", "-s"], &d2);
    assert_cli_success(&staged, "AC5: ls-files -s");
    let mut got2 = std::collections::BTreeSet::new();
    for line in String::from_utf8_lossy(&staged.stdout).lines() {
        let mut parts = line.split_whitespace();
        let _mode = parts.next();
        let oid = parts.next().unwrap_or_default().to_string();
        let _stage = parts.next();
        let path = parts.next().unwrap_or_default().to_string();
        if path.starts_with("folder/subdir/newfile.") {
            got2.insert((path, oid));
        }
    }
    assert_eq!(got2, want, "AC5: the renamed additions");

    // AC6 (fixture N, updated for CFP-17): content-modifying, deleting and
    // conflicting merges are now supported in a sparse partial clone, keeping
    // out-of-cone files `skip-worktree` and materializing conflicts properly.
    let n_source = tempdir().expect("source N");
    let np = n_source.path();
    assert_cli_success(&run_libra_command(&["init"], np), "init N");
    run_libra_command(&["config", "set", "user.name", "t"], np);
    run_libra_command(&["config", "set", "user.email", "t@t"], np);
    std::fs::write(np.join("a.txt"), "one\n").expect("write a");
    std::fs::create_dir_all(np.join("sub")).expect("mkdir sub");
    std::fs::write(np.join("sub/b.txt"), "b\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "-A"], np), "stage S1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s1", "--no-verify"], np),
        "commit s1",
    );
    let s1 = {
        let out = run_libra_command(&["rev-parse", "HEAD"], np);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    for branch in ["t-mod", "t-del", "t-conf"] {
        assert_cli_success(
            &run_libra_command(&["branch", branch, &s1], np),
            "create branch",
        );
    }
    assert_cli_success(&run_libra_command(&["switch", "t-mod"], np), "switch t-mod");
    std::fs::write(np.join("sub/b.txt"), "b2\n").expect("modify b");
    assert_cli_success(&run_libra_command(&["add", "-A"], np), "stage t-mod");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t-mod", "--no-verify"], np),
        "commit t-mod",
    );
    assert_cli_success(&run_libra_command(&["switch", "t-del"], np), "switch t-del");
    std::fs::remove_file(np.join("sub/b.txt")).expect("delete b");
    assert_cli_success(&run_libra_command(&["add", "-A"], np), "stage t-del");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t-del", "--no-verify"], np),
        "commit t-del",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "t-conf"], np),
        "switch t-conf",
    );
    std::fs::write(np.join("a.txt"), "three\n").expect("modify a");
    assert_cli_success(&run_libra_command(&["add", "-A"], np), "stage t-conf");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t-conf", "--no-verify"], np),
        "commit t-conf",
    );
    assert_cli_success(&run_libra_command(&["switch", "main"], np), "back to main");
    std::fs::write(np.join("a.txt"), "two\n").expect("modify a on main");
    assert_cli_success(&run_libra_command(&["add", "-A"], np), "stage S2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "s2", "--no-verify"], np),
        "commit s2",
    );

    let clone_n = |name: &str| {
        let dir = root.path().join(name);
        assert_cli_success(
            &run_libra_command(
                &[
                    "clone",
                    "--sparse",
                    "--filter=blob:none",
                    &format!("file://{}", np.display()),
                    dir.to_str().expect("dest"),
                ],
                root.path(),
            ),
            "AC6: sparse partial clone of N",
        );
        run_libra_command(&["config", "set", "user.name", "t"], &dir);
        run_libra_command(&["config", "set", "user.email", "t@t"], &dir);
        let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &dir);
        let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &dir);
        dir
    };

    // Out-of-cone modification merges cleanly without materializing `sub/b.txt`.
    let n_mod = clone_n("n-mod");
    assert_cli_success(
        &run_libra_command(&["merge", "origin/t-mod"], &n_mod),
        "AC6: sparse merge origin/t-mod succeeds",
    );
    assert!(!n_mod.join("sub").exists());
    assert!(super::skip_worktree_set(&n_mod, "sub/b.txt"));

    // Out-of-cone deletion merges cleanly and drops `sub/b.txt` from index.
    let n_del = clone_n("n-del");
    assert_cli_success(
        &run_libra_command(&["merge", "origin/t-del"], &n_del),
        "AC6: sparse merge origin/t-del succeeds",
    );
    let ls_del =
        String::from_utf8_lossy(&run_libra_command(&["ls-files"], &n_del).stdout).to_string();
    assert!(!ls_del.contains("sub/b.txt"));

    // Conflicting merge emits exit 1 with markers (not LBR-UNSUPPORTED-001) and aborts cleanly.
    let n_conf = clone_n("n-conf");
    let conf_out = run_libra_command(&["merge", "origin/t-conf"], &n_conf);
    assert_eq!(conf_out.status.code(), Some(1), "AC6: conflict exits 1");
    assert!(
        !String::from_utf8_lossy(&conf_out.stderr).contains("LBR-UNSUPPORTED-001"),
        "AC6: conflict must not emit LBR-UNSUPPORTED-001"
    );
    assert_cli_success(
        &run_libra_command(&["merge", "--abort"], &n_conf),
        "AC6: merge --abort in sparse partial clone succeeds",
    );
}

#[test]
fn test_clone_persists_remote_fetch_refspec() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    assert_cli_success(&run_libra_command(&["tag", "v1"], src.path()), "tag v1");
    let source_url = format!("file://{}", src.path().display());
    let root = tempdir().unwrap();

    // AC1: a plain clone records the standard wildcard refspec.
    let d = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &["clone", &source_url, d.to_str().expect("dest")],
            root.path(),
        ),
        "AC1: default clone",
    );
    let out = run_libra_command(&["config", "get", "--all", "remote.origin.fetch"], &d);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "+refs/heads/*:refs/remotes/origin/*\n",
        "AC1"
    );

    // AC2: the refspec follows the effective remote name.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-o",
                "upstream",
                "--branch",
                "main",
                &source_url,
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC2: -o upstream clone",
    );
    let out = run_libra_command(&["config", "get", "--all", "remote.upstream.fetch"], &d2);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "+refs/heads/*:refs/remotes/upstream/*\n",
        "AC2"
    );

    // AC3: `--revision` writes no fetch refspec at all.
    let d3 = root.path().join("d3");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                "--revision=refs/tags/v1",
                &source_url,
                d3.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "AC3: --revision clone",
    );
    let out = run_libra_command(&["config", "get", "--all", "remote.origin.fetch"], &d3);
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "AC3: no fetch refspec: {}",
        String::from_utf8_lossy(&out.stdout)
    );

    // AC4: appending keeps the recorded default on the first line.
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--add",
                "remote.origin.fetch",
                "+refs/tags/*:refs/tags/*",
            ],
            &d,
        ),
        "AC4: append a refspec",
    );
    let out = run_libra_command(&["config", "get", "--all", "remote.origin.fetch"], &d);
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "+refs/heads/*:refs/remotes/origin/*\n+refs/tags/*:refs/tags/*\n",
        "AC4"
    );
}

#[test]
fn test_clone_reject_shallow_local_git_source() {
    use super::{create_linear_git_repo, git_success, run_libra_command};

    let (linear, _) = create_linear_git_repo(2);
    let dest_root = tempdir().expect("r5 dest");
    let gshallow = dest_root.path().join("gshallow");
    git_success(
        dest_root.path(),
        &[
            "clone",
            "--depth",
            "1",
            &format!("file://{}", linear.path().display()),
            gshallow.to_str().unwrap(),
        ],
    );
    fs::write(gshallow.join(".git").join("shallow"), "not-an-oid\n").expect("corrupt shallow");

    let r5 = dest_root.path().join("r5");
    let out = run_libra_command(
        &[
            "clone",
            &format!("file://{}", gshallow.display()),
            r5.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert!(!out.status.success(), "R5 corrupt source shallow");
    assert_eq!(out.status.code(), Some(128));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("LBR-REPO-002"),
        "R5 must be a repository error: {err}"
    );
    assert!(!r5.join(".libra").exists(), "R5 must not leave a target");
}

/// M-BUNDLE U1–U8: clone from a Libra-created Git v2 bundle.
#[test]
fn test_clone_from_bundle_matrix() {
    use super::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    assert_cli_success(
        &run_libra_command(&["branch", "dev"], src.path()),
        "branch dev",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], src.path()), "tag v1");
    let parent = tempfile::tempdir().unwrap();

    let b1 = parent.path().join("b1.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", b1.to_str().unwrap(), "--all"],
            src.path(),
        ),
        "U1 create --all",
    );
    let u1 = run_libra_command(&["clone", b1.to_str().unwrap()], parent.path());
    assert_cli_success(&u1, "U1 clone b1.bundle");
    let u1_dest = parent.path().join("b1");
    assert!(u1_dest.join(".libra").exists(), "U1 dest drops .bundle");
    assert!(u1_dest.join("tracked.txt").exists(), "U1 checks out HEAD");

    let nested = parent.path().join("dir");
    fs::create_dir_all(&nested).unwrap();
    let b3 = nested.join("b3.bundle");
    fs::copy(&b1, &b3).unwrap();
    let u1b = run_libra_command(
        &["clone", nested.join("b3").to_str().unwrap()],
        parent.path(),
    );
    assert_cli_success(&u1b, "U1 clone dir/b3");
    assert!(parent.path().join("b3").join(".libra").exists());

    let missing = parent.path().join("b4.bundle");
    let u2 = run_libra_command(&["clone", missing.to_str().unwrap()], parent.path());
    assert!(!u2.status.success(), "U2 missing bundle");
    let u2_err = format!(
        "{}{}",
        String::from_utf8_lossy(&u2.stdout),
        String::from_utf8_lossy(&u2.stderr)
    );
    assert!(
        u2_err.contains("does not exist"),
        "U2 must say repository does not exist: {u2_err}"
    );

    let main_only = parent.path().join("main-only.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", main_only.to_str().unwrap(), "main"],
            src.path(),
        ),
        "U3 create main",
    );
    let u3_dest = parent.path().join("u3");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                main_only.to_str().unwrap(),
                u3_dest.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "U3 clone without HEAD",
    );
    assert!(u3_dest.join("tracked.txt").exists(), "U3 checks out main");

    let dev_only = parent.path().join("dev-only.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", dev_only.to_str().unwrap(), "dev"],
            src.path(),
        ),
        "U4 create dev",
    );
    let u4_dest = parent.path().join("u4");
    let u4 = run_libra_command(
        &[
            "clone",
            dev_only.to_str().unwrap(),
            u4_dest.to_str().unwrap(),
        ],
        parent.path(),
    );
    assert_cli_success(&u4, "U4 clone without default branch");
    assert!(
        !u4_dest.join("tracked.txt").exists(),
        "U4 must not check out a local branch"
    );

    let bare_dest = parent.path().join("bare-from-bundle");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                b1.to_str().unwrap(),
                bare_dest.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "U5 clone --bare",
    );
    assert!(
        super::repo_storage_db_path(&bare_dest).exists(),
        "U5 bare dest"
    );
    assert!(
        !bare_dest.join("tracked.txt").exists(),
        "U5 bare has no worktree"
    );

    let depth_dest = parent.path().join("depth-from-bundle");
    let depth = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            b1.to_str().unwrap(),
            depth_dest.to_str().unwrap(),
        ],
        parent.path(),
    );
    assert_cli_success(&depth, "U5 clone --depth 1");
    let depth_text = format!(
        "{}{}",
        String::from_utf8_lossy(&depth.stdout),
        String::from_utf8_lossy(&depth.stderr)
    );
    assert!(
        depth_text.contains("--depth is ignored in local clones"),
        "U5 must warn that --depth is ignored: {depth_text}"
    );
    assert!(depth_dest.join("tracked.txt").exists());

    let incremental = parent.path().join("incremental.bundle");
    let bytes = fs::read(&main_only).unwrap();
    let header_end = bytes.windows(2).position(|w| w == b"\n\n").unwrap();
    let mut inc = Vec::from(&bytes[..header_end + 1]);
    inc.extend_from_slice(b"-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa missing\n");
    inc.extend_from_slice(&bytes[header_end + 1..]);
    fs::write(&incremental, inc).unwrap();
    let u6_dest = parent.path().join("u6");
    let u6 = run_libra_command(
        &[
            "clone",
            incremental.to_str().unwrap(),
            u6_dest.to_str().unwrap(),
        ],
        parent.path(),
    );
    assert!(!u6.status.success(), "U6 missing prerequisite");
    assert!(
        !u6_dest.join(".libra").exists(),
        "U6 must not leave a target"
    );

    let corrupt = parent.path().join("corrupt.bundle");
    fs::write(&corrupt, b"this is not a bundle\n").unwrap();
    let u7_dest = parent.path().join("u7");
    let u7 = run_libra_command(
        &[
            "clone",
            corrupt.to_str().unwrap(),
            u7_dest.to_str().unwrap(),
        ],
        parent.path(),
    );
    assert!(!u7.status.success(), "U7 corrupt bundle");
    assert!(
        !u7_dest.join(".libra").exists(),
        "U7 must not leave a target"
    );

    let url = run_libra_command(&["config", "get", "remote.origin.url"], &u1_dest);
    assert_cli_success(&url, "U8 remote.origin.url");
    let origin = String::from_utf8_lossy(&url.stdout);
    assert!(
        origin.contains("b1.bundle"),
        "U8 url must be the bundle path: {origin}"
    );
    let status = run_libra_command(&["status", "--short", "--branch"], &u1_dest);
    assert_cli_success(&status, "U8 status");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        status_text.contains("origin/"),
        "U8 status should show origin tracking: {status_text}"
    );
}

fn committed_named_repo(parent: &std::path::Path, name: &str) -> std::path::PathBuf {
    use super::{
        assert_cli_success, configure_identity_via_cli, init_repo_via_cli, run_libra_command,
    };

    let src = parent.join(name);
    fs::create_dir_all(&src).expect("named source");
    init_repo_via_cli(&src);
    configure_identity_via_cli(&src);
    fs::write(src.join("tracked.txt"), "tracked\n").expect("tracked");
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &src),
        "add named repo",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &src),
        "commit named repo",
    );
    src
}

/// M-BARE A1–A5: default dest names and bare layout (issues/474 CL-11, ADR-CL-06).
#[test]
fn test_clone_bare_and_mirror_default_names_and_layout() {
    use super::{assert_cli_success, run_libra_command};

    let parent = tempfile::tempdir().unwrap();
    let src = committed_named_repo(parent.path(), "gdeep");

    assert_cli_success(
        &run_libra_command(&["clone", "--bare", src.to_str().unwrap()], parent.path()),
        "A1 clone --bare gdeep",
    );
    let a1 = parent.path().join("gdeep.git");
    assert!(
        super::repo_storage_db_path(&a1).exists(),
        "A1 dest is gdeep.git"
    );
    assert!(!super::repo_storage_db_path(&parent.path().join("gdeep")).exists());

    let src2 = committed_named_repo(parent.path(), "mirror-src");
    assert_cli_success(
        &run_libra_command(
            &["clone", "--mirror", src2.to_str().unwrap()],
            parent.path(),
        ),
        "A2 clone --mirror mirror-src",
    );
    assert!(
        super::repo_storage_db_path(&parent.path().join("mirror-src.git")).exists(),
        "A2 dest is mirror-src.git"
    );

    let nested = parent.path().join("long/path/to/bare/dst");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                src.to_str().unwrap(),
                nested.to_str().unwrap(),
            ],
            parent.path(),
        ),
        "A3 intermediate dirs",
    );
    assert!(
        super::repo_storage_db_path(&nested).exists(),
        "A3 created intermediates"
    );

    assert!(
        !a1.join("index").exists() && !a1.join(".libra").exists(),
        "A4 bare has no worktree index"
    );
    assert!(
        !a1.join("tracked.txt").exists(),
        "A4 bare has no worktree files"
    );
    let status = run_libra_command(&["status"], &a1);
    assert!(!status.status.success(), "A4 status needs a work tree");
    let status_text = format!(
        "{}{}",
        String::from_utf8_lossy(&status.stdout),
        String::from_utf8_lossy(&status.stderr)
    );
    assert!(
        status_text.contains("work tree"),
        "A4 status should require a work tree: {status_text}"
    );

    let bundle = parent.path().join("b1.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
            &src,
        ),
        "A5 create bundle",
    );
    assert_cli_success(
        &run_libra_command(
            &["clone", "--bare", bundle.to_str().unwrap()],
            parent.path(),
        ),
        "A5 clone --bare bundle",
    );
    assert!(
        super::repo_storage_db_path(&parent.path().join("b1.git")).exists(),
        "A5 bare bundle dest is b1.git"
    );
    assert_cli_success(
        &run_libra_command(&["clone", bundle.to_str().unwrap()], parent.path()),
        "A5 clone bundle",
    );
    assert!(
        parent.path().join("b1").join(".libra").exists(),
        "A5 ordinary bundle dest drops .bundle"
    );
}

/// M-TEST T1: local deterministic `clone --depth N file://` integrity matrix.
#[test]
fn test_clone_depth_integrity_local_matrix() {
    use super::{assert_cli_success, create_linear_git_repo, run_libra_command};

    let (src, _oids) = create_linear_git_repo(4);
    let url = format!("file://{}", src.path().display());
    let dest_root = tempdir().expect("t1 dest root");

    for (depth, expect_count, expect_shallow) in [
        ("1", "1", true),
        ("2", "2", true),
        ("4", "4", true),
        ("10", "4", false),
    ] {
        let dest = dest_root.path().join(format!("d{depth}"));
        let out = run_libra_command(
            &[
                "clone",
                "--depth",
                depth,
                "--single-branch",
                "--no-tags",
                &url,
                dest.to_str().unwrap(),
            ],
            dest_root.path(),
        );
        assert_cli_success(&out, &format!("T1 clone --depth {depth}"));
        assert_depth_clone_integrity(&dest, expect_count, expect_shallow);
    }
}

/// M-TEST T2 / t5601:638-643 — shallow clone locally, then clone the shallow
/// result and compare shallow files; destination must fsck clean.
///
/// Upstream uses two `git clone` steps. Libra consumes the Git-produced shallow
/// source on the second step (CL-07); the first step stays on Git so the
/// intermediate matches `ssrrcc/.git/shallow`.
#[test]
fn test_t5601_shallow_clone_locally() {
    use super::{
        assert_cli_success, create_linear_git_repo, git_success, read_shallow_oids,
        run_libra_command,
    };

    let (src, oids) = create_linear_git_repo(3);
    let tip = &oids[2];
    let dest_root = tempdir().expect("t5601 dest");
    let ssrrcc = dest_root.path().join("ssrrcc");
    git_success(
        dest_root.path(),
        &[
            "clone",
            "--depth=1",
            "--no-local",
            src.path().to_str().unwrap(),
            ssrrcc.to_str().unwrap(),
        ],
    );
    let git_shallow = ssrrcc.join(".git").join("shallow");
    assert!(git_shallow.is_file(), "git must write .git/shallow");
    let git_oids: Vec<String> = fs::read_to_string(&git_shallow)
        .expect("read git shallow")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect();
    assert_eq!(git_oids, vec![tip.clone()], "git shallow tip");

    let ddsstt = dest_root.path().join("ddsstt");
    let out = run_libra_command(
        &["clone", ssrrcc.to_str().unwrap(), ddsstt.to_str().unwrap()],
        dest_root.path(),
    );
    assert_cli_success(&out, "t5601 clone from shallow");
    assert_eq!(
        read_shallow_oids(&ddsstt),
        git_oids,
        "shallow files must match"
    );
    assert_cli_success(&run_libra_command(&["fsck"], &ddsstt), "t5601 fsck");
}

/// M-TEST T3 / t5500:142-186 — depth 1 / depth 2 counts and fsck.
#[test]
fn test_t5500_clone_shallow_depth() {
    use super::{assert_cli_success, create_linear_git_repo, run_libra_command};

    let (src, _) = create_linear_git_repo(5);
    let url = format!("file://{}", src.path().display());
    let dest_root = tempdir().expect("t5500 dest");

    let shallow0 = dest_root.path().join("shallow0");
    let out = run_libra_command(
        &[
            "clone",
            "--no-single-branch",
            "--depth",
            "1",
            &url,
            shallow0.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "t5500 depth 1");
    assert_depth_clone_integrity(&shallow0, "1", true);

    let shallow = dest_root.path().join("shallow");
    let out = run_libra_command(
        &[
            "clone",
            "--no-single-branch",
            "--depth",
            "2",
            &url,
            shallow.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "t5500 depth 2");
    assert_depth_clone_integrity(&shallow, "2", true);
}

/// M-TEST T4 / t5537:28-44 — clone from a depth-2 shallow clone keeps history
/// and fscks clean.
#[test]
fn test_t5537_clone_from_shallow_clone() {
    use super::{assert_cli_success, create_linear_git_repo, git_success, run_libra_command};

    let (src, _) = create_linear_git_repo(4);
    let dest_root = tempdir().expect("t5537 dest");
    // Match upstream: Git produces the first shallow clone (--no-local --depth=2).
    let shallow = dest_root.path().join("shallow");
    git_success(
        dest_root.path(),
        &[
            "clone",
            "--no-local",
            "--depth=2",
            &format!("file://{}", src.path().display()),
            shallow.to_str().unwrap(),
        ],
    );
    let log = git_success_log_subjects(&shallow);
    assert_eq!(log, ["c4", "c3"], "upstream shallow log subjects: {log:?}");

    let shallow2 = dest_root.path().join("shallow2");
    let out = run_libra_command(
        &[
            "clone",
            "--no-local",
            shallow.to_str().unwrap(),
            shallow2.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "t5537 clone from shallow");
    assert_cli_success(&run_libra_command(&["fsck"], &shallow2), "t5537 fsck");
    let log2 = run_libra_command(&["log", "--format=%s"], &shallow2);
    assert_cli_success(&log2, "t5537 log");
    let log2_text = String::from_utf8_lossy(&log2.stdout);
    let subjects: Vec<&str> = log2_text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(subjects, ["c4", "c3"], "t5537 log subjects: {subjects:?}");
}

fn git_success_log_subjects(repo: &std::path::Path) -> Vec<String> {
    use super::git_output;
    let out = git_output(repo, &["log", "--format=%s"]);
    assert!(
        out.status.success(),
        "git log failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// M-TEST T6 / P1b: one-commit + tag source depth clone must not report
/// `upstream is gone` on `status --short --branch`.
#[test]
fn test_clone_depth_status_not_gone_with_tag() {
    use super::{assert_cli_success, git_success, run_libra_command};

    let src = tempdir().expect("p1b source");
    git_success(src.path(), &["init", "-b", "main"]);
    git_success(src.path(), &["config", "user.name", "P1b"]);
    git_success(src.path(), &["config", "user.email", "p1b@test"]);
    git_success(src.path(), &["config", "commit.gpgsign", "false"]);
    git_success(src.path(), &["config", "tag.gpgsign", "false"]);
    fs::write(src.path().join("only.txt"), "one\n").expect("write");
    git_success(src.path(), &["add", "only.txt"]);
    git_success(src.path(), &["commit", "-m", "only"]);
    git_success(src.path(), &["tag", "-a", "v0", "-m", "v0"]);

    let dest_root = tempdir().expect("p1b dest root");
    let dest = dest_root.path().join("clone");
    let out = run_libra_command(
        &[
            "clone",
            "--depth",
            "1",
            &format!("file://{}", src.path().display()),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "P1b clone --depth 1");
    assert_depth_clone_integrity(&dest, "1", true);

    let status = run_libra_command(&["status", "--short", "--branch"], &dest);
    assert_cli_success(&status, "P1b status");
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(
        text.lines().any(|l| l == "## main...origin/main"),
        "P1b must report healthy upstream: {text}"
    );
    assert!(
        !text.contains("[gone]") && !text.contains("upstream is gone"),
        "P1b must not report gone: {text}"
    );
}

#[test]
#[serial(cwd)]
fn blake3_clone_round_trip() {
    use crate::command::{
        assert_cli_success, create_committed_repo_with_format, run_libra_command,
    };

    let source = create_committed_repo_with_format("blake3");
    let dest_root = tempdir().expect("clone dest root");
    let dest = dest_root.path().join("blake3-clone");
    let out = run_libra_command(
        &[
            "clone",
            source.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "blake3 clone round-trip");
    let format = run_libra_command(&["config", "--get", "core.objectformat"], &dest);
    assert_cli_success(&format, "read cloned objectformat");
    assert_eq!(
        String::from_utf8_lossy(&format.stdout).trim(),
        "blake3",
        "clone must init from discovery blake3 kind"
    );
    let log = run_libra_command(&["log", "--oneline", "-1"], &dest);
    assert_cli_success(&log, "blake3 clone log");
}

#[test]
#[serial(cwd)]
fn clone_sha256_libra_local_remote_succeeds() {
    use crate::command::{
        assert_cli_success, create_committed_repo_with_format, run_libra_command,
    };

    let source = create_committed_repo_with_format("sha256");
    let dest_root = tempdir().expect("sha256 clone dest root");
    let dest = dest_root.path().join("sha256-clone");
    let out = run_libra_command(
        &[
            "clone",
            source.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_cli_success(&out, "sha256 Libra local clone positive control");
    let format = run_libra_command(&["config", "--get", "core.objectformat"], &dest);
    assert_cli_success(&format, "read sha256 objectformat");
    assert_eq!(String::from_utf8_lossy(&format.stdout).trim(), "sha256");
}

/// B3-12: rewrite a local Git repo's config to advertise `objectformat`.
fn force_git_source_objectformat(repo: &std::path::Path, value: &str) {
    let git_config = repo.join(".git").join("config");
    let mut text = fs::read_to_string(&git_config).expect("read git config");
    if text.contains("repositoryformatversion = 0") {
        text = text.replace("repositoryformatversion = 0", "repositoryformatversion = 1");
    } else if !text.contains("repositoryformatversion = 1") {
        text.push_str("\n[core]\n\trepositoryformatversion = 1\n");
    }
    text.push_str(&format!("\n[extensions]\n\tobjectformat = {value}\n"));
    fs::write(&git_config, text).expect("write git config");
}

#[test]
#[serial(cwd)]
fn clone_rejects_sha256_git_source() {
    use crate::command::{
        assert_cli_success, create_linear_git_repo, parse_cli_error_stderr, run_libra_command,
    };

    // Positive control: unmodified SHA-1 Git source still clones (AC10).
    let (sha1_src, _) = create_linear_git_repo(1);
    let sha1_dest_root = tempdir().expect("sha1 clone dest root");
    let sha1_dest = sha1_dest_root.path().join("sha1-ok");
    let ok = run_libra_command(
        &[
            "clone",
            sha1_src.path().to_str().unwrap(),
            sha1_dest.to_str().unwrap(),
        ],
        sha1_dest_root.path(),
    );
    assert_cli_success(&ok, "SHA-1 local Git clone positive control");
    assert!(
        sha1_dest.join(".libra").exists(),
        "sha1 clone writes .libra"
    );

    let (git_src, _) = create_linear_git_repo(1);
    force_git_source_objectformat(git_src.path(), "sha256");

    let dest_root = tempdir().expect("sha256 reject dest root");
    let dest = dest_root.path().join("sha256-reject");
    let out = run_libra_command(
        &[
            "--json",
            "clone",
            git_src.path().to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        dest_root.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "exit: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-002", "{report:?}");
    assert!(
        report.hints.iter().any(|h| h.contains("fresh")
            || h.contains("libra init --object-format")
            || h.contains("SHA-256/BLAKE3")),
        "hint must point at fresh init: {:?}",
        report.hints
    );
    assert!(!dest.join(".libra").exists(), "zero-write: no .libra");
    assert!(!dest.exists() || fs::read_dir(&dest).map(|d| d.count()).unwrap_or(0) == 0);
}

#[test]
#[serial(cwd)]
fn clone_rejects_unknown_git_source_format() {
    use crate::command::{create_linear_git_repo, parse_cli_error_stderr, run_libra_command};

    // Unknown objectformat → LBR-REPO-002 / 128, zero write.
    {
        let (git_src, _) = create_linear_git_repo(1);
        force_git_source_objectformat(git_src.path(), "not-a-hash");
        let dest_root = tempdir().expect("unknown format dest root");
        let dest = dest_root.path().join("unknown-reject");
        let out = run_libra_command(
            &[
                "--json",
                "clone",
                git_src.path().to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
            dest_root.path(),
        );
        assert_eq!(out.status.code(), Some(128), "{:?}", out);
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-REPO-002", "{report:?}");
        assert!(!dest.join(".libra").exists(), "zero-write: no .libra");
    }

    // Unreadable config → LBR-IO-001 / 128, zero write.
    {
        let (git_src, _) = create_linear_git_repo(1);
        let git_config = git_src.path().join(".git").join("config");
        fs::remove_file(&git_config).expect("remove config");
        fs::create_dir(&git_config).expect("directory-as-config");
        let dest_root = tempdir().expect("unreadable config dest root");
        let dest = dest_root.path().join("unreadable-reject");
        let out = run_libra_command(
            &[
                "--json",
                "clone",
                git_src.path().to_str().unwrap(),
                dest.to_str().unwrap(),
            ],
            dest_root.path(),
        );
        assert_eq!(out.status.code(), Some(128), "{:?}", out);
        let (_human, report) = parse_cli_error_stderr(&out.stderr);
        assert_eq!(report.error_code, "LBR-IO-001", "{report:?}");
        assert!(!dest.join(".libra").exists(), "zero-write: no .libra");
    }
}

/// Build a Git source with a single commit containing `file_count` distinct
/// root blobs. Reaching and encoding all of them yields far more entries than
/// the sum of the two bounded channel capacities (1_000 + 1_000 = 2_000), which
/// is exactly the regime in which the pre-fix in-house encoder in
/// `local_client.rs::encode_pack_bytes` deadlocked the local-path clone at
/// "Fetching objects" (0% CPU). This is much faster than a long linear history
/// while still exercising the ADR-CLH-01 fix end-to-end.
fn create_wide_git_repo(file_count: usize) -> tempfile::TempDir {
    assert!(file_count > 2_000, "must exceed both channel capacities");
    let dir = tempdir().expect("wide git tempdir");
    let repo = dir.path();
    super::git_success(repo, &["init", "-b", "main"]);
    super::git_success(repo, &["config", "user.name", "Wide Tester"]);
    super::git_success(repo, &["config", "user.email", "wide@test"]);
    super::git_success(repo, &["config", "commit.gpgsign", "false"]);
    for i in 0..file_count {
        fs::write(repo.join(format!("f{i:05}.txt")), format!("content {i}\n"))
            .expect("write wide source file");
    }
    super::git_success(repo, &["add", "-A"]);
    super::git_success(repo, &["commit", "-m", "wide single commit"]);
    dir
}

/// Build a DEEP local source: `commit_count` linear commits written through
/// `fast-import`, i.e. two objects per commit (blob + commit). 1 200 commits is
/// 2 400 objects, which already crosses the > ~2 000 channel-capacity sum that
/// deadlocked the pre-fix encoder (ADR-CLH-01), while staying fast enough for a
/// normal integration run.
fn create_deep_git_repo(commit_count: usize) -> tempfile::TempDir {
    assert!(commit_count > 1_000, "must exceed both channel capacities");
    let dir = tempdir().expect("deep git tempdir");
    let repo = dir.path();
    // The reported reproduction is a LIBRA source (`libra init` + `libra
    // fast-import`), so the clone exercises the Libra local transport where the
    // encoder deadlock lived.
    super::assert_cli_success(
        &super::run_libra_command(&["init", "--quiet", "."], repo),
        "init the deep source repository",
    );

    let mut stream = String::new();
    for i in 1..=commit_count {
        let timestamp = 1_700_000_000 + (i as i64) * 60;
        stream.push_str(&format!(
            "blob\nmark :{blob}\ndata {len}\n{i}\n\n\
             commit refs/heads/main\nmark :{commit}\n\
             author T <t@example.com> {timestamp} +0000\n\
             committer T <t@example.com> {timestamp} +0000\n\
             data {msg_len}\nc{i}\n",
            blob = i * 2 - 1,
            commit = i * 2,
            len = i.to_string().len() + 1,
            msg_len = format!("c{i}").len() + 1,
        ));
        if i > 1 {
            stream.push_str(&format!("from :{}\n", (i - 1) * 2));
        }
        stream.push_str(&format!("M 100644 :{} f.txt\n\n", i * 2 - 1));
    }
    let stream_path = dir.path().join("stream.fi");
    fs::write(&stream_path, stream).expect("write fast-import stream");

    super::assert_cli_success(
        &super::run_libra_command(
            &[
                "fast-import",
                "--quiet",
                "--input",
                stream_path.to_str().expect("stream path"),
            ],
            repo,
        ),
        "fast-import the deep history",
    );
    dir
}

/// Issue #496 regression guard (deep-history shape): the reported reproduction
/// is a LOCAL clone of a 3 200-commit linear history, which hung at "Fetching
/// objects" with 0% CPU. The wide fixture above covers the object-count
/// trigger; this one covers the reported history shape end to end, including
/// the post-clone rev walk and working-tree checkout.
#[test]
fn test_clone_local_deep_history_completes_in_budget() {
    let commit_count = 1_200;
    let deep = create_deep_git_repo(commit_count);
    let source = deep.path().to_str().expect("source path").to_string();
    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("deep-clone");
    let dest_str = dest.to_str().expect("dest path").to_string();

    let (out, timed_out) = run_libra_command_with_timeout(
        &["clone", &source, &dest_str],
        dest_root.path(),
        Duration::from_secs(60),
    );
    assert!(
        !timed_out,
        "local clone of a {commit_count}-commit history hung at Fetching objects: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    super::assert_cli_success(&out, "deep local clone should complete");

    let count = super::run_libra_command(&["rev-list", "--count", "HEAD"], &dest);
    super::assert_cli_success(&count, "rev-list --count on the clone");
    assert_eq!(
        String::from_utf8_lossy(&count.stdout).trim(),
        commit_count.to_string(),
        "every commit was transferred"
    );
    let status = super::run_libra_command(&["status", "--porcelain"], &dest);
    super::assert_cli_success(&status, "status on the clone");
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "the checked-out working tree must be clean: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

/// Mega2 code-view clone planning excludes traces refs. Ordinary Git mirrors
/// keep the full advertised namespace. A traces locator never reaches discovery.
#[test]
fn mega2_code_clone_excludes_traces_matrix() {
    use libra::internal::protocol::mega2_traces::{
        code_view_keeps_ref, is_mega2_code_view_url, is_traces_locator_url, mirror_fetch_refspec,
    };

    use super::run_libra_command;

    let https = "https://mega.example/project/foo.git";
    let http = "http://127.0.0.1:8080/project/foo.git";
    let ssh = "ssh://git@mega.example/project/foo.git";
    let traces = "https://mega.example/.traces/by-scope/11111111-1111-4111-8111-111111111111.git";
    let github = "ssh://git@github.com/org/repo.git";
    let local = "/tmp/project/repo.git";

    for url in [https, http, ssh] {
        assert!(is_mega2_code_view_url(url), "{url}");
        assert_eq!(mirror_fetch_refspec(url), "+refs/heads/*:refs/heads/*");
    }
    assert!(is_traces_locator_url(traces));
    assert!(!is_mega2_code_view_url(traces));
    assert!(!is_mega2_code_view_url(github));
    assert!(!is_mega2_code_view_url(local));
    assert_eq!(mirror_fetch_refspec(github), "+refs/*:refs/*");
    assert_eq!(mirror_fetch_refspec(local), "+refs/*:refs/*");
    assert_eq!(
        mirror_fetch_refspec("git@github.com:org/repo.git"),
        "+refs/*:refs/*"
    );

    assert!(code_view_keeps_ref("refs/heads/main"));
    assert!(code_view_keeps_ref("refs/tags/v1"));
    assert!(code_view_keeps_ref("HEAD"));
    assert!(!code_view_keeps_ref("refs/libra/traces"));
    assert!(!code_view_keeps_ref("refs/libra/traces/extra"));

    let root = tempdir().expect("clone root");
    let destination = root.path().join("dest");
    let output = run_libra_command(
        &[
            "clone",
            traces,
            destination.to_str().expect("utf8 destination"),
        ],
        root.path(),
    );
    assert!(
        !output.status.success(),
        "a traces locator must be refused before discovery"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("traces locator"),
        "refusal should name the traces locator: {stderr}"
    );
    assert!(
        !destination.exists(),
        "refused clone must not create {destination:?}"
    );

    let source = tempdir().expect("ordinary source");
    assert!(run_libra_command(&["init"], source.path()).status.success());
    assert!(
        run_libra_command(&["config", "set", "user.name", "Clone"], source.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(
            &["config", "set", "user.email", "clone@example.com"],
            source.path()
        )
        .status
        .success()
    );
    fs::write(source.path().join("code.txt"), "code\n").expect("code file");
    assert!(
        run_libra_command(&["add", "code.txt"], source.path())
            .status
            .success()
    );
    assert!(
        run_libra_command(&["commit", "-m", "code", "--no-verify"], source.path())
            .status
            .success()
    );
    let mirror = root.path().join("ordinary-mirror");
    let mirrored = run_libra_command(
        &[
            "clone",
            "--mirror",
            source.path().to_str().expect("source path"),
            mirror.to_str().expect("mirror path"),
        ],
        root.path(),
    );
    assert!(
        mirrored.status.success(),
        "ordinary mirror failed: {}",
        String::from_utf8_lossy(&mirrored.stderr)
    );
    let config = run_libra_command(&["config", "list"], &mirror);
    let config_text = String::from_utf8_lossy(&config.stdout);
    assert!(
        config_text.contains("+refs/*:refs/*"),
        "a non-Mega2 mirror keeps every advertised ref: {config_text}"
    );
}

/// Run the Libra binary via `base_libra_command`'s isolated HOME, but poll it
/// with a hard deadline: return `(output, timed_out)`. If the clone deadlocks
/// (the ADR-CLH-01 regression), the child never exits, `timed_out` becomes
/// `true` and the test fails instead of hanging the whole suite.
fn run_libra_command_with_timeout(
    args: &[&str],
    cwd: &Path,
    budget: Duration,
) -> (std::process::Output, bool) {
    use std::process::Stdio;

    let mut child = super::base_libra_command(args, cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn libra binary");
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let output = child.wait_with_output().expect("failed to collect output");
                return (output, false);
            }
            Ok(None) => {
                if start.elapsed() > budget {
                    let _ = child.kill();
                    let output = child.wait_with_output().expect("failed to collect output");
                    return (output, true);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => panic!("failed to poll libra child: {error}"),
        }
    }
}

/// ADR-CLH-01 regression guard: a local-path clone of a source with more than
/// the channel-capacity object count must complete inside a generous time
/// budget rather than hang at "Fetching objects" (0% CPU).
#[test]
fn test_clone_local_git_large_object_set_completes_in_budget() {
    use super::run_libra_command;

    let file_count = 2_500;
    let wide = create_wide_git_repo(file_count);
    let source = wide.path().to_str().unwrap().to_string();
    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("wide-clone");
    let dest_str = dest.to_str().unwrap().to_string();

    let (out, timed_out) = run_libra_command_with_timeout(
        &["clone", &source, &dest_str],
        dest_root.path(),
        Duration::from_secs(60),
    );
    assert!(
        !timed_out,
        "local clone of {file_count}-blob source hung at Fetching objects: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    super::assert_cli_success(&out, "large local clone should complete");
    assert!(dest.join(".libra").exists(), "clone created a repo");

    // Integrity: all objects were encoded and the working tree was materialized.
    let log = run_libra_command(&["log", "--oneline"], &dest);
    super::assert_cli_success(&log, "log on cloned repo");
    assert_eq!(
        String::from_utf8_lossy(&log.stdout).lines().count(),
        1,
        "single-commit history cloned exactly once"
    );
    let checked_out = fs::read_dir(&dest)
        .expect("read cloned working tree")
        .count();
    assert!(
        checked_out >= file_count,
        "expected all {file_count} wide files checked out, found {checked_out}"
    );
    let status = run_libra_command(&["status", "--short", "--branch"], &dest);
    super::assert_cli_success(&status, "status on cloned repo");
}

fn storage_config_text(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
#[serial(cwd, env)]
fn storage_config_failure_hides_values_clone() {
    let source = super::create_committed_repo_via_cli();
    let parent = tempdir().expect("temp");
    let dest = parent.path().join("dest");
    let canary = "canary-secret-not-a-url";
    let output = super::run_libra_command_with_env(
        &[
            "--json",
            "clone",
            source.path().to_str().expect("utf8"),
            dest.to_str().expect("utf8"),
        ],
        parent.path(),
        &[
            ("LIBRA_STORAGE_TYPE", "s3"),
            ("LIBRA_STORAGE_BUCKET", "bucket"),
            ("LIBRA_STORAGE_ENDPOINT", canary),
        ],
    );
    let text = storage_config_text(&output);
    assert!(!text.contains(canary), "{text}");
    assert!(!output.status.success(), "{text}");
    let (_, report) = super::parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "{report:?}");
    if dest.join(".libra").exists() {
        let pack = dest.join(".libra").join("objects").join("pack");
        if pack.exists() {
            let found = fs::read_dir(&pack)
                .expect("pack")
                .flatten()
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"));
            assert!(!found, "clone must not install a pack");
        }
    }
}

#[test]
#[serial(cwd, env)]
fn storage_config_unresolved_fetch_stays_local_clone() {
    let source = super::create_committed_repo_via_cli();
    let parent = tempdir().expect("temp");
    let dest = parent.path().join("dest");
    let output = super::run_libra_command_with_env(
        &[
            "clone",
            source.path().to_str().expect("utf8"),
            dest.to_str().expect("utf8"),
        ],
        parent.path(),
        &[(
            "LIBRA_CONFIG_GLOBAL_DB",
            parent
                .path()
                .join("missing-global.db")
                .to_str()
                .expect("utf8"),
        )],
    );
    let text = storage_config_text(&output);
    assert!(
        !text.contains("failed to read object storage configuration"),
        "{text}"
    );
    assert!(output.status.success(), "{text}");
}

#[test]
fn clone_reference_registers_the_object_alternate() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let reference = root.path().join("R");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().expect("src"),
                reference.to_str().expect("reference"),
            ],
            root.path(),
        ),
        "clone the reference repository",
    );

    // AC1: `--reference` records the reference's object store.
    let d = root.path().join("d");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--reference",
                reference.to_str().expect("reference"),
                &format!("file://{}", src.path().display()),
                d.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "clone --reference",
    );
    let alternates = std::fs::read_to_string(d.join(".libra/objects/info/alternates"))
        .expect("the reference alternate is recorded");
    let recorded = alternates.lines().next().expect("one alternate").trim();
    assert_eq!(
        std::fs::canonicalize(recorded).expect("canonical alternate"),
        std::fs::canonicalize(reference.join(".libra/objects"))
            .expect("canonical reference objects"),
        "AC1: the alternate points at the reference object store"
    );

    // AC5: `--reference-if-able` with a missing path is a silent no-op.
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--reference-if-able",
                root.path().join("missing").to_str().expect("missing"),
                &format!("file://{}", src.path().display()),
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "clone --reference-if-able with a missing path",
    );
    assert!(
        !d2.join(".libra/objects/info/alternates").exists(),
        "AC5: no alternate is registered for a missing reference"
    );
}

#[test]
fn clone_reference_dissociate_is_self_contained() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let reference = root.path().join("R");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                src.path().to_str().expect("src"),
                reference.to_str().expect("reference"),
            ],
            root.path(),
        ),
        "clone the reference repository",
    );

    // AC1/AC2: `--reference --dissociate` borrows from `reference` during fetch
    // (transferring 0 objects over the transport when `reference` already has
    // every commit), then materializes all borrowed objects locally and removes
    // `objects/info/alternates`.
    let d = root.path().join("d");
    let out = run_libra_command(
        &[
            "clone",
            "--json",
            "--reference",
            reference.to_str().expect("reference"),
            "--dissociate",
            &format!("file://{}", src.path().display()),
            d.to_str().expect("dest"),
        ],
        root.path(),
    );
    assert_cli_success(&out, "clone --reference --dissociate");
    assert!(
        !d.join(".libra/objects/info/alternates").exists(),
        "AC1: --dissociate must not leave an alternate"
    );
    let payload = String::from_utf8_lossy(&out.stdout);
    let value: serde_json::Value = serde_json::from_str(payload.trim()).expect("clone json");
    assert_eq!(
        value["data"]["objects_fetched"].as_u64(),
        Some(0),
        "AC2: --reference --dissociate borrows every object from the reference during fetch: {payload}"
    );

    // AC3: the clone survives deleting the reference.
    std::fs::remove_dir_all(&reference).expect("remove the reference");
    assert_cli_success(
        &run_libra_command(&["fsck"], &d),
        "AC3: fsck after deleting the reference",
    );

    // AC4/AC5: `--shared --dissociate` is self-contained too.
    let src2 = create_committed_repo_via_cli();
    let d2 = root.path().join("d2");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--shared",
                "--dissociate",
                src2.path().to_str().expect("src"),
                d2.to_str().expect("dest"),
            ],
            root.path(),
        ),
        "clone --shared --dissociate",
    );
    assert!(
        !d2.join(".libra/objects/info/alternates").exists(),
        "AC4: --shared --dissociate must not register an alternate"
    );
    drop(src2);
    assert_cli_success(
        &run_libra_command(&["fsck"], &d2),
        "AC5: fsck after deleting the source",
    );
}

// =========================================================================
// Issue #530 (CLN-02): `-b <tag>` start-point resolution and detached HEAD
// =========================================================================

fn cln02_git(cwd: &Path, home: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .expect("spawn git");
    assert!(
        out.status.success(),
        "git {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Cln02FxT {
    _root: tempfile::TempDir,
    work: std::path::PathBuf,
    home: std::path::PathBuf,
    src: std::path::PathBuf,
    oid_two: String,
    oid_side: String,
}

fn cln02_fx_t() -> Cln02FxT {
    let root = tempdir().expect("tempdir");
    let work = root.path().to_path_buf();
    let home = work.join("git-home");
    fs::create_dir_all(&home).expect("create isolated git home");
    cln02_git(&work, &home, &["init", "-q", "-b", "main", "src"]);
    let src = work.join("src");
    fs::write(src.join("file"), "one\n").expect("write one");
    cln02_git(&src, &home, &["add", "file"]);
    cln02_git(&src, &home, &["commit", "-qm", "one"]);
    fs::write(src.join("file"), "two\n").expect("write two");
    cln02_git(&src, &home, &["commit", "-qam", "two"]);
    cln02_git(&src, &home, &["tag", "two"]);
    cln02_git(&src, &home, &["tag", "-a", "atag", "-m", "annotated"]);
    let oid_two = cln02_git(&src, &home, &["rev-parse", "two^{commit}"]);
    fs::write(src.join("file"), "three\n").expect("write three");
    cln02_git(&src, &home, &["commit", "-qam", "three"]);
    cln02_git(&src, &home, &["checkout", "-qb", "side"]);
    fs::write(src.join("file"), "four\n").expect("write four");
    cln02_git(&src, &home, &["commit", "-qam", "four"]);
    let oid_side = cln02_git(&src, &home, &["rev-parse", "refs/heads/side"]);
    cln02_git(&src, &home, &["checkout", "-q", "main"]);
    cln02_git(&src, &home, &["tag", "five"]);

    Cln02FxT {
        _root: root,
        work,
        home,
        src,
        oid_two,
        oid_side,
    }
}

#[test]
fn cln02_path_head() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln02_file_url_head() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(&["clone", "-b", "two", &url, "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two file://.../src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln02_detached() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two src d");
    let sym = super::run_libra_command(&["symbolic-ref", "HEAD"], &fx.work.join("d"));
    assert!(
        !sym.status.success(),
        "expected detached HEAD, but symbolic-ref HEAD succeeded: {}",
        String::from_utf8_lossy(&sym.stdout)
    );
}

#[test]
fn cln02_no_local_branch() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two src d");
    let refs = super::run_libra_command(&["for-each-ref", "refs/heads"], &fx.work.join("d"));
    super::assert_cli_success(&refs, "for-each-ref refs/heads");
    assert!(
        String::from_utf8_lossy(&refs.stdout).trim().is_empty(),
        "expected no refs/heads/*, got: {}",
        String::from_utf8_lossy(&refs.stdout)
    );
}

#[test]
fn cln02_no_branch_config() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two src d");
    let cfg = super::run_libra_command(&["config", "list"], &fx.work.join("d"));
    super::assert_cli_success(&cfg, "config list");
    let stdout = String::from_utf8_lossy(&cfg.stdout);
    assert!(
        !stdout.lines().any(|line| line.starts_with("branch.")),
        "expected no branch.* config entries, got:\n{stdout}"
    );
}

#[test]
fn cln02_worktree() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b two src d");
    let content = fs::read_to_string(fx.work.join("d/file")).expect("read d/file");
    assert_eq!(content, "two\n");
}

#[test]
fn cln02_annotated_peeled() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "atag", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b atag src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln02_branch_wins() {
    let fx = cln02_fx_t();
    cln02_git(&fx.src, &fx.home, &["tag", "side", "main"]);
    let out = super::run_libra_command(&["clone", "-b", "side", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b side src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_side);
}

#[test]
fn cln02_bare_head() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "--bare", "-b", "two", "src", "d.git"], &fx.work);
    super::assert_cli_success(&out, "clone --bare -b two src d.git");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d.git"));
    super::assert_cli_success(&head, "rev-parse HEAD in d.git");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln02_bare_tracking_set() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "--bare", "-b", "two", "src", "d.git"], &fx.work);
    super::assert_cli_success(&out, "clone --bare -b two src d.git");
    // CFP-01 / DEFER-CLN-08: bare clone maps remote `refs/heads/*` directly into
    // local `refs/heads/*` with NO `refs/remotes/origin/*` tracking refs.
    let remote_refs = super::run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"],
        &fx.work.join("d.git"),
    );
    super::assert_cli_success(&remote_refs, "for-each-ref refs/remotes/origin");
    assert!(
        String::from_utf8_lossy(&remote_refs.stdout)
            .trim()
            .is_empty(),
        "bare clone must not create refs/remotes/origin/*: {}",
        String::from_utf8_lossy(&remote_refs.stdout)
    );
    let local_refs = super::run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
        &fx.work.join("d.git"),
    );
    super::assert_cli_success(&local_refs, "for-each-ref refs/heads");
    let actual: std::collections::BTreeSet<String> = String::from_utf8_lossy(&local_refs.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    let expected: std::collections::BTreeSet<String> =
        ["refs/heads/main".to_string(), "refs/heads/side".to_string()]
            .into_iter()
            .collect();
    assert_eq!(actual, expected);
}

#[test]
fn cln02_no_checkout_head() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(
        &["clone", "--no-checkout", "-b", "two", "src", "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --no-checkout -b two src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln02_json_branch_null() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["--json", "clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "--json clone -b two src d");
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid clone --json stdout");
    assert!(
        value["data"]["branch"].is_null(),
        "expected data.branch to be null, got: {}",
        value["data"]["branch"]
    );
}

#[test]
fn cln02_no_empty_warning() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["--json", "clone", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "--json clone -b two src d");
    let value: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid clone --json stdout");
    let warnings = value["data"]["warnings"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        !warnings
            .iter()
            .any(|w| w.as_str() == Some("You appear to have cloned an empty repository.")),
        "unexpected empty-repository warning in: {warnings:?}"
    );
}

#[test]
fn cln02_missing_message() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "nosuch", "src", "d"], &fx.work);
    assert_eq!(out.status.code(), Some(128));
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first_fatal = stderr
        .lines()
        .find(|line| line.starts_with("fatal: "))
        .unwrap_or("");
    assert_eq!(
        first_fatal, "fatal: remote branch 'nosuch' not found in upstream origin",
        "stderr:\n{stderr}"
    );
}

#[test]
fn cln02_missing_no_dir() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "-b", "nosuch", "src", "d"], &fx.work);
    assert_eq!(out.status.code(), Some(128));
    assert!(
        !fx.work.join("d").exists(),
        "destination directory should be cleaned up when -b ref is missing"
    );
}

#[test]
fn cln02_no_tags_non_single_branch_fetches_selected_tag() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "--no-tags", "-b", "two", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "clone --no-tags -b two");
    let dst = fx.work.join("d");
    let head_oid =
        String::from_utf8_lossy(&super::run_libra_command(&["rev-parse", "HEAD"], &dst).stdout)
            .trim()
            .to_string();
    assert_eq!(head_oid, fx.oid_two, "HEAD must match tag two commit");
    let tag_out = super::run_libra_command(&["tag", "-l"], &dst);
    let tags = String::from_utf8_lossy(&tag_out.stdout);
    let tag_lines: Vec<&str> = tags
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert!(
        tag_lines.contains(&"two"),
        "selected tag two must be fetched: {tag_lines:?}"
    );
    assert!(
        !tag_lines.contains(&"five"),
        "unrelated tag five must not be fetched under --no-tags: {tag_lines:?}"
    );
}

// =========================================================================
// Issue #530 (CLN-03): single-branch clone tag selection (ADR-CLN-03)
// =========================================================================

struct Cln03FxL {
    _root: tempfile::TempDir,
    work: std::path::PathBuf,
    src: std::path::PathBuf,
    oid_c: String,
}

fn cln03_fx_l() -> Cln03FxL {
    let root = tempdir().expect("tempdir");
    let work = root.path().to_path_buf();
    let home = work.join("git-home");
    fs::create_dir_all(&home).expect("create isolated git home");
    cln02_git(&work, &home, &["init", "-q", "-b", "main", "src"]);
    let src = work.join("src");
    for label in ["A", "B", "C"] {
        fs::write(src.join(format!("{label}.t")), format!("{label}\n")).expect("write fixture");
        cln02_git(&src, &home, &["add", &format!("{label}.t")]);
        cln02_git(&src, &home, &["commit", "-qm", label]);
        cln02_git(&src, &home, &["tag", label]);
        cln02_git(&src, &home, &["branch", label]);
    }
    cln02_git(&src, &home, &["tag", "-a", "vA", "-m", "annotated", "A"]);
    let oid_c = cln02_git(&src, &home, &["rev-parse", "C^{commit}"]);
    Cln03FxL {
        _root: root,
        work,
        src,
        oid_c,
    }
}

fn cln03_tag_refs(repo: &Path) -> std::collections::BTreeSet<String> {
    let out = super::run_libra_command(&["for-each-ref", "--format=%(refname)", "refs/tags"], repo);
    super::assert_cli_success(&out, "for-each-ref refs/tags");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

fn cln03_expected_tags(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|name| (*name).to_string()).collect()
}

#[test]
fn cln03_file_url_single_branch_autofollows() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "B", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b B file://.../src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/vA"])
    );
}

#[test]
fn cln03_filter_single_branch_autofollows() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "-b",
            "B",
            "--filter=blob:none",
            &url,
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(
        &out,
        "clone --single-branch -b B --filter=blob:none file://.../src d",
    );
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/vA"])
    );
}

#[test]
fn cln03_no_local_single_branch_autofollows() {
    let fx = cln03_fx_l();
    let out = super::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "-b",
            "B",
            "--no-local",
            "src",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b B --no-local src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/vA"])
    );
}

#[test]
fn cln03_local_path_keeps_all_tags() {
    let fx = cln03_fx_l();
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "B", "src", "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b B src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/C", "refs/tags/vA"])
    );
}

#[test]
fn cln03_non_single_keeps_all_tags() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(&["clone", "-b", "B", &url, "d"], &fx.work);
    super::assert_cli_success(&out, "clone -b B file://.../src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/C", "refs/tags/vA"])
    );
}

#[test]
fn cln03_head_single_branch_tags() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(&["clone", "--single-branch", &url, "d"], &fx.work);
    super::assert_cli_success(&out, "clone --single-branch file://.../src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/A", "refs/tags/B", "refs/tags/C", "refs/tags/vA"])
    );
}

#[test]
fn cln03_no_tags_single_branch() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "--no-tags",
            "-b",
            "B",
            &url,
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(
        &out,
        "clone --single-branch --no-tags -b B file://.../src d",
    );
    assert!(cln03_tag_refs(&fx.work.join("d")).is_empty());
}

#[test]
fn cln03_unfollowed_tag_objects_not_fetched() {
    let fx = cln03_fx_l();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "B", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b B file://.../src d");
    let check = super::run_libra_command(&["cat-file", "-e", &fx.oid_c], &fx.work.join("d"));
    assert!(
        !check.status.success(),
        "commit C ({}) must not be fetched when tag C is not auto-followed",
        fx.oid_c
    );
}

fn cln04_apply_fx_t_prime(fx: &Cln02FxT) -> String {
    fs::write(fx.src.join("file"), "six\n").expect("write six");
    cln02_git(&fx.src, &fx.home, &["commit", "-qam", "six"]);
    cln02_git(&fx.src, &fx.home, &["tag", "-f", "two"]);
    cln02_git(&fx.src, &fx.home, &["tag", "t6"]);
    let new_oid_two = cln02_git(&fx.src, &fx.home, &["rev-parse", "refs/tags/two"]);
    cln02_git(&fx.src, &fx.home, &["checkout", "-q", "--orphan", "orph"]);
    cln02_git(&fx.src, &fx.home, &["rm", "-qrf", "."]);
    fs::write(fx.src.join("x"), "x\n").expect("write x");
    cln02_git(&fx.src, &fx.home, &["add", "x"]);
    cln02_git(&fx.src, &fx.home, &["commit", "-qm", "orph"]);
    cln02_git(&fx.src, &fx.home, &["tag", "torph"]);
    cln02_git(&fx.src, &fx.home, &["checkout", "-q", "main"]);
    new_oid_two
}

#[test]
fn cln04_tag_single_branch_refspec() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "two", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b two file://.../src d");
    let cfg = super::run_libra_command(
        &["config", "get", "--all", "remote.origin.fetch"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&cfg, "config get --all remote.origin.fetch");
    let stdout = String::from_utf8_lossy(&cfg.stdout);
    let actual: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(actual, vec!["+refs/tags/two:refs/tags/two"]);
}

#[test]
fn cln04_tag_single_branch_no_tracking_refs() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "two", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b two file://.../src d");
    let remotes = super::run_libra_command(&["for-each-ref", "refs/remotes"], &fx.work.join("d"));
    super::assert_cli_success(&remotes, "for-each-ref refs/remotes");
    assert!(
        String::from_utf8_lossy(&remotes.stdout).trim().is_empty(),
        "expected no refs/remotes/* tracking refs, got: {}",
        String::from_utf8_lossy(&remotes.stdout)
    );
}

#[test]
fn cln04_tag_single_branch_tag_set() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "two", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b two file://.../src d");
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/atag", "refs/tags/two"])
    );
}

#[test]
fn cln04_tag_single_branch_head() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "two", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b two file://.../src d");
    let head = super::run_libra_command(&["rev-parse", "HEAD"], &fx.work.join("d"));
    super::assert_cli_success(&head, "rev-parse HEAD");
    assert_eq!(String::from_utf8_lossy(&head.stdout).trim(), fx.oid_two);
}

#[test]
fn cln04_tag_single_branch_no_tags_keeps_start_tag() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "--no-tags",
            "-b",
            "two",
            &url,
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(
        &out,
        "clone --single-branch --no-tags -b two file://.../src d",
    );
    assert_eq!(
        cln03_tag_refs(&fx.work.join("d")),
        cln03_expected_tags(&["refs/tags/two"])
    );
}

#[test]
fn cln04_annotated_tag_refspec() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "atag", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b atag file://.../src d");
    let cfg = super::run_libra_command(
        &["config", "get", "--all", "remote.origin.fetch"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&cfg, "config get --all remote.origin.fetch");
    let stdout = String::from_utf8_lossy(&cfg.stdout);
    let actual: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(actual, vec!["+refs/tags/atag:refs/tags/atag"]);
}

#[test]
fn cln04_fetch_updates_start_tag() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &["clone", "--single-branch", "-b", "two", &url, "d"],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone --single-branch -b two file://.../src d");
    let new_oid_two = cln04_apply_fx_t_prime(&fx);
    let fetch_out = super::run_libra_command(&["fetch"], &fx.work.join("d"));
    super::assert_cli_success(&fetch_out, "fetch after FX-T'");
    let rev = super::run_libra_command(&["rev-parse", "refs/tags/two"], &fx.work.join("d"));
    super::assert_cli_success(&rev, "rev-parse refs/tags/two");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), new_oid_two);
}

#[test]
fn cln04_fetch_no_tags_updates_only_start_tag() {
    let fx = cln02_fx_t();
    let url = format!("file://{}", fx.src.display());
    let out = super::run_libra_command(
        &[
            "clone",
            "--single-branch",
            "--no-tags",
            "-b",
            "two",
            &url,
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(
        &out,
        "clone --single-branch --no-tags -b two file://.../src d",
    );
    let new_oid_two = cln04_apply_fx_t_prime(&fx);
    let fetch_out = super::run_libra_command(&["fetch"], &fx.work.join("d"));
    super::assert_cli_success(&fetch_out, "fetch after FX-T' under --no-tags");
    let show_ref = super::run_libra_command(&["show-ref", "--tags"], &fx.work.join("d"));
    super::assert_cli_success(&show_ref, "show-ref --tags");
    let stdout = String::from_utf8_lossy(&show_ref.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(lines, vec![format!("{new_oid_two} refs/tags/two")]);
}

// ============================================================================
// CLN-05 (Issue #530): `clone --bundle-uri` single bundle
// ============================================================================

fn path_to_file_uri(path: &Path) -> String {
    match url::Url::from_file_path(path) {
        Ok(url) => url.to_string(),
        Err(()) => {
            if cfg!(windows) {
                format!("file:///{}", path.display().to_string().replace('\\', "/"))
            } else {
                format!("file://{}", path.display())
            }
        }
    }
}

struct Cln05FxB {
    _root: tempfile::TempDir,
    home: std::path::PathBuf,
    work: std::path::PathBuf,
    clone_from: std::path::PathBuf,
    a_tip: String,
    b_tip: String,
    gone_tip: String,
    topic_tip: String,
    a_blob_oid: String,
    bad_trailer: String,
    noparent_trailer: String,
}

fn cln05_git_bytes(cwd: &Path, home: &Path, args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
    use std::{
        io::Write as _,
        process::{Command, Stdio},
    };

    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(cwd)
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "T")
        .env("GIT_AUTHOR_EMAIL", "t@e")
        .env("GIT_COMMITTER_NAME", "T")
        .env("GIT_COMMITTER_EMAIL", "t@e")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if stdin.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn git");
    if let Some(input) = stdin {
        let mut pipe = child.stdin.take().expect("git stdin");
        pipe.write_all(input).expect("write git stdin");
    }
    let out = child.wait_with_output().expect("wait git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn cln05_pack_objects(repo: &Path, home: &Path, oids: &[&str]) -> Vec<u8> {
    let mut input = String::new();
    for oid in oids {
        input.push_str(oid);
        input.push('\n');
    }
    cln05_git_bytes(
        repo,
        home,
        &["pack-objects", "--stdout", "--quiet"],
        Some(input.as_bytes()),
    )
}

fn cln05_write_bundle(path: &Path, heads: &[(&str, &str)], pack: &[u8]) {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"# v2 git bundle\n");
    for (oid, name) in heads {
        bytes.extend_from_slice(format!("{oid} {name}\n").as_bytes());
    }
    bytes.push(b'\n');
    bytes.extend_from_slice(pack);
    std::fs::write(path, bytes).expect("write synthetic bundle");
}

fn cln05_trailer_hex(bundle_path: &Path) -> String {
    let bytes = std::fs::read(bundle_path).expect("read bundle");
    let tail = &bytes[bytes.len() - 20..];
    tail.iter().map(|b| format!("{b:02x}")).collect()
}

fn cln05_fx_b() -> Cln05FxB {
    let root = tempdir().expect("create FX-B tempdir");
    let home = root.path().join("home");
    let work = root.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();

    cln02_git(&work, &home, &["init", "-q", "-b", "main", "clone-from"]);
    let cf = work.join("clone-from");

    // topic: A -> B, annotated tag vB on B
    cln02_git(&cf, &home, &["checkout", "-qb", "topic"]);
    std::fs::write(cf.join("A.t"), "A\n").unwrap();
    cln02_git(&cf, &home, &["add", "A.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "A"]);
    cln02_git(&cf, &home, &["tag", "A"]);
    cln02_git(&cf, &home, &["bundle", "create", "A.bundle", "topic"]);
    let a_tip = cln02_git(&cf, &home, &["rev-parse", "A"]);
    let a_tree = cln02_git(&cf, &home, &["rev-parse", "A^{tree}"]);
    let a_blob_oid = cln02_git(&cf, &home, &["rev-parse", "A:A.t"]);

    std::fs::write(cf.join("B.t"), "B\n").unwrap();
    cln02_git(&cf, &home, &["add", "B.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "B"]);
    cln02_git(&cf, &home, &["tag", "B"]);
    cln02_git(&cf, &home, &["bundle", "create", "B.bundle", "topic"]);
    let b_tip = cln02_git(&cf, &home, &["rev-parse", "B"]);
    let b_tree = cln02_git(&cf, &home, &["rev-parse", "B^{tree}"]);
    let b_blob_oid = cln02_git(&cf, &home, &["rev-parse", "B:B.t"]);
    let topic_tip = cln02_git(&cf, &home, &["rev-parse", "refs/heads/topic"]);

    cln02_git(&cf, &home, &["tag", "-a", "vB", "-m", "annotated", "B"]);
    cln02_git(
        &cf,
        &home,
        &["bundle", "create", "Bv.bundle", "topic", "vB"],
    );
    let vb_oid = cln02_git(&cf, &home, &["rev-parse", "refs/tags/vB"]);

    // base / left / right / merge + bundle-1..4
    cln02_git(&cf, &home, &["checkout", "-qb", "base"]);
    std::fs::write(cf.join("1.t"), "1\n").unwrap();
    cln02_git(&cf, &home, &["add", "1.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "1"]);
    cln02_git(&cf, &home, &["checkout", "-qb", "left"]);
    std::fs::write(cf.join("2.t"), "2\n").unwrap();
    cln02_git(&cf, &home, &["add", "2.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "2"]);
    cln02_git(&cf, &home, &["checkout", "-qb", "right", "base"]);
    std::fs::write(cf.join("3.t"), "3\n").unwrap();
    cln02_git(&cf, &home, &["add", "3.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "3"]);
    cln02_git(&cf, &home, &["checkout", "-qb", "merge", "left"]);
    cln02_git(&cf, &home, &["merge", "-q", "right", "-m", "4"]);
    cln02_git(&cf, &home, &["bundle", "create", "bundle-1.bundle", "base"]);
    cln02_git(
        &cf,
        &home,
        &["bundle", "create", "bundle-2.bundle", "base..left"],
    );
    cln02_git(
        &cf,
        &home,
        &["bundle", "create", "bundle-3.bundle", "base..right"],
    );
    cln02_git(
        &cf,
        &home,
        &[
            "bundle",
            "create",
            "bundle-4.bundle",
            "merge",
            "--not",
            "left",
            "right",
        ],
    );

    // gone.bundle (commit only exists in gone.bundle)
    cln02_git(&cf, &home, &["checkout", "-qb", "gone", "base"]);
    std::fs::write(cf.join("g.t"), "g\n").unwrap();
    cln02_git(&cf, &home, &["add", "g.t"]);
    cln02_git(&cf, &home, &["commit", "-qm", "gone"]);
    let gone_tip = cln02_git(&cf, &home, &["rev-parse", "gone"]);
    cln02_git(&cf, &home, &["bundle", "create", "gone.bundle", "gone"]);
    cln02_git(&cf, &home, &["checkout", "-q", "merge"]);
    cln02_git(&cf, &home, &["branch", "-D", "gone"]);

    // atip points at A
    cln02_git(&cf, &home, &["branch", "atip", "A"]);

    // bad-header.bundle: A.bundle header with A_TIP replaced by B_TIP, same pack
    let a_bundle = std::fs::read(cf.join("A.bundle")).unwrap();
    let split = a_bundle
        .windows(2)
        .position(|w| w == b"\n\n")
        .expect("bundle header separator")
        + 2;
    let header_text = String::from_utf8(a_bundle[..split].to_vec()).unwrap();
    let bad_header = header_text.replace(&a_tip, &b_tip);
    let mut bad_bytes = bad_header.into_bytes();
    bad_bytes.extend_from_slice(&a_bundle[split..]);
    std::fs::write(cf.join("bad-header.bundle"), &bad_bytes).unwrap();
    let bad_trailer = cln05_trailer_hex(&cf.join("bad-header.bundle"));

    // noparent.bundle: B + B_tree + A.t + B.t (missing parent A)
    let noparent_pack =
        cln05_pack_objects(&cf, &home, &[&b_tip, &b_tree, &a_blob_oid, &b_blob_oid]);
    cln05_write_bundle(
        &cf.join("noparent.bundle"),
        &[(&b_tip, "refs/heads/topic")],
        &noparent_pack,
    );
    let noparent_trailer = cln05_trailer_hex(&cf.join("noparent.bundle"));

    // noblob.bundle: A + A_tree (missing blob A.t)
    let noblob_pack = cln05_pack_objects(&cf, &home, &[&a_tip, &a_tree]);
    cln05_write_bundle(
        &cf.join("noblob.bundle"),
        &[(&a_tip, "refs/heads/topic")],
        &noblob_pack,
    );

    // taghead.bundle: only annotated tag vB (missing target commit B)
    let taghead_pack = cln05_pack_objects(&cf, &home, &[&vb_oid]);
    cln05_write_bundle(
        &cf.join("taghead.bundle"),
        &[(&vb_oid, "refs/tags/vB")],
        &taghead_pack,
    );

    // unadvertised.bundle: head A + A_tree + A.t + unadvertised tag vB (missing target B)
    let unadvertised_pack =
        cln05_pack_objects(&cf, &home, &[&a_tip, &a_tree, &a_blob_oid, &vb_oid]);
    cln05_write_bundle(
        &cf.join("unadvertised.bundle"),
        &[(&a_tip, "refs/heads/topic")],
        &unadvertised_pack,
    );

    // wrongtype.bundle: head A + A_tree + A.t + tag vbad declaring `type blob` for commit A
    let wrong_tag_body =
        format!("object {a_tip}\ntype blob\ntag vbad\ntagger T <t@e> 0 +0000\n\nbad\n");
    let vbad_oid = String::from_utf8(cln05_git_bytes(
        &cf,
        &home,
        &["hash-object", "--literally", "-t", "tag", "-w", "--stdin"],
        Some(wrong_tag_body.as_bytes()),
    ))
    .unwrap()
    .trim()
    .to_string();
    let wrongtype_pack = cln05_pack_objects(&cf, &home, &[&a_tip, &a_tree, &a_blob_oid, &vbad_oid]);
    cln05_write_bundle(
        &cf.join("wrongtype.bundle"),
        &[(&a_tip, "refs/heads/topic")],
        &wrongtype_pack,
    );

    // bogus file in work dir
    std::fs::write(work.join("bogus"), "bogus\n").unwrap();

    Cln05FxB {
        _root: root,
        home,
        work,
        clone_from: cf,
        a_tip,
        b_tip,
        gone_tip,
        topic_tip,
        a_blob_oid,
        bad_trailer,
        noparent_trailer,
    }
}

fn cln05_parse_json(out: &std::process::Output) -> serde_json::Value {
    super::assert_cli_success(out, "cln05 --json clone");
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid json stdout ({e}): {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
    })
}

fn cln05_warnings(json: &serde_json::Value) -> Vec<String> {
    json["data"]["warnings"]
        .as_array()
        .expect("data.warnings array")
        .iter()
        .map(|v| v.as_str().expect("warning string").to_string())
        .collect()
}

fn cln05_snapshot_tree(root: &Path) -> Vec<(String, String)> {
    use sha2::{Digest, Sha256};

    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("dir entry"))
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .to_string();
            let meta = std::fs::symlink_metadata(&path).expect("metadata");
            if meta.is_dir() {
                out.push((rel, "DIR".to_string()));
                walk(base, &path, out);
            } else if meta.is_file() {
                let bytes = std::fs::read(&path).expect("read file");
                let digest = Sha256::digest(&bytes);
                let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
                out.push((rel, hex));
            }
        }
    }

    let mut items = Vec::new();
    walk(root, root, &mut items);
    items.sort();
    items
}

fn cln05_parse_last_json_error(stderr: &str) -> Result<serde_json::Value, String> {
    let mut last_error = None;
    for value in serde_json::Deserializer::from_str(stderr).into_iter::<serde_json::Value>() {
        let value = value.map_err(|err| format!("invalid JSON on stderr: {err}"))?;
        if value.get("ok") == Some(&serde_json::Value::Bool(false)) {
            last_error = Some(value);
        }
    }
    last_error.ok_or_else(|| "missing JSON error object with ok=false".to_string())
}

fn cln05_run_env(args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = super::base_libra_command(args, cwd);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run libra command with env")
}

macro_rules! cln05_u_refusal_gates {
    ($test:ident, $fs:ident; sentinel = $sentinel:expr, build = $build:expr) => {
        #[test]
        fn $test() {
            let mut failures: Vec<String> = Vec::new();
            let message = "options '--bundle-uri' and '--depth/--shallow-since/--shallow-exclude' cannot be used together";
            for mode in [None, Some("--json"), Some("--machine")] {
                let fx = cln05_fx_b();
                if $sentinel {
                    std::fs::create_dir_all(fx.work.join("d")).expect("create existing clone destination");
                    std::fs::write(fx.work.join("d/keep"), "sentinel").expect("write clone destination sentinel");
                }
                let args: Vec<String> = ($build)(&fx);
                let argv: Vec<_> = mode.into_iter().chain(args.iter().map(String::as_str)).collect();
                let out = super::run_libra_command(&argv, &fx.work);
                let stderr = String::from_utf8_lossy(&out.stderr);
                if let Some(mode) = mode {
                    let expected = serde_json::json!({
                        "ok": false, "error_code": "LBR-CLI-002", "category": "cli",
                        "exit_code": 129, "severity": "fatal", "message": message,
                    });
                    let actual = if mode == "--json" {
                        cln05_parse_last_json_error(&stderr)
                    } else {
                        serde_json::from_str::<serde_json::Value>(stderr.lines().last().unwrap_or(""))
                            .map_err(|err| err.to_string())
                    };
                    match actual {
                        Ok(value) if value == expected => {}
                        Ok(value) => failures.push(format!("{mode}: expected {expected}, got {value}")),
                        Err(err) => failures.push(format!("{mode}: {err}: {stderr}")),
                    }
                } else {
                    let mut lines = stderr.lines();
                    let first = lines.find(|line| line.starts_with("fatal: ") || line.starts_with("error: "));
                    let expected = format!("fatal: {message}");
                    if first != Some(expected.as_str()) {
                        failures.push(format!("expected {expected:?}: {stderr}"));
                    }
                    if lines.next() != Some("Error-Code: LBR-CLI-002") {
                        failures.push(format!("expected error code LBR-CLI-002 after message: {stderr}"));
                    }
                    if out.status.code() != Some(129) {
                        failures.push(format!("expected exit 129, got {:?}: {stderr}", out.status.code()));
                    }
                    if !out.stdout.is_empty() {
                        failures.push(format!("expected empty stdout, got {:?}", String::from_utf8_lossy(&out.stdout)));
                    }
                }
            }
            if !failures.is_empty() {
                panic!("clone refusal gates failed:\n{}", failures.join("\n"));
            }
        }

        #[test]
        #[allow(non_snake_case)]
        fn $fs() {
            let fx = cln05_fx_b();
            if $sentinel {
                std::fs::create_dir_all(fx.work.join("d")).expect("create existing clone destination");
                std::fs::write(fx.work.join("d/keep"), "sentinel").expect("write clone destination sentinel");
            }
            let before = cln05_snapshot_tree(&fx.work);
            let argv: Vec<String> = ($build)(&fx);
            // This runner deliberately uses only the fixture's four config overrides.
            let _out = std::process::Command::new(env!("CARGO_BIN_EXE_libra"))
                .args(&argv)
                .current_dir(&fx.work)
                .env("HOME", &fx.home)
                .env("XDG_CONFIG_HOME", fx.home.join(".config"))
                .env("LIBRA_CONFIG_GLOBAL_DB", fx.home.join("global.db"))
                .env("LIBRA_CONFIG_SYSTEM_DB", fx.home.join("system.db"))
                .output()
                .expect("run isolated libra");
            let after = cln05_snapshot_tree(&fx.work);
            let mut failures: Vec<String> = Vec::new();
            if after != before {
                failures.push(format!("clone destination changed: {before:?} -> {after:?}"));
            }
            if $sentinel {
                match std::fs::read_to_string(fx.work.join("d/keep")) {
                    Ok(text) if text == "sentinel" => {}
                    Ok(text) => failures.push(format!("clone destination sentinel changed: {text:?}")),
                    Err(err) => failures.push(format!("could not read clone destination sentinel: {err}")),
                }
            } else if fx.work.join("d").exists() {
                failures.push("clone destination directory was created".into());
            }
            if !failures.is_empty() {
                panic!("isolated clone filesystem gates failed:\n{}", failures.join("\n"));
            }
        }
    };
}

cln05_u_refusal_gates!(
    cln05_with_depth_refusal, cln05_with_depth__fs;
    sentinel = false,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--depth=1".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_with_depth_sentinel_refusal, cln05_with_depth_sentinel__fs;
    sentinel = true,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--depth=1".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_with_shallow_since_refusal, cln05_with_shallow_since__fs;
    sentinel = false,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--shallow-since=2020-01-01".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_with_shallow_since_sentinel_refusal, cln05_with_shallow_since_sentinel__fs;
    sentinel = true,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--shallow-since=2020-01-01".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_with_shallow_exclude_refusal, cln05_with_shallow_exclude__fs;
    sentinel = false,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--shallow-exclude=A".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_with_shallow_exclude_sentinel_refusal, cln05_with_shallow_exclude_sentinel__fs;
    sentinel = true,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=clone-from/B.bundle".into(),
        "--shallow-exclude=A".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_empty_with_depth_refusal, cln05_empty_with_depth__fs;
    sentinel = false,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=".into(),
        "--depth=1".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

cln05_u_refusal_gates!(
    cln05_empty_with_depth_sentinel_refusal, cln05_empty_with_depth_sentinel__fs;
    sentinel = true,
    build = |fx: &Cln05FxB| vec![
        "clone".into(),
        "--bundle-uri=".into(),
        "--depth=1".into(),
        path_to_file_uri(&fx.clone_from),
        "d".into(),
    ]
);

#[test]
fn cln05_relative_path_applied() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["applied"],
        serde_json::json!([{"name": "refs/heads/topic", "oid": fx.b_tip}])
    );
}

#[test]
fn cln05_file_url_applied() {
    let fx = cln05_fx_b();
    let uri = format!(
        "--bundle-uri={}",
        path_to_file_uri(&fx.clone_from.join("B.bundle"))
    );
    let out = super::run_libra_command(&["--json", "clone", &uri, "clone-from", "d"], &fx.work);
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["applied"],
        serde_json::json!([{"name": "refs/heads/topic", "oid": fx.b_tip}])
    );
}

#[test]
fn cln05_bare_applied() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bare",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d.git",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["applied"],
        serde_json::json!([{"name": "refs/heads/topic", "oid": fx.b_tip}])
    );
}

#[test]
fn cln05_uri_echo() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["uri"],
        serde_json::json!("clone-from/B.bundle")
    );
}

#[test]
fn cln05_objects_installed() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "clone",
            "--bundle-uri=clone-from/gone.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone with gone.bundle");
    let check = super::run_libra_command(&["cat-file", "-e", &fx.gone_tip], &fx.work.join("d"));
    super::assert_cli_success(&check, "cat-file -e GONE_TIP");
}

#[test]
fn cln05_missing_download_warning() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=does-not-exist",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("failed to download bundle from URI 'does-not-exist'")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_missing_fetch_warning() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=does-not-exist",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("failed to fetch objects from bundle URI 'does-not-exist'")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_missing_still_clones() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=does-not-exist",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone with missing bundle");
    let rev = super::run_libra_command(
        &["rev-parse", "refs/remotes/origin/topic"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&rev, "rev-parse refs/remotes/origin/topic");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), fx.topic_tip);
}

#[test]
fn cln05_bogus_warning() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &["--json", "clone", "--bundle-uri=bogus", "clone-from", "d"],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("file at URI 'bogus' is not a bundle or bundle list")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_prereq_missing_silent_applied() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/bundle-2.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_prereq_missing_silent_warnings() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/bundle-2.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().all(|w| !w.contains("bundle-2.bundle")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_https_scheme_warning() {
    let fx = cln05_fx_b();
    // CFP-01 / DEFER-CLN-03: https:// is now supported; an unreachable HTTPS
    // endpoint degrades gracefully to a download failure warning while an
    // unsupported scheme like ftp:// still reports an unsupported-scheme warning.
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=https://127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(
            |w| w.contains("failed to download bundle from URI 'https://127.0.0.1:9/x.bundle'")
        ),
        "warnings={warnings:?}"
    );

    let out_ftp = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=ftp://127.0.0.1/x.bundle",
            "clone-from",
            "d-ftp",
        ],
        &fx.work,
    );
    let json_ftp = cln05_parse_json(&out_ftp);
    let warnings_ftp = cln05_warnings(&json_ftp);
    assert!(
        warnings_ftp
            .iter()
            .any(|w| w.contains("bundle URI scheme 'ftp' is not supported")),
        "warnings_ftp={warnings_ftp:?}"
    );
}

#[test]
fn cln05_empty_value_absent() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &["--json", "clone", "--bundle-uri=", "clone-from", "d"],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert!(
        json["data"]
            .as_object()
            .unwrap()
            .get("bundle_uri")
            .is_none(),
        "data={}",
        json["data"]
    );
}

#[test]
fn cln05_last_wins() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "--bundle-uri=clone-from/A.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["applied"],
        serde_json::json!([{"name": "refs/heads/topic", "oid": fx.a_tip}])
    );
}

#[test]
fn cln05_no_bundle_uri_cancels() {
    let fx = cln05_fx_b();
    let src_url = path_to_file_uri(&fx.clone_from);
    let out = super::run_libra_command(
        &[
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "--no-bundle-uri",
            "--depth=1",
            &src_url,
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln05_no_bundle_uri_cancels");
}

#[test]
fn cln05_bad_header_warning() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/bad-header.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains("failed to fetch objects from bundle URI 'clone-from/bad-header.bundle'")
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_bad_header_no_pack() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/bad-header.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone with bad-header.bundle");
    let pack_dir = fx.work.join("d/.libra/objects/pack");
    if pack_dir.exists() {
        for entry in std::fs::read_dir(&pack_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !((name.ends_with(".pack") || name.ends_with(".idx"))
                    && name.contains(&fx.bad_trailer)),
                "unexpected pack/idx for bad-header.bundle: {name}"
            );
        }
    }
}

#[test]
fn cln05_bad_header_no_temp() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/bad-header.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "clone with bad-header.bundle");
    let pack_dir = fx.work.join("d/.libra/objects/pack");
    if pack_dir.exists() {
        for entry in std::fs::read_dir(&pack_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !name.starts_with(".bundle-"),
                "unexpected temp file left behind: {name}"
            );
        }
    }
}

#[test]
fn cln05_install_failure_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT", "rename-index"),
        ],
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("failed to fetch objects from bundle URI 'clone-from/B.bundle'")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_install_failure_still_clones() {
    let fx = cln05_fx_b();
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT", "rename-index"),
        ],
    );
    super::assert_cli_success(&out, "clone after bundle install failure");
    let rev = super::run_libra_command(
        &["rev-parse", "refs/remotes/origin/topic"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&rev, "rev-parse refs/remotes/origin/topic");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), fx.topic_tip);
}

#[cfg(unix)]
fn cln05_mkfifo(path: &Path) {
    let status = std::process::Command::new("mkfifo")
        .arg(path)
        .status()
        .expect("run mkfifo");
    assert!(status.success(), "mkfifo failed");
}

#[cfg(unix)]
#[test]
fn cln05_fifo_warning() {
    let fx = cln05_fx_b();
    cln05_mkfifo(&fx.work.join("fifo"));
    let (out, timed_out) = run_libra_command_with_timeout(
        &["--json", "clone", "--bundle-uri=fifo", "clone-from", "d"],
        &fx.work,
        Duration::from_secs(60),
    );
    assert!(!timed_out, "fifo bundle-uri timed out");
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("failed to download bundle from URI 'fifo'")),
        "warnings={warnings:?}"
    );
}

#[cfg(unix)]
#[test]
fn cln05_fifo_completes() {
    let fx = cln05_fx_b();
    cln05_mkfifo(&fx.work.join("fifo"));
    let (out, timed_out) = run_libra_command_with_timeout(
        &["--json", "clone", "--bundle-uri=fifo", "clone-from", "d"],
        &fx.work,
        Duration::from_secs(60),
    );
    assert!(!timed_out, "fifo bundle-uri must complete within 60s");
    super::assert_cli_success(&out, "cln05_fifo_completes");
}

#[test]
fn cln05_redacted_human_stdout() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted human");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret"));
}

#[test]
fn cln05_redacted_human_stderr() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted human");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
}

#[test]
fn cln05_redacted_json_stdout() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted json");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret"));
}

#[test]
fn cln05_redacted_json_stderr() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted json");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
}

#[test]
fn cln05_redacted_machine_stdout() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--machine",
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted machine");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret"));
}

#[test]
fn cln05_redacted_machine_stderr() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--machine",
            "clone",
            "--bundle-uri=https://user:secret@127.0.0.1:9/x.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "redacted machine");
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret"));
}

fn cln05_run_incomplete_clone(
    fx: &Cln05FxB,
    branch: &str,
    no_tags: bool,
    bundle: &str,
    envs: &[(&str, &str)],
) -> std::process::Output {
    let bundle_arg = format!("--bundle-uri=clone-from/{bundle}");
    let branch_arg = format!("--branch={branch}");
    let mut args = vec![
        "--json",
        "clone",
        "--bare",
        "--no-local",
        "--single-branch",
        &branch_arg,
    ];
    if no_tags {
        args.push("--no-tags");
    }
    args.push(&bundle_arg);
    args.push("clone-from");
    args.push("d.git");
    cln05_run_env(&args, &fx.work, envs)
}

#[test]
fn cln05_noparent_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "noparent.bundle", &[]);
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_noparent_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "noparent.bundle", &[]);
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains(
                "bundle from URI 'clone-from/noparent.bundle' is incomplete and was not applied",
            )
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_noparent_pack_removed() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "noparent.bundle", &[]);
    super::assert_cli_success(&out, "noparent clone");
    let pack_dir = fx.work.join("d.git/objects/pack");
    if pack_dir.exists() {
        for entry in std::fs::read_dir(&pack_dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().to_string();
            assert!(
                !((name.ends_with(".pack") || name.ends_with(".idx"))
                    && name.contains(&fx.noparent_trailer)),
                "noparent pack/idx should have been removed: {name}"
            );
        }
    }
}

#[test]
fn cln05_noparent_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "noparent.bundle", &[]);
    super::assert_cli_success(&out, "noparent clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after noparent");
}

#[test]
fn cln05_noparent_parent_present() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "noparent.bundle", &[]);
    super::assert_cli_success(&out, "noparent clone");
    let ty = super::run_libra_command(&["cat-file", "-t", &fx.a_tip], &fx.work.join("d.git"));
    super::assert_cli_success(&ty, "cat-file -t A");
    assert_eq!(String::from_utf8_lossy(&ty.stdout).trim(), "commit");
}

#[test]
fn cln05_noblob_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", true, "noblob.bundle", &[]);
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_noblob_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", true, "noblob.bundle", &[]);
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains(
                "bundle from URI 'clone-from/noblob.bundle' is incomplete and was not applied",
            )
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_noblob_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", true, "noblob.bundle", &[]);
    super::assert_cli_success(&out, "noblob clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after noblob");
}

#[test]
fn cln05_noblob_blob_content() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", true, "noblob.bundle", &[]);
    super::assert_cli_success(&out, "noblob clone");
    let blob =
        super::run_libra_command(&["cat-file", "-p", &fx.a_blob_oid], &fx.work.join("d.git"));
    super::assert_cli_success(&blob, "cat-file -p A.t");
    assert_eq!(blob.stdout, b"A\n");
}

#[test]
fn cln05_taghead_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", false, "taghead.bundle", &[]);
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_taghead_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", false, "taghead.bundle", &[]);
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains(
                "bundle from URI 'clone-from/taghead.bundle' is incomplete and was not applied",
            )
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_taghead_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", false, "taghead.bundle", &[]);
    super::assert_cli_success(&out, "taghead clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after taghead");
}

#[test]
fn cln05_taghead_no_dangling_tag() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "atip", false, "taghead.bundle", &[]);
    super::assert_cli_success(&out, "taghead clone");
    let rev = super::run_libra_command(
        &["rev-parse", "--verify", "refs/tags/vB"],
        &fx.work.join("d.git"),
    );
    assert!(!rev.status.success(), "refs/tags/vB should not exist");
}

#[test]
fn cln05_budget_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(
        &fx,
        "topic",
        true,
        "B.bundle",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_VERIFY_BUDGET", "1"),
        ],
    );
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_budget_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(
        &fx,
        "topic",
        true,
        "B.bundle",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_VERIFY_BUDGET", "1"),
        ],
    );
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains("bundle from URI 'clone-from/B.bundle' is incomplete and was not applied")
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_budget_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(
        &fx,
        "topic",
        true,
        "B.bundle",
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_BUNDLE_VERIFY_BUDGET", "1"),
        ],
    );
    super::assert_cli_success(&out, "budget clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after budget");
}

#[test]
fn cln05_unadvertised_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "unadvertised.bundle", &[]);
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_unadvertised_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "unadvertised.bundle", &[]);
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains(
                "bundle from URI 'clone-from/unadvertised.bundle' is incomplete and was not applied",
            )
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_unadvertised_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "unadvertised.bundle", &[]);
    super::assert_cli_success(&out, "unadvertised clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after unadvertised");
}

#[test]
fn cln05_wrongtype_applied() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "wrongtype.bundle", &[]);
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln05_wrongtype_warning() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "wrongtype.bundle", &[]);
    let json = cln05_parse_json(&out);
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.iter().any(|w| {
            w.contains(
                "bundle from URI 'clone-from/wrongtype.bundle' is incomplete and was not applied",
            )
        }),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln05_wrongtype_connected() {
    let fx = cln05_fx_b();
    let out = cln05_run_incomplete_clone(&fx, "topic", true, "wrongtype.bundle", &[]);
    super::assert_cli_success(&out, "wrongtype clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after wrongtype");
}

// ---------------------------------------------------------------------------
// Issue #530 CLN-06: `--bundle-uri` bundle list (21 integration gates)
// ---------------------------------------------------------------------------

fn cln06_fx_b() -> Cln05FxB {
    let fx = cln05_fx_b();
    let cf = &fx.clone_from;
    let home = &fx.home;

    let a_tree = cln02_git(cf, home, &["rev-parse", "A^{tree}"]);
    let vb_oid = cln02_git(cf, home, &["rev-parse", "refs/tags/vB"]);

    // fromA.bundle (prereq A, pack.window=0 so it is non-thin)
    cln02_git(cf, home, &["checkout", "-qb", "fromA", "A"]);
    std::fs::write(cf.join("x.t"), "x\n").unwrap();
    cln02_git(cf, home, &["add", "x.t"]);
    cln02_git(cf, home, &["commit", "-qm", "x"]);
    let from_a_tip = cln02_git(cf, home, &["rev-parse", "fromA"]);
    let from_a_tree = cln02_git(cf, home, &["rev-parse", "fromA^{tree}"]);
    let x_blob_oid = cln02_git(cf, home, &["rev-parse", "fromA:x.t"]);
    cln02_git(
        cf,
        home,
        &[
            "-c",
            "pack.window=0",
            "bundle",
            "create",
            "fromA.bundle",
            "A..fromA",
        ],
    );
    cln02_git(cf, home, &["checkout", "-q", "merge"]);

    // onB.bundle (prereq B, pack.window=0 so it is non-thin)
    cln02_git(cf, home, &["checkout", "-qb", "onB", "B"]);
    std::fs::write(cf.join("c.t"), "c\n").unwrap();
    cln02_git(cf, home, &["add", "c.t"]);
    cln02_git(cf, home, &["commit", "-qm", "c"]);
    cln02_git(
        cf,
        home,
        &[
            "-c",
            "pack.window=0",
            "bundle",
            "create",
            "onB.bundle",
            "B..onB",
        ],
    );
    cln02_git(cf, home, &["checkout", "-q", "merge"]);

    // mixed.bundle: same pack as unadvertised.bundle (A + A_tree + A.t + vB),
    // advertising both refs/heads/topic and refs/tags/vB.
    let mixed_pack = cln05_pack_objects(cf, home, &[&fx.a_tip, &a_tree, &fx.a_blob_oid, &vb_oid]);
    cln05_write_bundle(
        &cf.join("mixed.bundle"),
        &[(&fx.a_tip, "refs/heads/topic"), (&vb_oid, "refs/tags/vB")],
        &mixed_pack,
    );

    // ya.bundle: head fromA, no prerequisite header, pack contains fromA + tree
    // + A.t + x.t (missing parent commit A).
    let ya_pack = cln05_pack_objects(
        cf,
        home,
        &[&from_a_tip, &from_a_tree, &fx.a_blob_oid, &x_blob_oid],
    );
    cln05_write_bundle(
        &cf.join("ya.bundle"),
        &[(&from_a_tip, "refs/heads/fromA")],
        &ya_pack,
    );

    fx
}

fn cln06_applied_names(json: &serde_json::Value) -> std::collections::BTreeSet<String> {
    json["data"]["bundle_uri"]["applied"]
        .as_array()
        .expect("data.bundle_uri.applied array")
        .iter()
        .map(|entry| {
            entry["name"]
                .as_str()
                .expect("applied entry name")
                .to_string()
        })
        .collect()
}

fn cln06_name_set(names: &[&str]) -> std::collections::BTreeSet<String> {
    names.iter().map(|s| (*s).to_string()).collect()
}

fn cln06_write_list(fx: &Cln05FxB, filename: &str, content: &str) -> std::path::PathBuf {
    let path = fx.work.join(filename);
    std::fs::write(&path, content).expect("write bundle list");
    path
}

fn cln06_clone_with_list(fx: &Cln05FxB, bundle_uri_arg: &str, dest: &str) -> std::process::Output {
    let uri_flag = format!("--bundle-uri={bundle_uri_arg}");
    super::run_libra_command(
        &["--json", "clone", &uri_flag, "clone-from", dest],
        &fx.work,
    )
}

#[test]
fn cln06_all_file_url() {
    let fx = cln06_fx_b();
    let cf = path_to_file_uri(&fx.clone_from);
    let list_path = cln06_write_list(
        &fx,
        "list-all-file.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = all\n\
             [bundle \"bundle-1\"]\n\turi = {cf}/bundle-1.bundle\n\
             [bundle \"bundle-2\"]\n\turi = {cf}/bundle-2.bundle\n"
        ),
    );
    let uri = path_to_file_uri(&list_path);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &uri, "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"])
    );
}

#[test]
fn cln06_all_relative_out_of_order() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-rel.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"bundle-2\"]\n\turi = clone-from/bundle-2.bundle\n\
         [bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-rel.cfg", "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"])
    );
}

#[test]
fn cln06_interior_prerequisite() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-interior.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"fromA\"]\n\turi = clone-from/fromA.bundle\n\
         [bundle \"B\"]\n\turi = clone-from/B.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-interior.cfg", "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/fromA", "refs/heads/topic"])
    );
}

fn cln06_some_missing_list(fx: &Cln05FxB) -> String {
    let cf = path_to_file_uri(&fx.clone_from);
    cln06_write_list(
        fx,
        "list-some-missing.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = all\n\
             [bundle \"bundle-0\"]\n\turi = {cf}/bundle-0.bundle\n\
             [bundle \"bundle-1\"]\n\turi = {cf}/bundle-1.bundle\n\
             [bundle \"bundle-2\"]\n\turi = {cf}/bundle-2.bundle\n\
             [bundle \"bundle-5\"]\n\turi = {cf}/bundle-5.bundle\n"
        ),
    );
    "list-some-missing.cfg".to_string()
}

#[test]
fn cln06_all_some_missing_applied() {
    let fx = cln06_fx_b();
    let list = cln06_some_missing_list(&fx);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &list, "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"])
    );
}

#[test]
fn cln06_all_some_missing_warning() {
    let fx = cln06_fx_b();
    let list = cln06_some_missing_list(&fx);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &list, "dst"));
    let warnings = cln05_warnings(&json);
    let expected = format!(
        "failed to download bundle from URI '{}'",
        path_to_file_uri(&fx.clone_from.join("bundle-0.bundle"))
    );
    assert!(
        warnings.iter().any(|w| w.contains(&expected)),
        "expected {expected:?} in warnings={warnings:?}"
    );
}

fn cln06_thin_list(fx: &Cln05FxB) -> String {
    let cf = path_to_file_uri(&fx.clone_from);
    cln06_write_list(
        fx,
        "list-thin.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = all\n\
             [bundle \"bundle-1\"]\n\turi = {cf}/bundle-1.bundle\n\
             [bundle \"bundle-2\"]\n\turi = {cf}/bundle-2.bundle\n\
             [bundle \"bundle-3\"]\n\turi = {cf}/bundle-3.bundle\n\
             [bundle \"bundle-4\"]\n\turi = {cf}/bundle-4.bundle\n"
        ),
    );
    "list-thin.cfg".to_string()
}

#[test]
fn cln06_thin_bundle_completed_applied() {
    let fx = cln06_fx_b();
    let list = cln06_thin_list(&fx);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &list, "dst"));
    // CFP-01 / DEFER-CLN-07: thin bundle-4 (`refs/heads/merge`) is now completed
    // against already-installed prerequisites from bundle-1..3 and applied cleanly.
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&[
            "refs/heads/base",
            "refs/heads/left",
            "refs/heads/merge",
            "refs/heads/right",
        ])
    );
}

#[test]
fn cln06_thin_bundle_completed_no_warning() {
    let fx = cln06_fx_b();
    let list = cln06_thin_list(&fx);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &list, "dst"));
    let warnings = cln05_warnings(&json);
    assert!(
        warnings.is_empty(),
        "CFP-01 / DEFER-CLN-07: completing thin bundle-4 must produce no warnings, got: {warnings:?}"
    );
}

#[test]
fn cln06_all_all_missing() {
    let fx = cln06_fx_b();
    let cf = path_to_file_uri(&fx.clone_from);
    cln06_write_list(
        &fx,
        "list-all-missing.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = all\n\
             [bundle \"bundle-0\"]\n\turi = {cf}/bundle-0.bundle\n\
             [bundle \"bundle-5\"]\n\turi = {cf}/bundle-5.bundle\n"
        ),
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-all-missing.cfg", "dst"));
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln06_any_mode() {
    let fx = cln06_fx_b();
    let cf = path_to_file_uri(&fx.clone_from);
    cln06_write_list(
        &fx,
        "list-any.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = any\n\
             [bundle \"bundle-0\"]\n\turi = {cf}/bundle-0.bundle\n\
             [bundle \"bundle-1\"]\n\turi = {cf}/bundle-1.bundle\n\
             [bundle \"bundle-5\"]\n\turi = {cf}/bundle-5.bundle\n"
        ),
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-any.cfg", "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base"])
    );
}

#[test]
fn cln06_any_mode_skips_unapplicable() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-any-skip.cfg",
        "[bundle]\n\tversion = 1\n\tmode = any\n\
         [bundle \"bundle-2\"]\n\turi = clone-from/bundle-2.bundle\n\
         [bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-any-skip.cfg", "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base"])
    );
}

fn cln06_run_bare_list_clone(
    fx: &Cln05FxB,
    branch: &str,
    list_name: &str,
    list_content: &str,
) -> std::process::Output {
    cln06_write_list(fx, list_name, list_content);
    let uri_flag = format!("--bundle-uri={list_name}");
    let branch_flag = format!("--branch={branch}");
    super::run_libra_command(
        &[
            "--json",
            "clone",
            "--bare",
            "--no-local",
            "--single-branch",
            &branch_flag,
            "--no-tags",
            &uri_flag,
            "clone-from",
            "d.git",
        ],
        &fx.work,
    )
}

#[test]
fn cln06_chain_after_incomplete_applied() {
    let fx = cln06_fx_b();
    let out = cln06_run_bare_list_clone(
        &fx,
        "onB",
        "list-chain-incomplete.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"noparent\"]\n\turi = clone-from/noparent.bundle\n\
         [bundle \"onB\"]\n\turi = clone-from/onB.bundle\n",
    );
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln06_chain_after_incomplete_connected() {
    let fx = cln06_fx_b();
    let out = cln06_run_bare_list_clone(
        &fx,
        "onB",
        "list-chain-incomplete.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"noparent\"]\n\turi = clone-from/noparent.bundle\n\
         [bundle \"onB\"]\n\turi = clone-from/onB.bundle\n",
    );
    super::assert_cli_success(&out, "chain after incomplete clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after chain incomplete");
}

#[test]
fn cln06_removed_objects_not_reused_applied() {
    let fx = cln06_fx_b();
    let out = cln06_run_bare_list_clone(
        &fx,
        "fromA",
        "list-removed.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"mixed\"]\n\turi = clone-from/mixed.bundle\n\
         [bundle \"ya\"]\n\turi = clone-from/ya.bundle\n",
    );
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["bundle_uri"]["applied"], serde_json::json!([]));
}

#[test]
fn cln06_removed_objects_not_reused_connected() {
    let fx = cln06_fx_b();
    let out = cln06_run_bare_list_clone(
        &fx,
        "fromA",
        "list-removed.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"mixed\"]\n\turi = clone-from/mixed.bundle\n\
         [bundle \"ya\"]\n\turi = clone-from/ya.bundle\n",
    );
    super::assert_cli_success(&out, "removed objects not reused clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d.git"));
    super::assert_cli_success(&fsck, "fsck after removed objects");
}

#[test]
fn cln06_later_supplier_applied() {
    let fx = cln06_fx_b();
    let out = cln06_run_bare_list_clone(
        &fx,
        "topic",
        "list-later-supplier.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"noparent\"]\n\turi = clone-from/noparent.bundle\n\
         [bundle \"A\"]\n\turi = clone-from/A.bundle\n",
    );
    let json = cln05_parse_json(&out);
    assert_eq!(
        json["data"]["bundle_uri"]["applied"],
        serde_json::json!([{"name": "refs/heads/topic", "oid": fx.a_tip}])
    );
}

fn cln06_creation_token_list(fx: &Cln05FxB) -> String {
    let cf = path_to_file_uri(&fx.clone_from);
    cln06_write_list(
        fx,
        "list-token.cfg",
        &format!(
            "[bundle]\n\tversion = 1\n\tmode = all\n\theuristic = creationToken\n\
             [bundle \"bundle-1\"]\n\turi = {cf}/bundle-1.bundle\n\tcreationToken = 1\n\
             [bundle \"bundle-2\"]\n\turi = {cf}/bundle-2.bundle\n\tcreationToken = 2\n"
        ),
    );
    "list-token.cfg".to_string()
}

#[test]
fn cln06_creation_token() {
    let fx = cln06_fx_b();
    let list = cln06_creation_token_list(&fx);
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, &list, "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"])
    );
}

#[test]
fn cln06_creation_token_persists_config() {
    let fx = cln06_fx_b();
    let list = cln06_creation_token_list(&fx);
    let out = cln06_clone_with_list(&fx, &list, "dst");
    super::assert_cli_success(&out, "creationToken clone");
    // CFP-01 / DEFER-CLN-04: creationToken lists persist `fetch.bundleURI` and
    // `fetch.bundleCreationToken` to the cloned repo config.
    let cfg_uri =
        super::run_libra_command(&["config", "get", "fetch.bundleURI"], &fx.work.join("dst"));
    super::assert_cli_success(&cfg_uri, "config get fetch.bundleURI");
    assert!(
        String::from_utf8_lossy(&cfg_uri.stdout)
            .trim()
            .ends_with("list-token.cfg"),
        "unexpected fetch.bundleURI: {}",
        String::from_utf8_lossy(&cfg_uri.stdout)
    );
    let cfg_tok = super::run_libra_command(
        &["config", "get", "fetch.bundleCreationToken"],
        &fx.work.join("dst"),
    );
    super::assert_cli_success(&cfg_tok, "config get fetch.bundleCreationToken");
    assert_eq!(String::from_utf8_lossy(&cfg_tok.stdout).trim(), "2");
}

#[test]
fn cln06_defaults() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-defaults.cfg",
        "[bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n\
         [bundle \"bundle-2\"]\n\turi = clone-from/bundle-2.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-defaults.cfg", "dst"));
    assert_eq!(
        cln06_applied_names(&json),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"])
    );
}

#[test]
fn cln06_version_2_invalid() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-v2.cfg",
        "[bundle]\n\tversion = 2\n\tmode = all\n\
         [bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-v2.cfg", "dst"));
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("file at URI 'list-v2.cfg' is not a bundle or bundle list")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln06_bad_mode_invalid() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-bad-mode.cfg",
        "[bundle]\n\tversion = 1\n\tmode = some\n\
         [bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-bad-mode.cfg", "dst"));
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("file at URI 'list-bad-mode.cfg' is not a bundle or bundle list")),
        "warnings={warnings:?}"
    );
}

#[test]
fn cln06_bad_line_invalid() {
    let fx = cln06_fx_b();
    cln06_write_list(
        &fx,
        "list-bad-line.cfg",
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         this is not config\n\
         [bundle \"bundle-1\"]\n\turi = clone-from/bundle-1.bundle\n",
    );
    let json = cln05_parse_json(&cln06_clone_with_list(&fx, "list-bad-line.cfg", "dst"));
    let warnings = cln05_warnings(&json);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("file at URI 'list-bad-line.cfg' is not a bundle or bundle list")),
        "warnings={warnings:?}"
    );
}

// ---------------------------------------------------------------------------
// CLN-07: bundle tip participates in fetch negotiation (11 integration gates)
// ---------------------------------------------------------------------------

#[test]
fn cln07_all_wanted_in_bundle_fetches_nothing() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--no-tags",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_all_wanted_in_bundle_fetches_nothing");
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["objects_fetched"].as_u64(), Some(0));
}

#[test]
fn cln07_bundle_list_all_wanted_fetches_nothing() {
    let fx = cln06_fx_b();
    let list_name = cln06_creation_token_list(&fx);
    let list_uri = path_to_file_uri(&fx.work.join(&list_name));
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=left",
            "--no-tags",
            &format!("--bundle-uri={list_uri}"),
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_bundle_list_all_wanted_fetches_nothing");
    let json = cln05_parse_json(&out);
    assert_eq!(json["data"]["objects_fetched"].as_u64(), Some(0));
}

#[test]
fn cln07_refs_updated_without_pack() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--no-tags",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_refs_updated_without_pack");
    let rev = super::run_libra_command(
        &["rev-parse", "refs/remotes/origin/topic"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&rev, "rev-parse refs/remotes/origin/topic");
    assert_eq!(String::from_utf8_lossy(&rev.stdout).trim(), fx.topic_tip);
}

#[test]
fn cln07_clone_is_connected() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--no-tags",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_clone_is_connected clone");
    let fsck = super::run_libra_command(&["fsck"], &fx.work.join("d"));
    super::assert_cli_success(&fsck, "cln07_clone_is_connected fsck");
}

#[test]
fn cln07_partial_bundle_reduces_transfer() {
    let fx = cln05_fx_b();
    let with_bundle = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--bundle-uri=clone-from/A.bundle",
            "clone-from",
            "d_bundle",
        ],
        &fx.work,
    );
    super::assert_cli_success(
        &with_bundle,
        "cln07_partial_bundle_reduces_transfer with bundle",
    );
    let without_bundle = super::run_libra_command(
        &["--json", "clone", "--no-local", "clone-from", "d_plain"],
        &fx.work,
    );
    super::assert_cli_success(
        &without_bundle,
        "cln07_partial_bundle_reduces_transfer without bundle",
    );
    let with_count = cln05_parse_json(&with_bundle)["data"]["objects_fetched"]
        .as_u64()
        .expect("objects_fetched with bundle");
    let without_count = cln05_parse_json(&without_bundle)["data"]["objects_fetched"]
        .as_u64()
        .expect("objects_fetched without bundle");
    assert!(
        with_count < without_count,
        "partial bundle objects_fetched ({with_count}) must be strictly less than plain clone ({without_count})"
    );
}

#[test]
fn cln07_annotated_tag_outside_complete_bundle() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_annotated_tag_outside_complete_bundle clone");
    let cat = super::run_libra_command(&["cat-file", "-t", "vB"], &fx.work.join("d"));
    super::assert_cli_success(&cat, "cln07_annotated_tag_outside_complete_bundle cat-file");
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "tag");
}

#[test]
fn cln07_annotated_tag_outside_partial_bundle() {
    let fx = cln05_fx_b();
    let out = super::run_libra_command(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--bundle-uri=clone-from/A.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln07_annotated_tag_outside_partial_bundle clone");
    let cat = super::run_libra_command(&["cat-file", "-t", "vB"], &fx.work.join("d"));
    super::assert_cli_success(&cat, "cln07_annotated_tag_outside_partial_bundle cat-file");
    assert_eq!(String::from_utf8_lossy(&cat.stdout).trim(), "tag");
}

#[test]
fn cln07_complete_has_have() {
    let fx = cln05_fx_b();
    let log_path = fx._root.path().join("neg-have.log");
    let log_str = log_path.to_str().expect("utf8 log path");
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--no-tags",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_FETCH_NEGOTIATION_LOG", log_str),
        ],
    );
    super::assert_cli_success(&out, "cln07_complete_has_have");
    let log = std::fs::read_to_string(&log_path).expect("read negotiation log");
    let expected = format!("have {}", fx.b_tip);
    assert!(
        log.lines().any(|line| line == expected),
        "expected '{expected}' in negotiation log:\n{log}"
    );
}

#[test]
fn cln07_complete_skips_transport() {
    let fx = cln05_fx_b();
    let log_path = fx._root.path().join("neg-skip.log");
    let log_str = log_path.to_str().expect("utf8 log path");
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--no-tags",
            "--bundle-uri=clone-from/B.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_FETCH_NEGOTIATION_LOG", log_str),
        ],
    );
    super::assert_cli_success(&out, "cln07_complete_skips_transport");
    let log = std::fs::read_to_string(&log_path).expect("read negotiation log");
    assert!(
        !log.lines().any(|line| line == "fetch_objects"),
        "expected no fetch_objects call in negotiation log:\n{log}"
    );
}

#[test]
fn cln07_empty_want_tags() {
    let fx = cln05_fx_b();
    let log_path = fx._root.path().join("neg-empty-tags.log");
    let log_str = log_path.to_str().expect("utf8 log path");
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--bundle-uri=clone-from/Bv.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_FETCH_NEGOTIATION_LOG", log_str),
        ],
    );
    super::assert_cli_success(&out, "cln07_empty_want_tags clone");
    let refs = super::run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/tags"],
        &fx.work.join("d"),
    );
    super::assert_cli_success(&refs, "cln07_empty_want_tags for-each-ref");
    let actual: std::collections::BTreeSet<String> = String::from_utf8_lossy(&refs.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect();
    let expected: std::collections::BTreeSet<String> =
        ["refs/tags/A", "refs/tags/B", "refs/tags/vB"]
            .into_iter()
            .map(str::to_string)
            .collect();
    assert_eq!(actual, expected);
}

#[test]
fn cln07_empty_want_skips_transport() {
    let fx = cln05_fx_b();
    let log_path = fx._root.path().join("neg-empty-skip.log");
    let log_str = log_path.to_str().expect("utf8 log path");
    let out = cln05_run_env(
        &[
            "--json",
            "clone",
            "--no-local",
            "--single-branch",
            "--branch=topic",
            "--bundle-uri=clone-from/Bv.bundle",
            "clone-from",
            "d",
        ],
        &fx.work,
        &[
            ("LIBRA_TEST", "1"),
            ("LIBRA_TEST_FETCH_NEGOTIATION_LOG", log_str),
        ],
    );
    super::assert_cli_success(&out, "cln07_empty_want_skips_transport");
    let log = std::fs::read_to_string(&log_path).expect("read negotiation log");
    assert!(
        !log.lines().any(|line| line == "fetch_objects"),
        "expected no fetch_objects call in negotiation log:\n{log}"
    );
}

// ---------------------------------------------------------------------------
// GAW-04 (#552): `--recurse-submodules` / `--recursive` now supported
// (superseding CLN-08 D1/D4 refusal gates).
// ---------------------------------------------------------------------------

#[test]
fn cln08_recurse_submodules_flags_accepted() {
    for (label, argv) in [
        ("recurse", vec!["clone", "--recurse-submodules", "src", "d"]),
        (
            "recurse_pathspec",
            vec!["clone", "--recurse-submodules=sub", "src", "d"],
        ),
        ("recursive", vec!["clone", "--recursive", "src", "d"]),
        (
            "recursive_pathspec",
            vec!["clone", "--recursive=sub", "src", "d"],
        ),
        (
            "last_positive_wins",
            vec![
                "clone",
                "--no-recurse-submodules",
                "--recurse-submodules",
                "src",
                "d",
            ],
        ),
    ] {
        let fx = cln02_fx_t();
        let out = super::run_libra_command(&argv, &fx.work);
        super::assert_cli_success(&out, label);
        assert!(
            fx.work.join("d").join(".libra").exists(),
            "{label}: destination repo must be cloned"
        );
    }
}

#[test]
fn cln08_no_recurse_accepted() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "--no-recurse-submodules", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "cln08_no_recurse_accepted");
}

#[test]
fn cln08_no_recursive_accepted() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(&["clone", "--no-recursive", "src", "d"], &fx.work);
    super::assert_cli_success(&out, "cln08_no_recursive_accepted");
}

#[test]
fn cln08_last_negative_wins() {
    let fx = cln02_fx_t();
    let out = super::run_libra_command(
        &[
            "clone",
            "--recurse-submodules",
            "--no-recurse-submodules",
            "src",
            "d",
        ],
        &fx.work,
    );
    super::assert_cli_success(&out, "cln08_last_negative_wins");
}

// ---------------------------------------------------------------------------
// URM-05: clone setup remote HEAD error propagation (zero writes on corrupt)
// ---------------------------------------------------------------------------

#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn urm05_corrupt_remote_head_error() {
    use libra::{
        internal::{branch::Branch, config::RemoteConfig},
        utils::error::StableErrorCode,
    };
    use sea_orm::{ConnectionTrait, Database, Statement};

    let remote_cfg = RemoteConfig {
        name: "origin".to_string(),
        url: "https://example.com/repo.git".to_string(),
    };
    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];

    // Helper: create a committed SQLite repo and return (tempdir, commit_oid).
    let init_sqlite_seed = || {
        let dir = tempdir().expect("tempdir");
        let p = dir.path();
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["init", "--vault=false"], p, &sqlite_env),
            "init sqlite seed",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(
                &["config", "user.name", "A U Thor"],
                p,
                &sqlite_env,
            ),
            "config name",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(
                &["config", "user.email", "author@example.com"],
                p,
                &sqlite_env,
            ),
            "config email",
        );
        fs::write(p.join("f.txt"), "hello\n").expect("write f.txt");
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["add", "f.txt"], p, &sqlite_env),
            "add f.txt",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["commit", "-m", "initial"], p, &sqlite_env),
            "commit",
        );
        let oid = String::from_utf8_lossy(
            &super::run_libra_command_with_env(&["rev-parse", "HEAD"], p, &sqlite_env).stdout,
        )
        .trim()
        .to_string();
        (dir, oid)
    };

    let exec_sql = |repo_path: &Path, sql: &str| {
        let url = format!(
            "sqlite://{}?mode=rw",
            repo_path.join(".libra").join("libra.db").display()
        );
        let sql_owned = sql.to_string();
        async move {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite");
            db.execute_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                sql_owned,
            ))
            .await
            .expect("exec sql");
            db.close().await.ok();
        }
    };

    let query_sqlite_snapshot = |repo_path: &Path| {
        let url = format!(
            "sqlite://{}?mode=ro",
            repo_path.join(".libra").join("libra.db").display()
        );
        async move {
            let mut opts = sea_orm::ConnectOptions::new(url);
            opts.sqlx_logging(false);
            let db = Database::connect(opts).await.expect("connect sqlite ro");
            let heads = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, COALESCE(name,''), kind, COALESCE(`commit`,''), COALESCE(remote,'') \
                     FROM reference WHERE kind = 'Head' ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query heads");
            let branches = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, COALESCE(name,''), kind, COALESCE(`commit`,''), COALESCE(remote,'') \
                     FROM reference WHERE kind = 'Branch' ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query branches");
            let reflogs = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT id, ref_name, old_oid, new_oid, action FROM reflog ORDER BY id"
                        .to_string(),
                ))
                .await
                .expect("query reflogs");
            let fmt_refs = |rows: Vec<sea_orm::QueryResult>| -> Vec<String> {
                rows.into_iter()
                    .map(|r| {
                        let id: i64 = r.try_get_by_index(0).unwrap_or_default();
                        let n: String = r.try_get_by_index(1).unwrap_or_default();
                        let k: String = r.try_get_by_index(2).unwrap_or_default();
                        let c: String = r.try_get_by_index(3).unwrap_or_default();
                        let rm: String = r.try_get_by_index(4).unwrap_or_default();
                        format!("{id}|{n}|{k}|{c}|{rm}")
                    })
                    .collect()
            };
            let fmt_logs = |rows: Vec<sea_orm::QueryResult>| -> Vec<String> {
                rows.into_iter()
                    .map(|r| {
                        let id: i64 = r.try_get_by_index(0).unwrap_or_default();
                        let rn: String = r.try_get_by_index(1).unwrap_or_default();
                        let oo: String = r.try_get_by_index(2).unwrap_or_default();
                        let no: String = r.try_get_by_index(3).unwrap_or_default();
                        let ac: String = r.try_get_by_index(4).unwrap_or_default();
                        format!("{id}|{rn}|{oo}|{no}|{ac}")
                    })
                    .collect()
            };
            db.close().await.ok();
            (fmt_refs(heads), fmt_refs(branches), fmt_logs(reflogs))
        }
    };

    // --- 1. Corrupt remote HEAD on SQLite: actionable error, zero writes ---
    {
        let (dir, oid) = init_sqlite_seed();
        let p = dir.path();
        exec_sql(
            p,
            &format!(
                "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) \
                 VALUES ('refs/remotes/origin/main', 'Branch', '{oid}', 'origin')"
            ),
        )
        .await;
        exec_sql(
            p,
            &format!(
                "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) \
                 VALUES ('refs/remotes/origin/dev', 'Branch', '{oid}', 'origin')"
            ),
        )
        .await;
        exec_sql(
            p,
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) \
             VALUES (NULL, 'Head', 'corrupt-secret-row-value', 'origin')",
        )
        .await;

        let (heads_before, branches_before, reflogs_before) = query_sqlite_snapshot(p).await;
        let _guard = test::ChangeDirGuard::new(p);
        let err = command::clone::setup_repository_default_for_test(
            remote_cfg.clone(),
            false,
            false,
            true,
        )
        .await
        .expect_err("corrupt remote HEAD must return an error, not panic");
        drop(_guard);

        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        let rendered = err.to_string();
        assert!(rendered.contains("remote HEAD"), "error={rendered}");
        assert!(
            !rendered.contains("libra.db") && !rendered.contains("corrupt-secret-row-value"),
            "error must not leak DB path or raw row content: {rendered}"
        );

        let (heads_after, branches_after, reflogs_after) = query_sqlite_snapshot(p).await;
        assert_eq!(
            heads_after, heads_before,
            "corrupt remote HEAD must not write HEAD"
        );
        assert_eq!(
            branches_after, branches_before,
            "corrupt remote HEAD must not write branches"
        );
        assert_eq!(
            reflogs_after, reflogs_before,
            "corrupt remote HEAD must not write reflog"
        );

        // --- 2. Normal symbolic remote HEAD preserves clone setup behavior ---
        exec_sql(
            p,
            "UPDATE reference SET `name` = 'dev', `commit` = NULL \
             WHERE `kind` = 'Head' AND `remote` = 'origin'",
        )
        .await;
        let _guard = test::ChangeDirGuard::new(p);
        let branch_name = command::clone::setup_repository_default_for_test(
            remote_cfg.clone(),
            false,
            false,
            true,
        )
        .await
        .expect("normal symbolic remote HEAD must succeed");
        assert_eq!(branch_name.as_deref(), Some("dev"));
        assert!(
            matches!(Head::current().await, Head::Branch(ref name) if name == "dev"),
            "HEAD must point to 'dev'"
        );
        assert!(
            Branch::find_branch_result("dev", None)
                .await
                .expect("find local branch dev")
                .is_some(),
            "local branch 'dev' must be created"
        );
    }

    // --- 3. Truly missing remote HEAD preserves fallback behavior ---
    {
        let (dir, oid) = init_sqlite_seed();
        let p = dir.path();
        exec_sql(
            p,
            &format!(
                "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) \
                 VALUES ('refs/remotes/origin/main', 'Branch', '{oid}', 'origin')"
            ),
        )
        .await;
        exec_sql(
            p,
            "DELETE FROM reference WHERE `kind` = 'Head' AND `remote` = 'origin'",
        )
        .await;
        let _guard = test::ChangeDirGuard::new(p);
        let branch_name = command::clone::setup_repository_default_for_test(
            remote_cfg.clone(),
            false,
            false,
            true,
        )
        .await
        .expect("missing remote HEAD must fall back to default tracked branch");
        assert_eq!(branch_name.as_deref(), Some("main"));
        assert!(
            matches!(Head::current().await, Head::Branch(ref name) if name == "main"),
            "HEAD must point to 'main'"
        );
    }

    // --- 4. Redb parity when storage-redb feature is enabled ---
    #[cfg(feature = "storage-redb")]
    {
        use libra::{
            internal::reflog::Reflog,
            storage::{
                git_store::{RefKey, RefTarget},
                runtime::open_current_git_store_read_write,
            },
        };

        let redb_env = [("LIBRA_STORAGE_BACKEND", "redb")];
        let dir = tempdir().expect("redb tempdir");
        let p = dir.path();
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["init", "--vault=false"], p, &redb_env),
            "init redb seed",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &redb_env),
            "redb config name",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(
                &["config", "user.email", "author@example.com"],
                p,
                &redb_env,
            ),
            "redb config email",
        );
        fs::write(p.join("f.txt"), "hello\n").expect("write f.txt");
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["add", "f.txt"], p, &redb_env),
            "redb add",
        );
        super::assert_cli_success(
            &super::run_libra_command_with_env(&["commit", "-m", "initial"], p, &redb_env),
            "redb commit",
        );
        let oid = String::from_utf8_lossy(
            &super::run_libra_command_with_env(&["rev-parse", "HEAD"], p, &redb_env).stdout,
        )
        .trim()
        .to_string();

        let _guard = test::ChangeDirGuard::new(p);
        {
            let store = open_current_git_store_read_write()
                .await
                .expect("open redb git store");
            let main_key = RefKey::RemoteBranch {
                remote: "origin".to_string(),
                name: "refs/remotes/origin/main".to_string(),
            };
            let dev_key = RefKey::RemoteBranch {
                remote: "origin".to_string(),
                name: "refs/remotes/origin/dev".to_string(),
            };
            let rh_key = RefKey::RemoteHead {
                remote: "origin".to_string(),
            };
            store
                .update_ref_cas(&main_key, None, Some(&RefTarget::Direct(oid.clone())), &[])
                .await
                .expect("seed origin/main");
            store
                .update_ref_cas(&dev_key, None, Some(&RefTarget::Direct(oid.clone())), &[])
                .await
                .expect("seed origin/dev");
            store
                .update_ref_cas(
                    &rh_key,
                    None,
                    Some(&RefTarget::Direct("corrupt-redb-secret".to_string())),
                    &[],
                )
                .await
                .expect("seed corrupt remote HEAD");
        }

        let head_before = format!("{:?}", Head::current().await);
        let branches_before = Branch::list_branches_result(None)
            .await
            .expect("list redb branches before");
        let reflog_before = {
            let store = libra::storage::runtime::open_current_git_store_read_only()
                .await
                .expect("open redb git store ro");
            Reflog::find_all_with_store(&*store, "HEAD")
                .await
                .unwrap_or_default()
        };

        let err = command::clone::setup_repository_default_for_test(
            remote_cfg.clone(),
            false,
            false,
            true,
        )
        .await
        .expect_err("corrupt Redb remote HEAD must return an error");
        assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        let rendered = err.to_string();
        assert!(rendered.contains("remote HEAD"), "error={rendered}");
        assert!(
            !rendered.contains("corrupt-redb-secret"),
            "error must not leak raw row content: {rendered}"
        );

        assert_eq!(format!("{:?}", Head::current().await), head_before);
        assert_eq!(
            Branch::list_branches_result(None)
                .await
                .expect("list redb branches after")
                .len(),
            branches_before.len()
        );
        let reflog_after = {
            let store = libra::storage::runtime::open_current_git_store_read_only()
                .await
                .expect("open redb git store ro");
            Reflog::find_all_with_store(&*store, "HEAD")
                .await
                .unwrap_or_default()
        };
        assert_eq!(reflog_after.len(), reflog_before.len());

        // Symbolic remote HEAD on Redb succeeds
        {
            let store = open_current_git_store_read_write()
                .await
                .expect("open redb git store");
            let rh_key = RefKey::RemoteHead {
                remote: "origin".to_string(),
            };
            let existing = store.get_ref(&rh_key).await.expect("get existing");
            store
                .update_ref_cas(
                    &rh_key,
                    existing.as_ref(),
                    Some(&RefTarget::Symbolic("dev".to_string())),
                    &[],
                )
                .await
                .expect("seed symbolic remote HEAD");
        }
        let branch_name = command::clone::setup_repository_default_for_test(
            remote_cfg.clone(),
            false,
            false,
            true,
        )
        .await
        .expect("symbolic Redb remote HEAD must succeed");
        assert_eq!(branch_name.as_deref(), Some("dev"));
        assert!(
            matches!(Head::current().await, Head::Branch(ref name) if name == "dev"),
            "Redb HEAD must point to 'dev'"
        );
    }
}

// issues/541 URM-01: clone setup fails closed on remote HEAD SELECT error with zero writes.
#[cfg(feature = "storage-sqlite")]
#[tokio::test]
async fn urm01_remote_head_select_failure() {
    use libra::internal::config::RemoteConfig;
    use sea_orm::{ConnectionTrait, Database, Statement};

    let remote_cfg = RemoteConfig {
        name: "origin".to_string(),
        url: "https://example.com/repo.git".to_string(),
    };
    let sqlite_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];

    let dir = tempdir().expect("tempdir");
    let p = dir.path();
    super::assert_cli_success(
        &super::run_libra_command_with_env(&["init", "--vault=false"], p, &sqlite_env),
        "init sqlite seed",
    );
    super::assert_cli_success(
        &super::run_libra_command_with_env(&["config", "user.name", "A U Thor"], p, &sqlite_env),
        "config name",
    );
    super::assert_cli_success(
        &super::run_libra_command_with_env(
            &["config", "user.email", "author@example.com"],
            p,
            &sqlite_env,
        ),
        "config email",
    );
    fs::write(p.join("f.txt"), "hello\n").expect("write f.txt");
    super::assert_cli_success(
        &super::run_libra_command_with_env(&["add", "f.txt"], p, &sqlite_env),
        "add f.txt",
    );
    super::assert_cli_success(
        &super::run_libra_command_with_env(
            &["commit", "-m", "initial", "--no-verify"],
            p,
            &sqlite_env,
        ),
        "commit",
    );
    let oid = String::from_utf8_lossy(
        &super::run_libra_command_with_env(&["rev-parse", "HEAD"], p, &sqlite_env).stdout,
    )
    .trim()
    .to_string();

    let url = format!(
        "sqlite://{}?mode=rw",
        p.join(".libra").join("libra.db").display()
    );
    let snapshot = || {
        let u = url.clone();
        async move {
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
        }
    };

    {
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
    }

    let before = snapshot().await;
    let _guard = test::ChangeDirGuard::new(p);
    let err = command::clone::setup_repository_default_for_test(remote_cfg, false, false, true)
        .await
        .expect_err("clone setup must fail closed on remote HEAD SELECT error");
    drop(_guard);

    assert!(
        err.to_string().contains("remote HEAD"),
        "expected remote HEAD diagnostic, got: {err}"
    );
    assert_eq!(
        snapshot().await,
        before,
        "clone setup SELECT failure must write zero refs/reflogs"
    );
}

/// CFP-12 (Issue #749 / TC-0632 & TC-0633 / `t/t5612-clone-refspec.sh#12`):
/// `clone --single-branch --mirror` and `clone --single-branch --branch side --mirror`
/// create zero `refs/remotes/origin/*` refs, mirror all `refs/*` verbatim,
/// point `HEAD` at `refs/heads/side` when `--branch side` is passed, and
/// maintain unfiltered `for-each-ref refs` equality with source after `fetch`.
#[test]
fn test_clone_mirror_single_branch_and_branch_side_tc0632_tc0633() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("root dir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "t"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);
    fs::write(src.join("a.txt"), "main1\n").expect("write a");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "main1", "--no-verify"], &src),
        "commit main1",
    );
    assert_cli_success(&run_libra_command(&["tag", "v1"], &src), "tag v1");
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "side"], &src),
        "switch -c side",
    );
    fs::write(src.join("b.txt"), "side1\n").expect("write b");
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &src), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "side1", "--no-verify"], &src),
        "commit side1",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "switch back to main",
    );

    let src_refs =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs"], &src).stdout)
            .into_owned();

    // TC-0632: `clone --single-branch --mirror . dir_mirror`
    let dir_mirror = root.path().join("dir_mirror");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                "--mirror",
                ".",
                dir_mirror.to_str().expect("dir_mirror"),
            ],
            &src,
        ),
        "clone --single-branch --mirror",
    );
    let head_mir = run_libra_command(&["symbolic-ref", "HEAD"], &dir_mirror);
    assert_cli_success(&head_mir, "symbolic-ref HEAD in dir_mirror");
    assert_eq!(
        String::from_utf8_lossy(&head_mir.stdout).trim(),
        "refs/heads/main"
    );
    assert_cli_success(
        &run_libra_command(&["fetch"], &dir_mirror),
        "fetch dir_mirror",
    );
    let mir_refs =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs"], &dir_mirror).stdout)
            .into_owned();
    assert_eq!(mir_refs, src_refs, "TC-0632: mirror refs match source");

    // TC-0633: `clone --single-branch --branch side --mirror . dir_mirror_side`
    let dir_mirror_side = root.path().join("dir_mirror_side");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                "--branch",
                "side",
                "--mirror",
                ".",
                dir_mirror_side.to_str().expect("dir_mirror_side"),
            ],
            &src,
        ),
        "clone --single-branch --branch side --mirror",
    );
    let head_side = run_libra_command(&["symbolic-ref", "HEAD"], &dir_mirror_side);
    assert_cli_success(&head_side, "symbolic-ref HEAD in dir_mirror_side");
    assert_eq!(
        String::from_utf8_lossy(&head_side.stdout).trim(),
        "refs/heads/side",
        "TC-0633 AC1: HEAD must point to refs/heads/side"
    );
    let side_refs_initial = String::from_utf8_lossy(
        &run_libra_command(&["for-each-ref", "refs"], &dir_mirror_side).stdout,
    )
    .into_owned();
    assert!(
        !side_refs_initial.contains("refs/remotes/"),
        "TC-0633 AC1: no refs/remotes/origin/* may be created:\n{side_refs_initial}"
    );
    assert_eq!(
        side_refs_initial, src_refs,
        "TC-0633 AC1: initial mirror refs match source verbatim"
    );
    assert_cli_success(
        &run_libra_command(&["fetch"], &dir_mirror_side),
        "TC-0633 AC2: argumentless fetch succeeds",
    );
    let side_refs_after = String::from_utf8_lossy(
        &run_libra_command(&["for-each-ref", "refs"], &dir_mirror_side).stdout,
    )
    .into_owned();
    assert_eq!(
        side_refs_after, src_refs,
        "TC-0633 AC2: for-each-ref refs equals source byte-for-byte after fetch"
    );
}

/// CFP-15 (Issue #752 / TC-0674 / `t/t5611-clone-config.sh#8`):
/// `clone --origin=upstream -c "remote.upstream.fetch=+refs/grab/*:refs/grab/*"
/// -c "remote.origin.fetch=+refs/leave/*:refs/leave/*" . child` applies the
/// matching `-c remote.upstream.fetch` override alongside the default mapping
/// during the initial clone fetch and ignores non-matching `remote.origin.fetch`.
#[test]
fn test_clone_c_remote_fetch_override_initial_fetch_tc0674() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("root dir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "t"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);
    fs::write(src.join("f.txt"), "hello\n").expect("write f");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    // Create custom refs `refs/grab/it` and `refs/leave/it` inside the Libra source.
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "+refs/heads/main:refs/grab/it"], &src),
        "create refs/grab/it",
    );
    assert_cli_success(
        &run_libra_command(&["fetch", ".", "+refs/heads/main:refs/leave/it"], &src),
        "create refs/leave/it",
    );

    let child = root.path().join("child");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--origin=upstream",
                "-c",
                "remote.upstream.fetch=+refs/grab/*:refs/grab/*",
                "-c",
                "remote.origin.fetch=+refs/leave/*:refs/leave/*",
                ".",
                child.to_str().expect("child"),
            ],
            &src,
        ),
        "TC-0674: clone --origin=upstream -c remote.upstream.fetch=...",
    );

    let refs_out = run_libra_command(&["for-each-ref", "--format=%(refname)"], &child);
    assert_cli_success(&refs_out, "for-each-ref in child");
    let actual_refs: Vec<&str> = std::str::from_utf8(&refs_out.stdout)
        .expect("utf8 refs")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        actual_refs,
        vec![
            "refs/grab/it",
            "refs/heads/main",
            "refs/remotes/upstream/HEAD",
            "refs/remotes/upstream/main",
        ],
        "TC-0674 AC1/AC2: child refs must match exactly with no refs/leave/*"
    );

    let upstream_fetch =
        run_libra_command(&["config", "get", "--all", "remote.upstream.fetch"], &child);
    assert_cli_success(&upstream_fetch, "config get --all remote.upstream.fetch");
    let fetch_specs: Vec<&str> = std::str::from_utf8(&upstream_fetch.stdout)
        .expect("utf8 config")
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    assert_eq!(
        fetch_specs,
        vec![
            "+refs/heads/*:refs/remotes/upstream/*",
            "+refs/grab/*:refs/grab/*",
        ],
        "TC-0674 AC2: remote.upstream.fetch retains default + override with no duplicates"
    );
}

/// CFP-08 (Issue #741 / TC-0662 / `t/t5621-clone-revision.sh#3` & DEFER-CL-06):
/// - `clone --no-local --depth=1 --revision=refs/heads/feature . dst` succeeds
///   against a local Libra source, records `.libra/shallow`, checks out
///   detached HEAD at `feature`, leaves `for-each-ref refs` empty, omits
///   `remote.origin.fetch`, yields 1 commit in `rev-list HEAD`, and passes `fsck`.
/// - Full-OID `--revision=<oid>` succeeds for both advertised tips and earlier
///   commits in local Libra sources.
/// - Missing `--revision=<nonexistent>` fails with `fatal: remote revision '<rev>' not found`
///   and leaves no destination directory behind.
#[test]
fn test_clone_revision_depth_local_libra_and_full_oid_tc0662() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("root dir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "t"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);

    fs::write(src.join("f.txt"), "c1\n").expect("write c1");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    let c1_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    fs::write(src.join("f.txt"), "c2\n").expect("write c2");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add c2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );

    assert_cli_success(
        &run_libra_command(&["switch", "-c", "feature"], &src),
        "switch -c feature",
    );
    fs::write(src.join("feat.txt"), "f3\n").expect("write f3");
    assert_cli_success(&run_libra_command(&["add", "feat.txt"], &src), "add f3");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "f3", "--no-verify"], &src),
        "commit f3",
    );
    let feature_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["switch", "main"], &src),
        "switch back to main",
    );

    // AC1: `clone --no-local --depth=1 --revision=refs/heads/feature . dst`
    let dst = root.path().join("dst");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                "--depth=1",
                "--revision=refs/heads/feature",
                ".",
                dst.to_str().expect("dst"),
            ],
            &src,
        ),
        "TC-0662 AC1: clone --no-local --depth=1 --revision=refs/heads/feature",
    );
    let dst_head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst).stdout)
        .trim()
        .to_string();
    assert_eq!(dst_head, feature_oid, "AC1: detached HEAD matches feature");
    let sym = run_libra_command(&["symbolic-ref", "HEAD"], &dst);
    assert!(!sym.status.success(), "AC1: HEAD must be detached");
    let refs_out =
        String::from_utf8_lossy(&run_libra_command(&["for-each-ref", "refs"], &dst).stdout)
            .into_owned();
    assert!(
        refs_out.trim().is_empty(),
        "AC1: for-each-ref refs must be empty:\n{refs_out}"
    );
    let fetch_cfg = run_libra_command(&["config", "get", "--all", "remote.origin.fetch"], &dst);
    assert!(
        String::from_utf8_lossy(&fetch_cfg.stdout).trim().is_empty(),
        "AC1: remote.origin.fetch must be absent"
    );
    let shallow_contents =
        fs::read_to_string(dst.join(".libra").join("shallow")).expect("AC1: .libra/shallow");
    assert_eq!(
        shallow_contents.trim(),
        feature_oid,
        "AC1: .libra/shallow records feature boundary"
    );
    let rev_list = run_libra_command(&["rev-list", "HEAD"], &dst);
    assert_cli_success(&rev_list, "AC1: rev-list HEAD");
    assert_eq!(
        String::from_utf8_lossy(&rev_list.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec![feature_oid.as_str()],
        "AC1: rev-list HEAD must output exactly 1 commit"
    );
    assert_cli_success(&run_libra_command(&["fsck"], &dst), "AC2: fsck passes");

    // AC3: full-OID `--revision=<oid>` for both tip and non-tip commit
    let dst_oid_tip = root.path().join("dst_oid_tip");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                &format!("--revision={feature_oid}"),
                ".",
                dst_oid_tip.to_str().expect("dst_oid_tip"),
            ],
            &src,
        ),
        "AC3: clone --revision=<tip-oid>",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst_oid_tip).stdout)
            .trim(),
        feature_oid
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &dst_oid_tip),
        "AC3: fsck passes for tip OID clone",
    );

    let dst_oid_mid = root.path().join("dst_oid_mid");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                &format!("--revision={c1_oid}"),
                ".",
                dst_oid_mid.to_str().expect("dst_oid_mid"),
            ],
            &src,
        ),
        "AC3: clone --revision=<historical-oid>",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst_oid_mid).stdout)
            .trim(),
        c1_oid
    );
    assert_eq!(
        fs::read_to_string(dst_oid_mid.join("f.txt")).expect("read f.txt"),
        "c1\n"
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &dst_oid_mid),
        "AC3: fsck passes for historical OID clone",
    );

    // AC3: missing `--revision` fails cleanly with Git-compatible diagnostic and no leftover dir
    for missing in [
        "refs/heads/nonexistent",
        "0123456789abcdef0123456789abcdef01234567",
    ] {
        let missing_dst = root.path().join(format!("missing_{}", missing.len()));
        let out = run_libra_command(
            &[
                "clone",
                "--no-local",
                &format!("--revision={missing}"),
                ".",
                missing_dst.to_str().expect("missing_dst"),
            ],
            &src,
        );
        assert!(
            !out.status.success(),
            "AC3: missing revision '{missing}' must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(&format!("remote revision '{missing}' not found")),
            "AC3: stderr must match Git-compatible missing-revision diagnostic:\n{stderr}"
        );
        assert!(
            !missing_dst.exists(),
            "AC3: failed missing-revision clone must leave no destination directory"
        );
    }
}

/// CFP-16 extra edge case: `clone --single-branch` from a detached HEAD commit
/// that is NOT reachable from `main` still fetches and checks out that commit
/// with zero `refs/remotes/origin/*` refs and no `remote.origin.fetch`.
#[test]
fn test_clone_single_branch_detached_unreachable_from_main() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("root dir");
    let src = root.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "t"], &src);
    run_libra_command(&["config", "set", "user.email", "t@t"], &src);
    fs::write(src.join("f.txt"), "base\n").expect("write base");
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &src),
        "commit base",
    );
    let base_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "--detach", &base_oid], &src),
        "detach at base",
    );
    fs::write(src.join("only_detached.txt"), "detached-tip\n").expect("write detached");
    assert_cli_success(
        &run_libra_command(&["add", "only_detached.txt"], &src),
        "add detached",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "detached-only", "--no-verify"], &src),
        "commit detached-only",
    );
    let detached_tip =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
            .trim()
            .to_string();

    let dst = root.path().join("dir_detached");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--single-branch",
                ".",
                dst.to_str().expect("dir_detached"),
            ],
            &src,
        ),
        "clone --single-branch from detached-only commit",
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst).stdout).trim(),
        detached_tip
    );
    assert_eq!(
        fs::read_to_string(dst.join("only_detached.txt")).expect("read detached file"),
        "detached-tip\n"
    );
    assert_cli_success(
        &run_libra_command(&["fetch"], &dst),
        "fetch in dir_detached",
    );
    let origin_refs = String::from_utf8_lossy(
        &run_libra_command(&["for-each-ref", "refs/remotes/origin"], &dst).stdout,
    )
    .into_owned();
    assert!(
        origin_refs.trim().is_empty(),
        "refs/remotes/origin must remain empty:\n{origin_refs}"
    );
}

/// Wave AC Codex Round 1 P1: `clone` must reject invalid `-c` keys (dotless,
/// missing section, or missing variable) before creating or fetching into the
/// destination repository.
#[test]
fn test_clone_propagates_config_write_error_before_fetch() {
    use crate::command::{assert_cli_success, init_repo_via_cli, run_libra_command};

    let dir = tempfile::tempdir().expect("tempdir");
    let src = dir.path().join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Clone Cfg"], &src),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "cfg@example.com"], &src),
        "user.email",
    );
    fs::write(src.join("a.txt"), "hello\n").expect("write a.txt");
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &src), "add a.txt");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "initial", "--no-verify"], &src),
        "commit initial",
    );

    for (idx, invalid_entry) in ["invalidkey=value", "foo.=bar", ".bar=1"]
        .iter()
        .enumerate()
    {
        let dst = dir.path().join(format!("dst-{idx}"));
        let out = run_libra_command(
            &[
                "clone",
                "-c",
                invalid_entry,
                src.to_str().expect("src"),
                dst.to_str().expect("dst"),
            ],
            dir.path(),
        );
        assert!(
            !out.status.success(),
            "clone with invalid -c entry '{invalid_entry}' must fail"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-CLI-002") && stderr.contains(invalid_entry),
            "expected LBR-CLI-002 invalid configuration entry for '{invalid_entry}', got:\n{stderr}"
        );
        assert!(
            !dst.join(".libra").exists(),
            "aborted clone for '{invalid_entry}' must not leave a destination repository"
        );
    }
}

/// CFP-10 AC1 (`TC-0623` / `t/t5616-partial-clone.sh#24`):
/// With `GIT_TRACE=<file>`, `libra clone --bare --filter=blob:none --filter=tree:1 file://<srv> pc2`
/// writes a trace line matching `trace:.* git pack-objects .*--filter=combine:blob:none+tree:1`
/// and `pc2` contains only root trees and commits (on both Libra and Git sources).
#[test]
fn cfp10_git_trace_pack_objects_combine_filter() {
    use crate::command::{
        assert_cli_success, create_committed_repo_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    let root = tempdir().expect("tempdir");
    let trace_re =
        regex::Regex::new(r"trace:.* git pack-objects .*--filter=combine:blob:none\+tree:1")
            .expect("valid regex");

    // 1. Local Libra source
    let libra_src = create_committed_repo_via_cli();
    fs::create_dir_all(libra_src.path().join("sub")).expect("mkdir sub");
    fs::write(libra_src.path().join("sub/inner.txt"), "inner\n").expect("write inner");
    assert_cli_success(
        &run_libra_command(&["add", "sub/inner.txt"], libra_src.path()),
        "add sub/inner.txt",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "nested", "--no-verify"], libra_src.path()),
        "commit nested",
    );

    let listing = run_libra_command(&["rev-list", "--objects", "--all"], libra_src.path());
    assert_cli_success(&listing, "rev-list source");
    let mut commits = Vec::new();
    let mut trees = Vec::new();
    let mut blobs = Vec::new();
    for line in String::from_utf8_lossy(&listing.stdout).lines() {
        let Some(oid) = line.split_whitespace().next() else {
            continue;
        };
        let kind = run_libra_command(&["cat-file", "-t", oid], libra_src.path());
        match String::from_utf8_lossy(&kind.stdout).trim() {
            "commit" => commits.push(oid.to_string()),
            "tree" => trees.push(oid.to_string()),
            "blob" => blobs.push(oid.to_string()),
            _ => {}
        }
    }
    let mut root_trees = Vec::new();
    for c in &commits {
        let out = run_libra_command(&["rev-parse", &format!("{c}^{{tree}}")], libra_src.path());
        let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !t.is_empty() {
            root_trees.push(t);
        }
    }
    let non_root_trees: Vec<String> = trees
        .iter()
        .filter(|t| !root_trees.contains(t))
        .cloned()
        .collect();
    assert!(!non_root_trees.is_empty() && !blobs.is_empty());

    let trace_libra = root.path().join("trace-libra.log");
    let pc2_libra = root.path().join("pc2-libra");
    let url_libra = format!("file://{}", libra_src.path().display());
    let out = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            "--filter=tree:1",
            &url_libra,
            pc2_libra.to_str().unwrap(),
        ],
        root.path(),
        &[("GIT_TRACE", trace_libra.to_str().unwrap())],
    );
    assert_cli_success(
        &out,
        "clone --bare --filter=blob:none --filter=tree:1 (libra)",
    );
    let trace_text = fs::read_to_string(&trace_libra).expect("read libra trace file");
    assert!(
        trace_re.is_match(&trace_text),
        "expected pack-objects combine trace line in:\n{trace_text}"
    );
    let exists = |repo: &Path, oid: &str| {
        run_libra_command(&["--offline", "cat-file", "-e", oid], repo)
            .status
            .success()
    };
    for c in &commits {
        assert!(exists(&pc2_libra, c), "commit {c} must exist");
    }
    for t in &root_trees {
        assert!(exists(&pc2_libra, t), "root tree {t} must exist");
    }
    for t in &non_root_trees {
        assert!(!exists(&pc2_libra, t), "non-root tree {t} must be omitted");
    }
    for b in &blobs {
        assert!(!exists(&pc2_libra, b), "blob {b} must be omitted");
    }
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &pc2_libra
            )
            .stdout
        )
        .trim(),
        "combine:blob:none+tree:1"
    );

    // 2. Local Git source (same trace + object-set assertions)
    let git_src = root.path().join("git-src");
    fs::create_dir_all(git_src.join("sub")).expect("mkdir git-src/sub");
    let git_env = [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_SYSTEM", "/dev/null"),
        ("GIT_AUTHOR_NAME", "Trace Test"),
        ("GIT_AUTHOR_EMAIL", "trace@example.com"),
        ("GIT_COMMITTER_NAME", "Trace Test"),
        ("GIT_COMMITTER_EMAIL", "trace@example.com"),
    ];
    let run_git = |args: &[&str]| {
        let mut cmd = std::process::Command::new("git");
        cmd.args(args).current_dir(&git_src);
        for (k, v) in git_env {
            cmd.env(k, v);
        }
        let o = cmd.output().expect("run git");
        assert!(
            o.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        o
    };
    run_git(&["init", "-b", "main"]);
    fs::write(git_src.join("root.txt"), "root\n").expect("write root.txt");
    fs::write(git_src.join("sub/deep.txt"), "deep\n").expect("write deep.txt");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "git init"]);

    let trace_git = root.path().join("trace-git.log");
    let pc2_git = root.path().join("pc2-git");
    let url_git = format!("file://{}", git_src.display());
    let out = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            "--filter=tree:1",
            &url_git,
            pc2_git.to_str().unwrap(),
        ],
        root.path(),
        &[("GIT_TRACE", trace_git.to_str().unwrap())],
    );
    assert_cli_success(
        &out,
        "clone --bare --filter=blob:none --filter=tree:1 (git)",
    );
    let trace_git_text = fs::read_to_string(&trace_git).expect("read git trace file");
    assert!(
        trace_re.is_match(&trace_git_text),
        "expected pack-objects combine trace line for Git source in:\n{trace_git_text}"
    );
    let git_commit = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let git_root_tree = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();
    let git_sub_tree = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD:sub"]).stdout)
        .trim()
        .to_string();
    let git_blob = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD:root.txt"]).stdout)
        .trim()
        .to_string();
    assert!(exists(&pc2_git, &git_commit));
    assert!(exists(&pc2_git, &git_root_tree));
    assert!(!exists(&pc2_git, &git_sub_tree));
    assert!(!exists(&pc2_git, &git_blob));
}

/// CFP-10 AC2 & AC4:
/// Duplicate `--filter` flags deduplicate cleanly (`blob:none` + `blob:none` -> `blob:none`),
/// and `blob:limit=<n>`, `tree:0`/`tree:1`/`tree:2`, `object:type=<type>`, and general
/// multi-filter `combine:` combinations accurately filter objects and write identical
/// promisor config on both Libra and Git sources.
#[test]
fn cfp10_general_filters_dedup_and_combine() {
    use crate::command::{assert_cli_success, init_repo_via_cli, run_libra_command};

    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(src.join("sub/nested")).expect("mkdir sub/nested");
    init_repo_via_cli(&src);
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Filter Test"], &src),
        "user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "filter@example.com"], &src),
        "user.email",
    );
    fs::write(src.join("small.txt"), "hi\n").expect("write small.txt");
    fs::write(src.join("large.txt"), "x".repeat(2048)).expect("write large.txt");
    fs::write(src.join("sub/mid.txt"), "mid\n").expect("write mid.txt");
    fs::write(src.join("sub/nested/deep.txt"), "deep\n").expect("write deep.txt");
    assert_cli_success(&run_libra_command(&["add", "."], &src), "add all");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "fixture", "--no-verify"], &src),
        "commit fixture",
    );

    let rev = |expr: &str| -> String {
        let out = run_libra_command(&["rev-parse", expr], &src);
        assert_cli_success(&out, expr);
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let commit_oid = rev("HEAD");
    let root_tree = rev("HEAD^{tree}");
    let sub_tree = rev("HEAD:sub");
    let nested_tree = rev("HEAD:sub/nested");
    let small_blob = rev("HEAD:small.txt");
    let large_blob = rev("HEAD:large.txt");
    let mid_blob = rev("HEAD:sub/mid.txt");
    let deep_blob = rev("HEAD:sub/nested/deep.txt");

    let url = format!("file://{}", src.display());
    let exists = |repo: &Path, oid: &str| {
        run_libra_command(&["--offline", "cat-file", "-e", oid], repo)
            .status
            .success()
    };
    let cfg = |repo: &Path, key: &str| {
        String::from_utf8_lossy(&run_libra_command(&["config", "get", key], repo).stdout)
            .trim()
            .to_string()
    };
    let clone_bare = |name: &str, filters: &[&str]| {
        let dst = root.path().join(name);
        let mut argv = vec!["clone", "--bare"];
        argv.extend_from_slice(filters);
        argv.push(&url);
        let dst_str = dst.to_str().unwrap().to_string();
        argv.push(&dst_str);
        assert_cli_success(&run_libra_command(&argv, root.path()), name);
        dst
    };

    // 1. Duplicate identical `--filter=blob:none --filter=blob:none` deduplicates to `blob:none`.
    let dup = clone_bare("dup", &["--filter=blob:none", "--filter=blob:none"]);
    assert_eq!(cfg(&dup, "remote.origin.partialclonefilter"), "blob:none");
    assert_eq!(cfg(&dup, "remote.origin.promisor"), "true");
    assert_eq!(cfg(&dup, "extensions.partialClone"), "origin");
    assert!(exists(&dup, &commit_oid) && exists(&dup, &nested_tree));
    assert!(!exists(&dup, &small_blob) && !exists(&dup, &large_blob));

    // 2. `blob:limit=1k` -> `blob:limit=1024`, keeps small blobs (<1024), omits large (>=1024).
    let limit = clone_bare("limit", &["--filter=blob:limit=1k"]);
    assert_eq!(
        cfg(&limit, "remote.origin.partialclonefilter"),
        "blob:limit=1024"
    );
    assert!(exists(&limit, &small_blob) && exists(&limit, &mid_blob));
    assert!(!exists(&limit, &large_blob));

    // 3. `tree:0` keeps commits only (0 trees, 0 blobs).
    let t0 = clone_bare("t0", &["--filter=tree:0"]);
    assert_eq!(cfg(&t0, "remote.origin.partialclonefilter"), "tree:0");
    assert!(exists(&t0, &commit_oid));
    assert!(!exists(&t0, &root_tree) && !exists(&t0, &small_blob));

    // 4. `tree:2` keeps root tree (depth 0), level-1 tree & root blobs (depth 1),
    //    and omits level-2 trees and blobs (depth >= 2).
    let t2 = clone_bare("t2", &["--filter=tree:2"]);
    assert!(exists(&t2, &root_tree) && exists(&t2, &sub_tree));
    assert!(exists(&t2, &small_blob) && exists(&t2, &large_blob));
    assert!(!exists(&t2, &nested_tree) && !exists(&t2, &mid_blob) && !exists(&t2, &deep_blob));

    // 5. `combine:blob:limit=1024+tree:2` applies BOTH constraints together!
    let comb = clone_bare("comb", &["--filter=blob:limit=1k", "--filter=tree:2"]);
    assert_eq!(
        cfg(&comb, "remote.origin.partialclonefilter"),
        "combine:blob:limit=1024+tree:2"
    );
    assert!(exists(&comb, &root_tree) && exists(&comb, &sub_tree));
    assert!(exists(&comb, &small_blob));
    assert!(
        !exists(&comb, &large_blob)
            && !exists(&comb, &nested_tree)
            && !exists(&comb, &mid_blob)
            && !exists(&comb, &deep_blob)
    );

    // 6. `object:type=commit` keeps commits only (0 trees, 0 blobs).
    let ot_commit = clone_bare("ot_commit", &["--filter=object:type=commit"]);
    assert_eq!(
        cfg(&ot_commit, "remote.origin.partialclonefilter"),
        "object:type=commit"
    );
    assert!(exists(&ot_commit, &commit_oid));
    assert!(!exists(&ot_commit, &root_tree) && !exists(&ot_commit, &small_blob));

    // 7. `object:type=blob` keeps wanted tip commit + blobs, omits trees.
    let ot_blob = clone_bare("ot_blob", &["--filter=object:type=blob"]);
    assert!(exists(&ot_blob, &commit_oid) && exists(&ot_blob, &small_blob));
    assert!(!exists(&ot_blob, &root_tree) && !exists(&ot_blob, &sub_tree));
}

/// CFP-11 AC1/AC2/AC3:
/// `sparse:oid=` validation applies identically to local non-Libra Git sources
/// (no silent bypass), emits exact Git wording without `sparse:oid=` prefix,
/// leaves no destination directory on error, and filters blobs accurately on valid rules.
#[test]
fn cfp11_sparse_oid_validation_on_local_git_source() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let git_src = root.path().join("sparse-src");
    fs::create_dir_all(git_src.join("sub")).expect("mkdir sparse-src/sub");

    let run_git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&git_src)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Sparse Test")
            .env("GIT_AUTHOR_EMAIL", "sparse@example.com")
            .env("GIT_COMMITTER_NAME", "Sparse Test")
            .env("GIT_COMMITTER_EMAIL", "sparse@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };

    run_git(&["init", "-b", "main"]);
    fs::write(git_src.join("one.t"), "one\n").expect("write one.t");
    fs::write(git_src.join("two.t"), "two\n").expect("write two.t");
    fs::write(git_src.join("sub/inner.t"), "inner\n").expect("write sub/inner.t");
    fs::write(git_src.join("only-one"), "/one.t\n").expect("write only-one");
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "sparse fixture"]);

    let one_blob = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD:one.t"]).stdout)
        .trim()
        .to_string();
    let two_blob = String::from_utf8_lossy(&run_git(&["rev-parse", "HEAD:two.t"]).stdout)
        .trim()
        .to_string();

    // AC1: missing blob on local Git source
    let dst1 = root.path().join("dst1.git");
    let out1 = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--bare",
            "--filter=sparse:oid=main:no-such-name",
            git_src.to_str().unwrap(),
            dst1.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        !out1.status.success(),
        "missing sparse blob must fail on Git source"
    );
    assert!(!dst1.exists(), "dst1.git must not be created");
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        err1.contains("unable to access sparse blob in 'main:no-such-name'"),
        "AC1 mismatch on Git source:\n{err1}"
    );

    // AC2: commit OID (not a blob) on local Git source
    let dst2 = root.path().join("dst2.git");
    let out2 = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--bare",
            "--filter=sparse:oid=main",
            git_src.to_str().unwrap(),
            dst2.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(!out2.status.success(), "commit oid must fail on Git source");
    assert!(!dst2.exists(), "dst2.git must not be created");
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        err2.contains("unable to parse sparse filter data in 'main'"),
        "AC2 mismatch on Git source:\n{err2}"
    );

    // Tree path (`main:sub`) is also not a blob -> parse error.
    let dst3 = root.path().join("dst3.git");
    let out3 = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--bare",
            "--filter=sparse:oid=main:sub",
            git_src.to_str().unwrap(),
            dst3.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(!out3.status.success(), "tree path must fail on Git source");
    assert!(!dst3.exists(), "dst3.git must not be created");
    let err3 = String::from_utf8_lossy(&out3.stderr);
    assert!(
        err3.contains("unable to parse sparse filter data in 'main:sub'"),
        "tree path parse error mismatch:\n{err3}"
    );

    // Valid sparse rule blob on local Git source filters blobs accurately.
    let dst4 = root.path().join("dst4.git");
    let out4 = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--bare",
            "--filter=sparse:oid=main:only-one",
            git_src.to_str().unwrap(),
            dst4.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&out4, "valid sparse:oid on local Git source");
    assert!(
        run_libra_command(&["--offline", "cat-file", "-e", &one_blob], &dst4)
            .status
            .success(),
        "matching blob one.t must be present"
    );
    assert!(
        !run_libra_command(&["--offline", "cat-file", "-e", &two_blob], &dst4)
            .status
            .success(),
        "non-matching blob two.t must be omitted"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &dst4
            )
            .stdout
        )
        .trim(),
        "sparse:oid=main:only-one"
    );
}

/// CFP-10 AC3 & CFP-11 AC3:
/// Network smart-HTTP transport negotiates the `filter` capability, transmits
/// `filter <spec>` lines on protocol v0 and v2, degrades with Git's warning when
/// the server omits `filter`, and surfaces remote `ERR` for invalid `sparse:oid=`
/// filters without leaving a destination directory behind.
#[test]
fn cfp10_and_cfp11_http_network_filter_negotiation_and_error_propagation() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    use crate::command::{assert_cli_success, run_libra_command};

    fn pkt_line(payload: &[u8]) -> Vec<u8> {
        let mut out = format!("{:04x}", payload.len() + 4).into_bytes();
        out.extend_from_slice(payload);
        out
    }

    // Build a minimal real packfile response using pure-subprocess `git upload-pack`
    // so this test mutates zero process-global state.
    let fixture_root = tempdir().expect("fixture tempdir");
    let git_fixture = fixture_root.path().join("src");
    fs::create_dir_all(&git_fixture).expect("mkdir git fixture");
    let run_git_fixture = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&git_fixture)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_AUTHOR_NAME", "HTTP Mock")
            .env("GIT_AUTHOR_EMAIL", "mock@example.com")
            .env("GIT_COMMITTER_NAME", "HTTP Mock")
            .env("GIT_COMMITTER_EMAIL", "mock@example.com")
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    run_git_fixture(&["init", "-b", "main"]);
    fs::write(git_fixture.join("hello.txt"), "hello\n").expect("write hello.txt");
    run_git_fixture(&["add", "hello.txt"]);
    run_git_fixture(&["commit", "-m", "init"]);
    let head_oid = String::from_utf8_lossy(&run_git_fixture(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let pack_bytes = {
        let mut req = Vec::new();
        req.extend_from_slice(&pkt_line(
            format!("want {head_oid} side-band-64k ofs-delta\n").as_bytes(),
        ));
        req.extend_from_slice(b"0000");
        req.extend_from_slice(&pkt_line(b"done\n"));
        let mut child = std::process::Command::new("git")
            .args([
                "upload-pack",
                "--stateless-rpc",
                git_fixture.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn git upload-pack");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&req)
            .expect("write upload-pack req");
        let output = child.wait_with_output().expect("wait git upload-pack");
        assert!(
            output.status.success(),
            "git upload-pack failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };

    #[derive(Clone, Copy)]
    enum MockMode {
        V0WithFilter,
        V0NoFilter,
        V2WithFilter,
        V0SparseErr,
    }

    struct MockHttpGuard {
        stop: Arc<AtomicBool>,
        port: u16,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for MockHttpGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn start_mock_http(
        mode: MockMode,
        head_oid: String,
        pack_response: Vec<u8>,
    ) -> (u16, Arc<Mutex<Vec<String>>>, MockHttpGuard) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
        let port = listener.local_addr().unwrap().port();
        let captured_posts = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured_posts);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_clone = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_clone.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut socket) = stream else {
                    break;
                };
                let _ = socket.set_read_timeout(Some(Duration::from_secs(5)));
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                while let Ok(n) = socket.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&raw[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_length
                    {
                        break;
                    }
                }
                let Some(end) = header_end else {
                    continue;
                };
                let req_head = String::from_utf8_lossy(&raw[..end]).to_string();
                let req_body = &raw[end..];
                let first_line = req_head.lines().next().unwrap_or("");

                if first_line.starts_with("GET ") && first_line.contains("info/refs") {
                    let mut body = Vec::new();
                    body.extend_from_slice(&pkt_line(b"# service=git-upload-pack\n"));
                    body.extend_from_slice(b"0000");
                    match mode {
                        MockMode::V0WithFilter | MockMode::V0SparseErr => {
                            let caps = "multi_ack_detailed side-band-64k ofs-delta shallow filter symref=HEAD:refs/heads/main";
                            body.extend_from_slice(&pkt_line(
                                format!("{head_oid} HEAD\0{caps}\n").as_bytes(),
                            ));
                            body.extend_from_slice(&pkt_line(
                                format!("{head_oid} refs/heads/main\n").as_bytes(),
                            ));
                            body.extend_from_slice(b"0000");
                        }
                        MockMode::V0NoFilter => {
                            let caps = "multi_ack_detailed side-band-64k ofs-delta shallow symref=HEAD:refs/heads/main";
                            body.extend_from_slice(&pkt_line(
                                format!("{head_oid} HEAD\0{caps}\n").as_bytes(),
                            ));
                            body.extend_from_slice(&pkt_line(
                                format!("{head_oid} refs/heads/main\n").as_bytes(),
                            ));
                            body.extend_from_slice(b"0000");
                        }
                        MockMode::V2WithFilter => {
                            body.extend_from_slice(&pkt_line(b"version 2\n"));
                            body.extend_from_slice(&pkt_line(b"agent=git/2.43.0\n"));
                            body.extend_from_slice(&pkt_line(b"ls-refs=unborn\n"));
                            body.extend_from_slice(&pkt_line(
                                b"fetch=shallow filter wait-for-done\n",
                            ));
                            body.extend_from_slice(&pkt_line(b"object-format=sha1\n"));
                            body.extend_from_slice(b"0000");
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-advertisement\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes());
                    let _ = socket.write_all(&body);
                } else if first_line.starts_with("POST ") {
                    let body_text = String::from_utf8_lossy(req_body).to_string();
                    captured_clone.lock().unwrap().push(body_text.clone());

                    let body = if matches!(mode, MockMode::V2WithFilter)
                        && body_text.contains("command=ls-refs")
                    {
                        let mut b = Vec::new();
                        b.extend_from_slice(&pkt_line(
                            format!("{head_oid} HEAD symref-target:refs/heads/main\n").as_bytes(),
                        ));
                        b.extend_from_slice(&pkt_line(
                            format!("{head_oid} refs/heads/main\n").as_bytes(),
                        ));
                        b.extend_from_slice(b"0000");
                        b
                    } else if matches!(mode, MockMode::V2WithFilter) {
                        let sideband_start = pack_response
                            .windows(8)
                            .position(|w| w == b"0008NAK\n")
                            .map(|p| p + 8)
                            .unwrap_or(0);
                        let mut b = Vec::new();
                        b.extend_from_slice(&pkt_line(b"packfile\n"));
                        b.extend_from_slice(&pack_response[sideband_start..]);
                        b.extend_from_slice(b"0000");
                        b
                    } else if matches!(mode, MockMode::V0SparseErr) {
                        pkt_line(b"ERR unable to access sparse blob in 'main:no-such-name'\n")
                    } else {
                        pack_response.clone()
                    };

                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/x-git-upload-pack-result\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes());
                    let _ = socket.write_all(&body);
                }
            }
        });

        (
            port,
            captured_posts,
            MockHttpGuard {
                stop,
                port,
                handle: Some(handle),
            },
        )
    }

    let root = tempdir().expect("tempdir");

    // 1. Protocol v0 with `filter` capability transmits `filter combine:blob:none+tree:1`
    let (port, posts, _g1) =
        start_mock_http(MockMode::V0WithFilter, head_oid.clone(), pack_bytes.clone());
    let dst_v0 = root.path().join("dst-v0.git");
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            "--filter=tree:1",
            &url,
            dst_v0.to_str().unwrap(),
        ],
        root.path(),
    );
    drop(_g1);
    assert_cli_success(&out, "http v0 filtered clone");
    let posted = posts.lock().unwrap().join("\n");
    assert!(
        posted.contains(" filter ") && posted.contains("filter combine:blob:none+tree:1\n"),
        "v0 HTTP request must negotiate filter capability and send filter line, got:\n{posted}"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &dst_v0
            )
            .stdout
        )
        .trim(),
        "combine:blob:none+tree:1"
    );

    // 2. Protocol v2 with `fetch=... filter ...` transmits `filter blob:none`
    let (port, posts, _g2) =
        start_mock_http(MockMode::V2WithFilter, head_oid.clone(), pack_bytes.clone());
    let dst_v2 = root.path().join("dst-v2.git");
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            &url,
            dst_v2.to_str().unwrap(),
        ],
        root.path(),
    );
    drop(_g2);
    assert_cli_success(&out, "http v2 filtered clone");
    let posted = posts.lock().unwrap().join("\n");
    assert!(
        posted.contains("command=fetch\n") && posted.contains("filter blob:none\n"),
        "v2 HTTP fetch request must transmit filter line, got:\n{posted}"
    );

    // 3. Server WITHOUT `filter` capability warns and falls back without promisor config.
    let (port, posts, _g3) =
        start_mock_http(MockMode::V0NoFilter, head_oid.clone(), pack_bytes.clone());
    let dst_nf = root.path().join("dst-nofilter.git");
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            &url,
            dst_nf.to_str().unwrap(),
        ],
        root.path(),
    );
    drop(_g3);
    assert_cli_success(&out, "http no-filter fallback clone");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("filtering not recognized by server, ignoring"),
        "expected Git no-filter warning, got:\n{stderr}"
    );
    let posted = posts.lock().unwrap().join("\n");
    assert!(
        !posted.contains("filter blob:none"),
        "must omit filter line when server does not advertise filter:\n{posted}"
    );
    assert!(
        !run_libra_command(&["config", "get", "remote.origin.promisor"], &dst_nf)
            .status
            .success(),
        "fallback clone must not write remote.origin.promisor"
    );

    // 4. CFP-11 AC3: Network remote receives `filter sparse:oid=main:no-such-name` and
    //    returns `ERR`; clone fails cleanly and does NOT leave `dst.git` behind.
    let (port, posts, _g4) = start_mock_http(MockMode::V0SparseErr, head_oid, pack_bytes);
    let dst_err = root.path().join("dst-sparse-err.git");
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let out = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=sparse:oid=main:no-such-name",
            &url,
            dst_err.to_str().unwrap(),
        ],
        root.path(),
    );
    drop(_g4);
    assert!(
        !out.status.success(),
        "remote ERR on sparse:oid filter must fail clone"
    );
    assert!(
        !dst_err.exists(),
        "failed network sparse:oid clone must clean up dst.git"
    );
    let posted = posts.lock().unwrap().join("\n");
    assert!(
        posted.contains("filter sparse:oid=main:no-such-name\n"),
        "network clone must transmit sparse:oid filter on wire, got:\n{posted}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unable to access sparse blob in 'main:no-such-name'"),
        "remote ERR diagnostic must surface cleanly, got:\n{stderr}"
    );
}

#[test]
fn cfp07_clone_reference_gitfile_pointer_resolves_objects() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().expect("tempdir");

    // Create M with `.libra` pointing to separate storage L (TC-0668 / t5604#25).
    let l_dir = root.path().join("L");
    let m_dir = root.path().join("M");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--separate-git-dir",
                l_dir.to_str().unwrap(),
                src.path().to_str().unwrap(),
                m_dir.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone M with separate-git-dir L",
    );
    assert!(
        m_dir.join(".libra").is_file(),
        "M/.libra must be a pointer file"
    );

    let n_dir = root.path().join("N");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &format!("--reference={}", m_dir.display()),
                src.path().to_str().unwrap(),
                n_dir.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --reference=M A N",
    );
    let alternates =
        std::fs::read_to_string(n_dir.join(".libra/objects/info/alternates")).expect("alternates");
    let expected = libra::utils::util::normalize_canonical_path(
        std::fs::canonicalize(l_dir.join("objects")).expect("canonical L/objects"),
    );
    assert_eq!(
        alternates.trim(),
        expected.to_string_lossy(),
        "TC-0668: alternates must record canonical L/objects"
    );

    // Direct pointer path `--reference=M/.libra` also resolves to L/objects.
    let o_dir = root.path().join("O");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &format!("--reference={}", m_dir.join(".libra").display()),
                src.path().to_str().unwrap(),
                o_dir.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --reference=M/.libra A O",
    );
    let alternates_o = std::fs::read_to_string(o_dir.join(".libra/objects/info/alternates"))
        .expect("alternates O");
    assert_eq!(alternates_o.trim(), expected.to_string_lossy());
}

#[test]
fn gic13_clone_template_empty_bare_missing_and_existing() {
    use crate::command::{assert_cli_success, create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().expect("tempdir");

    // 1. Empty `--template=` with `--bare` (TC-3565 / t0003-attributes.sh#32-#33):
    // skips built-in template hooks/exclude.
    let bare_dest = root.path().join("bare.git");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--template=",
                "--bare",
                src.path().to_str().unwrap(),
                bare_dest.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --template= --bare",
    );
    assert!(
        !bare_dest.join("info/exclude").exists(),
        "empty --template= must skip default info/exclude"
    );
    assert!(
        !bare_dest.join("hooks/pre-commit.sample").exists(),
        "empty --template= must skip default hook samples"
    );

    // 2. Nonexistent template warns and still completes the clone.
    let missing_dest = root.path().join("missing-tpl-clone");
    let missing_out = run_libra_command(
        &[
            "clone",
            "--template=/nonexistent/libra-template-dir-gic13",
            src.path().to_str().unwrap(),
            missing_dest.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_cli_success(&missing_out, "clone --template=/nonexistent");
    let stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        stderr.contains("warning: templates not found in"),
        "expected missing-template warning, got: {stderr}"
    );
    assert!(missing_dest.join(".libra").is_dir());

    // 3. Relative existing template copies custom template files into `.libra/`.
    let tpl_dir = root.path().join("my-template");
    std::fs::create_dir_all(tpl_dir.join("hooks")).unwrap();
    std::fs::write(tpl_dir.join("hooks/custom-hook"), "#!/bin/sh\necho ok\n").unwrap();
    let tpl_dest = root.path().join("tpl-clone");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--template=my-template",
                src.path().to_str().unwrap(),
                tpl_dest.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --template=my-template (relative)",
    );
    assert!(
        tpl_dest.join(".libra/hooks/custom-hook").is_file(),
        "custom template file must be copied into cloned .libra/hooks/"
    );
}

#[test]
fn test_clone_separate_git_dir_rejects_nested_target() {
    use crate::command::{create_committed_repo_via_cli, run_libra_command};

    let src = create_committed_repo_via_cli();
    let root = tempdir().expect("tempdir");
    let work = root.path().join("work");
    let nested = work.join(".libra").join("nested");

    let out = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            nested.to_str().unwrap(),
            &format!("file://{}", src.path().display()),
            work.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        !out.status.success(),
        "clone with nested --separate-git-dir <work>/.libra/nested must fail"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("nested inside") || stderr.contains("separate-git-dir"),
        "expected nested separate-git-dir diagnostic, got: {stderr}"
    );
    assert!(
        !nested.exists(),
        "nested target must not be created on rejected clone"
    );

    // Also verify rejecting `--separate-git-dir <work>` (destination containing `.libra`).
    let out_parent = run_libra_command(
        &[
            "clone",
            "--separate-git-dir",
            work.to_str().unwrap(),
            &format!("file://{}", src.path().display()),
            work.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        !out_parent.status.success(),
        "clone with --separate-git-dir equal to worktree must fail"
    );

    // Also verify rejecting a symlink-aliased nested target.
    #[cfg(unix)]
    {
        let work2 = root.path().join("work2");
        std::fs::create_dir_all(&work2).unwrap();
        let alias = root.path().join("work2-alias");
        std::os::unix::fs::symlink(&work2, &alias).unwrap();
        let alias_nested = alias.join(".libra").join("nested");
        let out_alias = run_libra_command(
            &[
                "clone",
                "--separate-git-dir",
                alias_nested.to_str().unwrap(),
                &format!("file://{}", src.path().display()),
                work2.to_str().unwrap(),
            ],
            root.path(),
        );
        assert!(
            !out_alias.status.success(),
            "clone with symlink-nested --separate-git-dir must fail"
        );
        assert!(!work2.join(".libra/nested").exists());
    }
}

// ===========================================================================
// CFP-09 (#744 / TC-0640): clone -u/--upload-pack & remote.<name>.uploadpack
// ===========================================================================

#[cfg(unix)]
#[test]
fn cfp09_clone_upload_pack_env_prefix_suffix_fallback_and_fetch_tc0640() {
    use std::os::unix::fs::PermissionsExt;

    use crate::command::{assert_cli_success, run_libra_command};

    if !std::process::Command::new("/usr/bin/git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        return;
    }

    let root = tempdir().expect("tempdir");
    let work = root.path();

    // Build bare git repo `a.git` with a commit on `main`.
    let seed = work.join("seed");
    fs::create_dir_all(&seed).unwrap();
    let git_in = |dir: &std::path::Path, args: &[&str]| {
        let o = std::process::Command::new("/usr/bin/git")
            .current_dir(dir)
            .args(args)
            .output()
            .expect("spawn git");
        assert!(
            o.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        o
    };
    git_in(&seed, &["init", "-b", "main"]);
    git_in(&seed, &["config", "user.name", "TC0640"]);
    git_in(&seed, &["config", "user.email", "tc0640@example.com"]);
    fs::write(seed.join("hello.txt"), "initial\n").unwrap();
    git_in(&seed, &["add", "hello.txt"]);
    git_in(&seed, &["commit", "-m", "c1"]);
    let bare_a = work.join("a.git");
    git_in(
        work,
        &[
            "clone",
            "--bare",
            seed.to_str().unwrap(),
            bare_a.to_str().unwrap(),
        ],
    );

    // 1. TC-0640 (`t/t5605-clone-local.sh#21`):
    //    `libra clone --upload-pack="GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack" --no-local a nonlocal-otheruser`
    let out = run_libra_command(
        &[
            "clone",
            "--upload-pack=GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack",
            "--no-local",
            "a",
            "nonlocal-otheruser",
        ],
        work,
    );
    assert_cli_success(&out, "TC-0640 clone --upload-pack with env prefix");
    let dst = work.join("nonlocal-otheruser");
    let toplevel = run_libra_command(&["rev-parse", "--show-toplevel"], &dst);
    assert_cli_success(&toplevel, "rev-parse --show-toplevel");
    assert_eq!(
        fs::canonicalize(String::from_utf8_lossy(&toplevel.stdout).trim()).unwrap(),
        fs::canonicalize(&dst).unwrap()
    );
    let up_cfg = run_libra_command(&["config", "get", "remote.origin.uploadpack"], &dst);
    assert_cli_success(&up_cfg, "config get remote.origin.uploadpack");
    assert_eq!(
        String::from_utf8_lossy(&up_cfg.stdout).trim(),
        "GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack"
    );
    assert_eq!(
        fs::read_to_string(dst.join("hello.txt")).unwrap(),
        "initial\n"
    );

    // 2. Custom upload-pack wrapper script: verify both `clone -u <wrapper>` AND
    //    subsequent `fetch origin` invoke `<wrapper>` via persisted `remote.origin.uploadpack`.
    let marker = work.join("upload_pack_invocations.log");
    let wrapper = work.join("my-upload-pack.sh");
    fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho invoked >> '{}'\nexec /usr/bin/git upload-pack \"$@\"\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();

    let dst2 = work.join("via-wrapper");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-u",
                wrapper.to_str().unwrap(),
                "--no-local",
                "a",
                dst2.to_str().unwrap(),
            ],
            work,
        ),
        "clone -u wrapper",
    );
    let count_after_clone = fs::read_to_string(&marker).unwrap().lines().count();
    assert!(
        count_after_clone >= 1,
        "clone must invoke custom upload-pack wrapper"
    );

    // Push a second commit to `a.git` and fetch in `dst2` without passing `-u`.
    fs::write(seed.join("hello.txt"), "updated\n").unwrap();
    git_in(&seed, &["add", "hello.txt"]);
    git_in(&seed, &["commit", "-m", "c2"]);
    let c2 = String::from_utf8_lossy(&git_in(&seed, &["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    git_in(&seed, &["push", bare_a.to_str().unwrap(), "main"]);

    assert_cli_success(
        &run_libra_command(&["fetch", "origin"], &dst2),
        "fetch origin consulting remote.origin.uploadpack",
    );
    let count_after_fetch = fs::read_to_string(&marker).unwrap().lines().count();
    assert!(
        count_after_fetch > count_after_clone,
        "fetch must invoke persisted remote.origin.uploadpack wrapper (before={count_after_clone}, after={count_after_fetch})"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/remotes/origin/main"], &dst2).stdout
        )
        .trim(),
        c2
    );

    // 3. Missing/failing custom upload-pack fails cleanly and leaves no destination.
    let dst_bad = work.join("bad-up");
    let bad = run_libra_command(
        &[
            "clone",
            "--upload-pack=/nonexistent/no-such-upload-pack",
            "--no-local",
            "a",
            dst_bad.to_str().unwrap(),
        ],
        work,
    );
    assert!(!bad.status.success(), "missing upload-pack must fail");
    assert!(
        !dst_bad.exists(),
        "failed clone must not leave destination behind"
    );

    // 4. Shell metacharacters in --upload-pack must be rejected without shell execution.
    let sentinel = work.join("pwned-upload-pack");
    let dst_inject = work.join("inject-up");
    let inject = run_libra_command(
        &[
            "clone",
            &format!(
                "--upload-pack=git-upload-pack; touch {}",
                sentinel.display()
            ),
            "--no-local",
            "a",
            dst_inject.to_str().unwrap(),
        ],
        work,
    );
    assert!(
        !inject.status.success(),
        "shell metacharacters in --upload-pack must be rejected"
    );
    assert!(
        !sentinel.exists(),
        "shell metacharacters in --upload-pack must never execute side effects"
    );
    assert!(
        !dst_inject.exists(),
        "rejected upload-pack clone must not leave destination behind"
    );
}

// ===========================================================================
// CFP-14 (#751 / TC-0650 / TC-0651 / TC-0663 / TC-0669): clone --reference
// ===========================================================================

#[test]
fn cfp14_clone_reference_no_local_borrow_and_dissociate_tc0650() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let work = root.path();

    // Base repo `base` with commit c1.
    let base = work.join("base");
    fs::create_dir_all(&base).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &base), "init base");
    run_libra_command(&["config", "set", "user.name", "CFP14"], &base);
    run_libra_command(&["config", "set", "user.email", "cfp14@example.com"], &base);
    fs::write(base.join("shared.txt"), "shared-from-base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "shared.txt"], &base), "add c1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base c1", "--no-verify"], &base),
        "commit c1",
    );
    let c1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &base).stdout)
        .trim()
        .to_string();

    // `P`: clone of `base` with its own diverged commit `c_p` (so P's tip != c1, testing ancestor have-walking!).
    let repo_p = work.join("P");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                base.to_str().unwrap(),
                repo_p.to_str().unwrap(),
            ],
            work,
        ),
        "clone base P",
    );
    run_libra_command(&["config", "set", "user.name", "CFP14"], &repo_p);
    run_libra_command(
        &["config", "set", "user.email", "cfp14@example.com"],
        &repo_p,
    );
    fs::write(repo_p.join("p-only.txt"), "p-only\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "p-only.txt"], &repo_p), "add p");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "p diverged", "--no-verify"], &repo_p),
        "commit p",
    );

    // `Q`: clone of `base` with unique commit `c_q`.
    let repo_q = work.join("Q");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--no-local",
                base.to_str().unwrap(),
                repo_q.to_str().unwrap(),
            ],
            work,
        ),
        "clone base Q",
    );
    run_libra_command(&["config", "set", "user.name", "CFP14"], &repo_q);
    run_libra_command(
        &["config", "set", "user.email", "cfp14@example.com"],
        &repo_q,
    );
    fs::write(repo_q.join("q-only.txt"), "q-only\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "q-only.txt"], &repo_q), "add q");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "q unique", "--no-verify"], &repo_q),
        "commit q",
    );
    let c_q = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_q).stdout)
        .trim()
        .to_string();

    // 1. `clone --no-local --reference=P Q R` borrows from P and fetches Q's unique commit.
    let repo_r = work.join("R");
    let out_r = run_libra_command(&["clone", "--no-local", "--reference=P", "Q", "R"], work);
    assert_cli_success(&out_r, "clone --no-local --reference=P Q R");
    let stderr_r = String::from_utf8_lossy(&out_r.stderr);
    assert!(
        !stderr_r.contains("--reference has no effect"),
        "stale no-op warning must not appear: {stderr_r}"
    );
    let alts_r = fs::read_to_string(repo_r.join(".libra/objects/info/alternates"))
        .expect("R must have alternates");
    assert_eq!(
        alts_r.trim(),
        libra::utils::util::normalize_canonical_path(
            fs::canonicalize(repo_p.join(".libra/objects")).unwrap()
        )
        .display()
        .to_string()
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &repo_r).stdout).trim(),
        c_q
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD~1"], &repo_r).stdout)
            .trim(),
        c1
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &repo_r),
        "fsck R with P present",
    );

    // 2. Bare clone with `--no-local --reference=P Q R.git` writes `R.git/objects/info/alternates`.
    let repo_rbare = work.join("R.git");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                "--no-local",
                "--reference=P",
                "Q",
                "R.git",
            ],
            work,
        ),
        "clone --bare --no-local --reference=P Q R.git",
    );
    let alts_rbare = fs::read_to_string(repo_rbare.join("objects/info/alternates"))
        .expect("bare clone must write objects/info/alternates");
    assert_eq!(
        alts_rbare.trim(),
        libra::utils::util::normalize_canonical_path(
            fs::canonicalize(repo_p.join(".libra/objects")).unwrap()
        )
        .display()
        .to_string()
    );

    // 3. Baseline full clone without `--reference`, then `clone --no-local --reference=P --dissociate Q S`
    //    must borrow `c1` from `P` during fetch (strictly fewer `objects_fetched` and `clone> have <c1>`
    //    in packet trace), materialize borrowed objects locally, and remove `objects/info/alternates`.
    let out_full = run_libra_command(&["--json", "clone", "--no-local", "Q", "Full"], work);
    assert_cli_success(&out_full, "baseline full clone without --reference");
    let full_json: serde_json::Value =
        serde_json::from_slice(&out_full.stdout).expect("parse baseline clone json");
    let full_objects = full_json["data"]["objects_fetched"]
        .as_u64()
        .expect("baseline objects_fetched");

    let trace_dissoc = work.join("trace-dissociate.log");
    let repo_s = work.join("S");
    let out_s = crate::command::run_libra_command_with_env(
        &[
            "--json",
            "clone",
            "--no-local",
            "--reference=P",
            "--dissociate",
            "Q",
            "S",
        ],
        work,
        &[("GIT_TRACE_PACKET", trace_dissoc.to_str().unwrap())],
    );
    assert_cli_success(&out_s, "clone --no-local --reference=P --dissociate Q S");
    let s_json: serde_json::Value =
        serde_json::from_slice(&out_s.stdout).expect("parse dissociate clone json");
    let s_objects = s_json["data"]["objects_fetched"]
        .as_u64()
        .expect("dissociate objects_fetched");
    assert!(
        s_objects < full_objects,
        "--reference --dissociate must borrow from P during fetch (s_objects={s_objects} must be < full_objects={full_objects})"
    );
    let trace_s = fs::read_to_string(&trace_dissoc).expect("read dissociate packet trace");
    assert!(
        trace_s.contains(&format!("clone> have {c1}")),
        "--reference --dissociate must advertise borrowed ancestor c1 as have:\n{trace_s}"
    );
    assert!(
        !repo_s.join(".libra/objects/info/alternates").exists(),
        "--dissociate must not leave alternates"
    );

    // 3b. Bare `--reference=P --dissociate` also borrows and dissociates cleanly.
    let repo_sbare = work.join("S.git");
    let out_sbare = run_libra_command(
        &[
            "--json",
            "clone",
            "--bare",
            "--no-local",
            "--reference=P",
            "--dissociate",
            "Q",
            "S.git",
        ],
        work,
    );
    assert_cli_success(
        &out_sbare,
        "clone --bare --no-local --reference=P --dissociate Q S.git",
    );
    let sbare_json: serde_json::Value =
        serde_json::from_slice(&out_sbare.stdout).expect("parse bare dissociate clone json");
    let sbare_objects = sbare_json["data"]["objects_fetched"]
        .as_u64()
        .expect("bare dissociate objects_fetched");
    assert!(
        sbare_objects < full_objects,
        "bare --reference --dissociate must borrow during fetch (sbare_objects={sbare_objects} < full_objects={full_objects})"
    );
    assert!(
        !repo_sbare.join("objects/info/alternates").exists(),
        "bare --dissociate must not leave alternates"
    );

    // 4. Delete `P`: `fsck` on `R` MUST fail (borrowed c1 missing), while `fsck`, `log`, and `show`
    //    on dissociated `S` (and `fsck` on bare `S.git`) MUST pass!
    fs::remove_dir_all(&repo_p).expect("remove P");
    let fsck_r = run_libra_command(&["fsck"], &repo_r);
    assert!(
        !fsck_r.status.success(),
        "TC-0650: fsck on borrowing clone R must fail once P is removed"
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &repo_s),
        "TC-0650: fsck on dissociated clone S must pass after removing P",
    );
    assert_cli_success(
        &run_libra_command(&["log", "--oneline"], &repo_s),
        "TC-0650: log on dissociated clone S must pass after removing P",
    );
    assert_cli_success(
        &run_libra_command(&["show", &c1], &repo_s),
        "TC-0650: show borrowed base commit c1 in dissociated clone S must pass after removing P",
    );
    assert_cli_success(
        &run_libra_command(&["fsck"], &repo_sbare),
        "TC-0650: fsck on bare dissociated clone S.git must pass after removing P",
    );
}

#[test]
fn cfp14_clone_shared_multiple_dedup_references_and_gitfile_tc0663_tc0669() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let work = root.path();

    // Create A and B (clone of A).
    let repo_a = work.join("A");
    fs::create_dir_all(&repo_a).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo_a), "init A");
    run_libra_command(&["config", "set", "user.name", "CFP14"], &repo_a);
    run_libra_command(
        &["config", "set", "user.email", "cfp14@example.com"],
        &repo_a,
    );
    fs::write(repo_a.join("a.txt"), "hello\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &repo_a), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "a1", "--no-verify"], &repo_a),
        "commit a1",
    );

    let repo_b = work.join("B");
    assert_cli_success(&run_libra_command(&["clone", "A", "B"], work), "clone A B");

    // TC-0663 (`t/t5604-clone-reference.sh#21`):
    // `libra clone -s --reference B --reference A --reference B A dups`
    // writes exactly 2 deduplicated lines: B/objects then A/objects.
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-s",
                "--reference",
                "B",
                "--reference",
                "A",
                "--reference",
                "B",
                "A",
                "dups",
            ],
            work,
        ),
        "TC-0663 clone -s --reference B --reference A --reference B A dups",
    );
    let alts_dups =
        fs::read_to_string(work.join("dups/.libra/objects/info/alternates")).expect("dups alts");
    let lines: Vec<&str> = alts_dups.lines().collect();
    let expected_b = libra::utils::util::normalize_canonical_path(
        fs::canonicalize(repo_b.join(".libra/objects")).unwrap(),
    )
    .display()
    .to_string();
    let expected_a = libra::utils::util::normalize_canonical_path(
        fs::canonicalize(repo_a.join(".libra/objects")).unwrap(),
    )
    .display()
    .to_string();
    assert_eq!(
        lines,
        vec![expected_b.as_str(), expected_a.as_str()],
        "TC-0663 must write exactly 2 deduplicated lines [B, A], got: {lines:?}"
    );

    // TC-0669 (`t/t5604-clone-reference.sh#26`): `--reference=M/.git A O` with gitfile pointer!
    let repo_l = work.join("L");
    assert_cli_success(
        &run_libra_command(&["clone", "--bare", "A", "L"], work),
        "clone bare L",
    );
    let dir_m = work.join("M");
    fs::create_dir_all(&dir_m).unwrap();
    fs::write(
        dir_m.join(".git"),
        format!("gitdir: {}\n", repo_l.display()),
    )
    .unwrap();
    assert_cli_success(
        &run_libra_command(&["clone", "--reference=M/.git", "A", "O"], work),
        "TC-0669 clone --reference=M/.git A O",
    );
    let alts_o = fs::read_to_string(work.join("O/.libra/objects/info/alternates")).expect("O alts");
    let expected_l = libra::utils::util::normalize_canonical_path(
        fs::canonicalize(repo_l.join("objects")).unwrap(),
    )
    .display()
    .to_string();
    assert_eq!(
        alts_o.trim(),
        expected_l,
        "TC-0669 must resolve M/.git -> L/objects"
    );

    // TC-0651: `--local --dissociate` drops inherited alternates and survives deleting A.
    let repo_borrowing = work.join("borrowing");
    assert_cli_success(
        &run_libra_command(
            &["clone", "--no-local", "--reference=A", "A", "borrowing"],
            work,
        ),
        "clone borrowing from A",
    );
    assert!(
        repo_borrowing
            .join(".libra/objects/info/alternates")
            .exists()
    );
    let repo_dissoc = work.join("dissoc-local");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--local",
                "--dissociate",
                "borrowing",
                "dissoc-local",
            ],
            work,
        ),
        "TC-0651 clone --local --dissociate",
    );
    assert!(
        !repo_dissoc.join(".libra/objects/info/alternates").exists(),
        "TC-0651 must not inherit alternates"
    );
    fs::remove_dir_all(&repo_a).expect("delete base A");
    assert_cli_success(
        &run_libra_command(&["fsck"], &repo_dissoc),
        "TC-0651 dissociated clone survives base A deletion",
    );
}

// ===========================================================================
// CFP-01 (#530): refs/bundles/*, GIT_TRACE_PACKET, GIT_TRACE_PACKFILE,
// HTTP/nested/v2 bundle-uri, bare direct refs/heads/*, recursive submodules
// ===========================================================================

#[test]
fn cfp01_bundle_uri_refs_bundles_config_and_git_trace_packet() {
    use crate::command::{assert_cli_success, run_libra_command_with_env};

    let fx = cln06_fx_b();
    let list = cln06_creation_token_list(&fx);
    let trace_full = fx.work.join("trace-full.log");

    // 1. Clone with `--no-local --bundle-uri=<creationToken-list>` + `GIT_TRACE_PACKET`:
    //    verifies `refs/bundles/heads/{base,left}` persistence, `fetch.bundleURI` &
    //    `fetch.bundleCreationToken`, and `clone> have <tip>` packet trace lines.
    let list_uri = path_to_file_uri(&fx.work.join(&list));
    let out = run_libra_command_with_env(
        &[
            "clone",
            "--no-local",
            &format!("--bundle-uri={list_uri}"),
            "clone-from",
            "dst-list",
        ],
        &fx.work,
        &[("GIT_TRACE_PACKET", trace_full.to_str().unwrap())],
    );
    assert_cli_success(&out, "clone --no-local --bundle-uri=<list>");
    let dst = fx.work.join("dst-list");

    let bundle_refs = super::run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/bundles"],
        &dst,
    );
    assert_cli_success(&bundle_refs, "for-each-ref refs/bundles");
    let ref_set: std::collections::BTreeSet<String> = String::from_utf8_lossy(&bundle_refs.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    assert!(
        ref_set.contains("refs/bundles/heads/base") && ref_set.contains("refs/bundles/heads/left"),
        "expected refs/bundles/heads/{{base,left}}, got: {ref_set:?}"
    );
    // Generic `refs/bundles/*` must NOT leak into `libra branch`.
    let branches = super::run_libra_command(&["branch"], &dst);
    assert!(
        !String::from_utf8_lossy(&branches.stdout).contains("bundles/"),
        "refs/bundles/* must not leak into branch output"
    );

    // Config persistence (`DEFER-CLN-04`).
    let cfg_uri = super::run_libra_command(&["config", "get", "fetch.bundleURI"], &dst);
    assert_cli_success(&cfg_uri, "fetch.bundleURI");
    assert_eq!(String::from_utf8_lossy(&cfg_uri.stdout).trim(), list_uri);
    let cfg_tok = super::run_libra_command(&["config", "get", "fetch.bundleCreationToken"], &dst);
    assert_cli_success(&cfg_tok, "fetch.bundleCreationToken");
    assert_eq!(String::from_utf8_lossy(&cfg_tok.stdout).trim(), "2");

    // Packet trace contains `clone> have ` for bundle tips (`DEFER-CLN-02`).
    let trace_body = fs::read_to_string(&trace_full).expect("read GIT_TRACE_PACKET");
    assert!(
        trace_body.contains("clone> have "),
        "GIT_TRACE_PACKET must emit `clone> have <oid>` lines, got:\n{trace_body}"
    );

    // 2. When the bundle covers ALL refs of the remote, `GIT_TRACE_PACKET` emits
    //    `clone> have <tip>` and ZERO `clone> want ` lines!
    let all_src = fx.work.join("all-src");
    fs::create_dir_all(&all_src).unwrap();
    assert_cli_success(
        &super::run_libra_command(&["init"], &all_src),
        "init all-src",
    );
    super::run_libra_command(&["config", "set", "user.name", "CFP01"], &all_src);
    super::run_libra_command(
        &["config", "set", "user.email", "cfp01@example.com"],
        &all_src,
    );
    fs::write(all_src.join("x.txt"), "x\n").unwrap();
    assert_cli_success(
        &super::run_libra_command(&["add", "x.txt"], &all_src),
        "add x",
    );
    assert_cli_success(
        &super::run_libra_command(&["commit", "-m", "only", "--no-verify"], &all_src),
        "commit only",
    );
    let tip =
        String::from_utf8_lossy(&super::run_libra_command(&["rev-parse", "HEAD"], &all_src).stdout)
            .trim()
            .to_string();
    let full_bundle = fx.work.join("full.bundle");
    assert_cli_success(
        &super::run_libra_command(
            &[
                "bundle",
                "create",
                full_bundle.to_str().unwrap(),
                "refs/heads/main",
            ],
            &all_src,
        ),
        "bundle create full",
    );
    let trace_no_want = fx.work.join("trace-no-want.log");
    let out2 = run_libra_command_with_env(
        &[
            "clone",
            "--no-local",
            &format!("--bundle-uri={}", path_to_file_uri(&full_bundle)),
            all_src.to_str().unwrap(),
            "dst-nowant",
        ],
        &fx.work,
        &[("GIT_TRACE_PACKET", trace_no_want.to_str().unwrap())],
    );
    assert_cli_success(&out2, "clone fully satisfied by bundle");
    let trace2 = fs::read_to_string(&trace_no_want).expect("read trace-no-want");
    assert!(
        trace2.contains(&format!("clone> have {tip}")),
        "expected `clone> have {tip}` in trace:\n{trace2}"
    );
    assert!(
        !trace2.contains("clone> want "),
        "fully satisfied bundle must emit zero `clone> want ` lines:\n{trace2}"
    );
    let refs2 = super::run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/bundles"],
        &fx.work.join("dst-nowant"),
    );
    assert_eq!(
        String::from_utf8_lossy(&refs2.stdout).trim(),
        "refs/bundles/heads/main"
    );
}

#[test]
fn cfp01_bundle_uri_http_nested_list_ssrf_and_server_v2() {
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
    };

    use crate::command::{assert_cli_success, run_libra_command};

    let fx = cln06_fx_b();
    let b1_bytes = fs::read(fx.work.join("clone-from/bundle-1.bundle")).expect("read b1");
    let b2_bytes = fs::read(fx.work.join("clone-from/bundle-2.bundle")).expect("read b2");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind localhost http");
    let port = listener.local_addr().unwrap().port();
    let base_url = format!("http://127.0.0.1:{port}");

    let outer_cfg = format!(
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"nested\"]\n\turi = {base_url}/inner.cfg\n"
    );
    let inner_cfg = format!(
        "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"b1\"]\n\turi = {base_url}/b1.bundle\n\
         [bundle \"b2\"]\n\turi = b2.bundle\n"
    );
    let ssrf_cfg = "[bundle]\n\tversion = 1\n\tmode = all\n\
         [bundle \"evil\"]\n\turi = file:///etc/passwd\n"
        .to_string();

    // Build mock protocol v2 info/refs + upload-pack (command=bundle-uri & ls-refs) for a tiny repo.
    let v2_tip = cln02_git(&fx.clone_from, &fx.home, &["rev-parse", "refs/heads/base"]);
    assert!(
        !v2_tip.is_empty(),
        "fixture must resolve refs/heads/base OID"
    );

    let pkt = |s: &str| -> Vec<u8> {
        let len = s.len() + 4;
        let mut out = format!("{len:04x}").into_bytes();
        out.extend_from_slice(s.as_bytes());
        out
    };
    let mut info_refs_body = Vec::new();
    info_refs_body.extend_from_slice(&pkt("# service=git-upload-pack\n"));
    info_refs_body.extend_from_slice(b"0000");
    info_refs_body.extend_from_slice(&pkt("version 2\n"));
    info_refs_body.extend_from_slice(&pkt("agent=libra-test/1.0\n"));
    info_refs_body.extend_from_slice(&pkt("ls-refs=unborn\n"));
    info_refs_body.extend_from_slice(&pkt("fetch=shallow\n"));
    info_refs_body.extend_from_slice(&pkt("bundle-uri\n"));
    info_refs_body.extend_from_slice(b"0000");

    let mut ls_refs_body = Vec::new();
    ls_refs_body.extend_from_slice(&pkt(&format!(
        "{v2_tip} HEAD symref-target:refs/heads/base\n"
    )));
    ls_refs_body.extend_from_slice(&pkt(&format!("{v2_tip} refs/heads/base\n")));
    ls_refs_body.extend_from_slice(b"0000");

    let mut bundle_uri_body = Vec::new();
    bundle_uri_body.extend_from_slice(&pkt("bundle.version=1\n"));
    bundle_uri_body.extend_from_slice(&pkt("bundle.mode=all\n"));
    bundle_uri_body.extend_from_slice(&pkt(&format!("bundle.b1.uri={base_url}/b1.bundle\n")));
    bundle_uri_body.extend_from_slice(b"0000");

    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_srv = stop.clone();
    listener.set_nonblocking(true).unwrap();

    let server = std::thread::spawn(move || {
        while !stop_srv.load(std::sync::atomic::Ordering::Relaxed) {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 4096];
            let mut header_end = None;
            while header_end.is_none() {
                let Ok(n) = stream.read(&mut chunk) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
                header_end = req_buf
                    .windows(4)
                    .position(|w| w == b"\r\n\r\n")
                    .map(|p| p + 4);
            }
            let Some(hdr_end) = header_end else {
                continue;
            };
            let header_str = String::from_utf8_lossy(&req_buf[..hdr_end]).to_string();
            let content_len: usize = header_str
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while req_buf.len() < hdr_end + content_len {
                let Ok(n) = stream.read(&mut chunk) else {
                    break;
                };
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&chunk[..n]);
            }
            let body_slice = &req_buf[hdr_end..];
            let req_line = header_str.lines().next().unwrap_or("");
            let path = req_line.split_whitespace().nth(1).unwrap_or("/");

            let (status, extra_headers, content_type, resp_body): (&str, &str, &str, Vec<u8>) =
                match path {
                    "/outer.cfg" => ("200 OK", "", "text/plain", outer_cfg.as_bytes().to_vec()),
                    "/inner.cfg" => ("200 OK", "", "text/plain", inner_cfg.as_bytes().to_vec()),
                    "/ssrf.cfg" => ("200 OK", "", "text/plain", ssrf_cfg.as_bytes().to_vec()),
                    "/redir-meta" => (
                        "302 Found",
                        "Location: http://169.254.169.254/latest/meta-data/\r\n",
                        "text/plain",
                        Vec::new(),
                    ),
                    "/b1.bundle" => ("200 OK", "", "application/octet-stream", b1_bytes.clone()),
                    "/b2.bundle" => ("200 OK", "", "application/octet-stream", b2_bytes.clone()),
                    p if p.starts_with("/repo.git/info/refs") => (
                        "200 OK",
                        "",
                        "application/x-git-upload-pack-advertisement",
                        info_refs_body.clone(),
                    ),
                    "/repo.git/git-upload-pack" => {
                        let body_str = String::from_utf8_lossy(body_slice);
                        if body_str.contains("command=bundle-uri") {
                            (
                                "200 OK",
                                "",
                                "application/x-git-upload-pack-result",
                                bundle_uri_body.clone(),
                            )
                        } else if body_str.contains("command=ls-refs") {
                            (
                                "200 OK",
                                "",
                                "application/x-git-upload-pack-result",
                                ls_refs_body.clone(),
                            )
                        } else {
                            ("400 Bad Request", "", "text/plain", b"unexpected".to_vec())
                        }
                    }
                    _ => ("404 Not Found", "", "text/plain", b"not found".to_vec()),
                };
            let resp_hdr = format!(
                "HTTP/1.1 {status}\r\n{extra_headers}Content-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                resp_body.len()
            );
            let _ = stream.write_all(resp_hdr.as_bytes());
            let _ = stream.write_all(&resp_body);
            let _ = stream.flush();
        }
    });

    // 1. Nested HTTP bundle list (`DEFER-CLN-03` + `DEFER-CLN-05`): outer.cfg -> inner.cfg -> b1 + b2.
    let out_http = run_libra_command(
        &[
            "--json",
            "clone",
            &format!("--bundle-uri={base_url}/outer.cfg"),
            "clone-from",
            "dst-http-nested",
        ],
        &fx.work,
    );
    let json_http = cln05_parse_json(&out_http);
    assert_eq!(
        cln06_applied_names(&json_http),
        cln06_name_set(&["refs/heads/base", "refs/heads/left"]),
        "nested HTTP bundle list must apply both b1 and b2"
    );
    let http_bundle_refs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/bundles"],
        &fx.work.join("dst-http-nested"),
    );
    let http_ref_text = String::from_utf8_lossy(&http_bundle_refs.stdout);
    assert!(
        http_ref_text.contains("refs/bundles/heads/base")
            && http_ref_text.contains("refs/bundles/heads/left"),
        "nested HTTP bundle list must persist refs/bundles/*: {http_ref_text}"
    );

    // 2. SSRF guard: HTTP bundle list referencing `file:///etc/passwd` MUST be refused with warning.
    let out_ssrf = run_libra_command(
        &[
            "--json",
            "clone",
            &format!("--bundle-uri={base_url}/ssrf.cfg"),
            "clone-from",
            "dst-ssrf",
        ],
        &fx.work,
    );
    let json_ssrf = cln05_parse_json(&out_ssrf);
    let ssrf_warnings = cln05_warnings(&json_ssrf);
    assert!(
        ssrf_warnings
            .iter()
            .any(|w| w.contains("not allowed") || w.contains("refused") || w.contains("HTTP")),
        "SSRF file:// URI in HTTP list must be rejected with warning: {ssrf_warnings:?}"
    );

    // 3. Server-advertised protocol v2 `bundle-uri` (`DEFER-CLN-06`):
    //    `libra clone -c transfer.bundleURI=true http://127.0.0.1:<port>/repo.git dst-v2`
    //    automatically fetches b1.bundle via `command=bundle-uri` and satisfies the sole ref
    //    without even needing a pack fetch!
    let out_v2 = run_libra_command(
        &[
            "clone",
            "-c",
            "transfer.bundleURI=true",
            &format!("{base_url}/repo.git"),
            "dst-v2",
        ],
        &fx.work,
    );
    assert_cli_success(
        &out_v2,
        "clone via server-advertised protocol v2 bundle-uri",
    );
    let dst_v2 = fx.work.join("dst-v2");
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dst_v2).stdout).trim(),
        v2_tip
    );
    let v2_brefs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/bundles"],
        &dst_v2,
    );
    assert!(
        String::from_utf8_lossy(&v2_brefs.stdout).contains("refs/bundles/heads/base"),
        "server v2 bundle-uri must persist refs/bundles/heads/base: {}",
        String::from_utf8_lossy(&v2_brefs.stdout)
    );

    // 4. Direct single HTTP bundle streams to disk temp file and applies cleanly.
    let out_single = run_libra_command(
        &[
            "--json",
            "clone",
            &format!("--bundle-uri={base_url}/b1.bundle"),
            "clone-from",
            "dst-http-single",
        ],
        &fx.work,
    );
    let json_single = cln05_parse_json(&out_single);
    assert_eq!(
        cln06_applied_names(&json_single),
        cln06_name_set(&["refs/heads/base"]),
        "direct HTTP single bundle must apply refs/heads/base"
    );

    // 5. SSRF guard: direct metadata IP and 302 redirect to metadata IP MUST be refused with warning.
    for (name, uri) in [
        (
            "dst-ssrf-meta-direct",
            "http://169.254.169.254/latest/meta-data/".to_string(),
        ),
        ("dst-ssrf-meta-redir", format!("{base_url}/redir-meta")),
    ] {
        let out_blocked = run_libra_command(
            &[
                "--json",
                "clone",
                &format!("--bundle-uri={uri}"),
                "clone-from",
                name,
            ],
            &fx.work,
        );
        let json_blocked = cln05_parse_json(&out_blocked);
        let blocked_warnings = cln05_warnings(&json_blocked);
        assert!(
            blocked_warnings
                .iter()
                .any(|w| w.contains("not allowed") || w.contains("refused")),
            "SSRF URI {uri} must be refused with warning: {blocked_warnings:?}"
        );
    }

    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn cfp01_bare_clone_direct_refs_heads_and_git_trace_packfile() {
    use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

    let root = tempdir().expect("tempdir");
    let work = root.path();

    let src = work.join("src");
    fs::create_dir_all(&src).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &src), "init src");
    run_libra_command(&["config", "set", "user.name", "CFP01"], &src);
    run_libra_command(&["config", "set", "user.email", "cfp01@example.com"], &src);
    fs::write(src.join("f.txt"), "main-body\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &src), "add f");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &src),
        "commit c1",
    );
    let main_oid = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
        .trim()
        .to_string();

    assert_cli_success(
        &run_libra_command(&["checkout", "-b", "topic"], &src),
        "checkout -b topic",
    );
    fs::write(src.join("t.txt"), "topic-body\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t.txt"], &src), "add t");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &src),
        "commit c2",
    );
    let topic_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &src).stdout)
            .trim()
            .to_string();
    assert_cli_success(
        &run_libra_command(&["checkout", "main"], &src),
        "back to main",
    );

    let trace_pack = work.join("received.pack");
    let out = run_libra_command_with_env(
        &["clone", "--bare", "--no-local", "src", "bare.git"],
        work,
        &[("GIT_TRACE_PACKFILE", trace_pack.to_str().unwrap())],
    );
    assert_cli_success(&out, "clone --bare --no-local with GIT_TRACE_PACKFILE");

    let bare = work.join("bare.git");
    // Direct `refs/heads/*` mapping, ZERO `refs/remotes/origin/*`.
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/main"], &bare).stdout
        )
        .trim(),
        main_oid
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(&["rev-parse", "refs/heads/topic"], &bare).stdout
        )
        .trim(),
        topic_oid
    );
    assert_eq!(
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &bare).stdout).trim(),
        main_oid
    );
    let remote_refs = run_libra_command(&["for-each-ref", "refs/remotes"], &bare);
    assert!(
        String::from_utf8_lossy(&remote_refs.stdout)
            .trim()
            .is_empty(),
        "bare clone must not have refs/remotes/*: {}",
        String::from_utf8_lossy(&remote_refs.stdout)
    );
    // Config: `remote.origin.url` present, `remote.origin.fetch` and `branch.main.remote` absent.
    assert_cli_success(
        &run_libra_command(&["config", "get", "remote.origin.url"], &bare),
        "remote.origin.url present",
    );
    assert!(
        !run_libra_command(&["config", "get", "remote.origin.fetch"], &bare)
            .status
            .success(),
        "bare clone must not write remote.origin.fetch"
    );
    assert!(
        !run_libra_command(&["config", "get", "branch.main.remote"], &bare)
            .status
            .success(),
        "bare clone must not write branch.main.remote"
    );

    // `GIT_TRACE_PACKFILE` wrote a valid raw PACK file.
    let pack_bytes = fs::read(&trace_pack).expect("read GIT_TRACE_PACKFILE");
    assert!(
        pack_bytes.len() > 32 && &pack_bytes[..4] == b"PACK",
        "GIT_TRACE_PACKFILE must start with PACK header, len={}",
        pack_bytes.len()
    );
    if std::process::Command::new("/usr/bin/git")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        let idx_check = std::process::Command::new("/usr/bin/git")
            .current_dir(work)
            .args(["index-pack", "--strict", trace_pack.to_str().unwrap()])
            .output()
            .expect("git index-pack");
        assert!(
            idx_check.status.success(),
            "GIT_TRACE_PACKFILE must be a valid packfile: {}",
            String::from_utf8_lossy(&idx_check.stderr)
        );
    }
}

#[test]
fn cfp01_clone_recurse_submodules_filter_propagation_and_reference_if_able() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let work = root.path();

    // 1. Submodule source repo.
    let sub_src = work.join("sub-src");
    fs::create_dir_all(&sub_src).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &sub_src), "init sub-src");
    run_libra_command(&["config", "set", "user.name", "CFP01"], &sub_src);
    run_libra_command(
        &["config", "set", "user.email", "cfp01@example.com"],
        &sub_src,
    );
    fs::write(sub_src.join("lib.txt"), "submodule-payload\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "lib.txt"], &sub_src), "add lib");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "sub c1", "--no-verify"], &sub_src),
        "commit sub",
    );

    // 2. Superproject with submodule `sub`.
    let super_src = work.join("super-src");
    fs::create_dir_all(&super_src).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &super_src), "init super-src");
    run_libra_command(&["config", "set", "user.name", "CFP01"], &super_src);
    run_libra_command(
        &["config", "set", "user.email", "cfp01@example.com"],
        &super_src,
    );
    fs::write(super_src.join("root.txt"), "super-payload\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "root.txt"], &super_src),
        "add root",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "super c1", "--no-verify"], &super_src),
        "commit super c1",
    );
    let sub_url = path_to_file_uri(&sub_src);
    assert_cli_success(
        &run_libra_command(&["submodule", "add", &sub_url, "sub"], &super_src),
        "submodule add sub",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "add sub", "--no-verify"], &super_src),
        "commit super add sub",
    );
    let super_url = path_to_file_uri(&super_src);

    // 3. Upfront validation guards for `--also-filter-submodules`.
    let err_no_filter = run_libra_command(
        &[
            "clone",
            "--recurse-submodules",
            "--also-filter-submodules",
            &super_url,
            "err-no-filter",
        ],
        work,
    );
    assert!(!err_no_filter.status.success());
    assert!(
        String::from_utf8_lossy(&err_no_filter.stderr).contains("requires '--filter'"),
        "stderr={}",
        String::from_utf8_lossy(&err_no_filter.stderr)
    );

    let err_no_rec = run_libra_command(
        &[
            "clone",
            "--filter=blob:none",
            "--also-filter-submodules",
            &super_url,
            "err-no-rec",
        ],
        work,
    );
    assert!(!err_no_rec.status.success());
    assert!(
        String::from_utf8_lossy(&err_no_rec.stderr).contains("requires '--recurse-submodules'"),
        "stderr={}",
        String::from_utf8_lossy(&err_no_rec.stderr)
    );

    // 4. `--filter=blob:none --recurse-submodules --also-filter-submodules` propagates filter.
    let dst_also = work.join("dst-also");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--filter=blob:none",
                "--recurse-submodules",
                "--also-filter-submodules",
                &super_url,
                dst_also.to_str().unwrap(),
            ],
            work,
        ),
        "clone --filter=blob:none --recurse-submodules --also-filter-submodules",
    );
    assert!(dst_also.join("sub/lib.txt").is_file());
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &dst_also
            )
            .stdout
        )
        .trim(),
        "blob:none"
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &dst_also.join("sub"),
            )
            .stdout
        )
        .trim(),
        "blob:none",
        "submodule must inherit partialclonefilter under --also-filter-submodules"
    );

    // 5. `-c clone.filterSubmodules=true` propagates filter; `--no-also-filter-submodules` overrides it.
    let dst_cfg_true = work.join("dst-cfg-true");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-c",
                "clone.filterSubmodules=true",
                "--filter=blob:none",
                "--recurse-submodules",
                &super_url,
                dst_cfg_true.to_str().unwrap(),
            ],
            work,
        ),
        "clone -c clone.filterSubmodules=true",
    );
    assert_eq!(
        String::from_utf8_lossy(
            &run_libra_command(
                &["config", "get", "remote.origin.partialclonefilter"],
                &dst_cfg_true.join("sub"),
            )
            .stdout
        )
        .trim(),
        "blob:none"
    );

    let dst_no_also = work.join("dst-no-also");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "-c",
                "clone.filterSubmodules=true",
                "--no-also-filter-submodules",
                "--filter=blob:none",
                "--recurse-submodules",
                &super_url,
                dst_no_also.to_str().unwrap(),
            ],
            work,
        ),
        "clone --no-also-filter-submodules overrides clone.filterSubmodules=true",
    );
    assert!(
        !run_libra_command(
            &["config", "get", "remote.origin.partialclonefilter"],
            &dst_no_also.join("sub"),
        )
        .status
        .success(),
        "--no-also-filter-submodules must disable submodule filter propagation"
    );

    // 6. `--recursive --reference-if-able`: gracefully skips missing submodule alternate,
    //    and borrows submodule objects when the reference superproject has `sub` populated.
    let ref_unpop = work.join("ref-unpop");
    assert_cli_success(
        &run_libra_command(&["clone", &super_url, ref_unpop.to_str().unwrap()], work),
        "clone unpopulated ref superproject",
    );
    let dst_ref_missing_sub = work.join("dst-ref-missing-sub");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--recursive",
                &format!("--reference-if-able={}", ref_unpop.display()),
                &super_url,
                dst_ref_missing_sub.to_str().unwrap(),
            ],
            work,
        ),
        "clone --recursive --reference-if-able with missing submodule in reference",
    );
    assert!(dst_ref_missing_sub.join("sub/lib.txt").is_file());
    assert!(
        dst_ref_missing_sub
            .join(".libra/objects/info/alternates")
            .exists(),
        "superproject should borrow from ref-unpop"
    );
    assert!(
        !dst_ref_missing_sub
            .join("sub/.libra/objects/info/alternates")
            .exists(),
        "missing submodule alternate should be skipped gracefully"
    );

    // Reference WITH `sub` populated (`super_src` itself!) propagates alternate to `sub`.
    let dst_ref_pop_sub = work.join("dst-ref-pop-sub");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--recursive",
                &format!("--reference-if-able={}", super_src.display()),
                &super_url,
                dst_ref_pop_sub.to_str().unwrap(),
            ],
            work,
        ),
        "clone --recursive --reference-if-able with populated submodule in reference",
    );
    assert!(
        dst_ref_pop_sub
            .join("sub/.libra/objects/info/alternates")
            .exists(),
        "populated submodule in reference should register submodule alternate"
    );
}

#[test]
fn cfp14_partial_clone_dissociate_fails_closed_on_corrupt_alternate_and_allows_missing() {
    use crate::command::{assert_cli_success, init_repo_via_cli, run_libra_command};
    let dir = tempdir().expect("tempdir");
    let work = dir.path();

    let src = work.join("src");
    fs::create_dir_all(&src).expect("mkdir src");
    init_repo_via_cli(&src);
    run_libra_command(&["config", "set", "user.name", "CFP14"], &src);
    run_libra_command(&["config", "set", "user.email", "cfp14@example.com"], &src);
    fs::write(src.join("data.txt"), "hello partial dissociate\n").expect("write data.txt");
    assert_cli_success(&run_libra_command(&["add", "data.txt"], &src), "add");
    assert_cli_success(
        &run_libra_command(&["commit", "--no-gpg-sign", "-m", "init"], &src),
        "commit",
    );
    let blob_oid =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD:data.txt"], &src).stdout)
            .trim()
            .to_string();
    assert_eq!(blob_oid.len(), 40);

    // 1. Partial clone (`--filter=blob:none`) with an empty reference repo + `--dissociate`
    //    succeeds when the omitted blob is genuinely absent (`ObjectNotFound`), and removes
    //    `objects/info/alternates`.
    let empty_ref = work.join("empty-ref");
    fs::create_dir_all(&empty_ref).expect("mkdir empty-ref");
    init_repo_via_cli(&empty_ref);
    let dst_ok = work.join("dst-ok");
    let ok_out = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--no-checkout",
            "--filter=blob:none",
            "--reference",
            empty_ref.to_str().unwrap(),
            "--dissociate",
            src.to_str().unwrap(),
            dst_ok.to_str().unwrap(),
        ],
        work,
    );
    assert_cli_success(
        &ok_out,
        "partial clone --reference --dissociate should succeed when omitted blob is absent",
    );
    assert!(
        !dst_ok.join(".libra/objects/info/alternates").exists(),
        "successful partial --dissociate must remove objects/info/alternates"
    );

    // 2. Partial clone (`--filter=blob:none`) whose reference alternate contains a CORRUPT
    //    loose file for the omitted blob must FAIL CLOSED during `--dissociate`.
    let corrupt_ref = work.join("corrupt-ref");
    fs::create_dir_all(&corrupt_ref).expect("mkdir corrupt-ref");
    init_repo_via_cli(&corrupt_ref);
    let corrupt_blob_path = corrupt_ref
        .join(".libra/objects")
        .join(&blob_oid[..2])
        .join(&blob_oid[2..]);
    fs::create_dir_all(corrupt_blob_path.parent().expect("fanout")).expect("mkdir fanout");
    fs::write(&corrupt_blob_path, b"corrupt-alternate-object").expect("write corrupt blob");

    let dst_fail = work.join("dst-fail");
    let fail_out = run_libra_command(
        &[
            "clone",
            "--no-local",
            "--no-checkout",
            "--filter=blob:none",
            "--reference",
            corrupt_ref.to_str().unwrap(),
            "--dissociate",
            src.to_str().unwrap(),
            dst_fail.to_str().unwrap(),
        ],
        work,
    );
    assert!(
        !fail_out.status.success(),
        "partial clone --dissociate must fail closed on corrupt alternate object; stdout={} stderr={}",
        String::from_utf8_lossy(&fail_out.stdout),
        String::from_utf8_lossy(&fail_out.stderr),
    );
    let stderr = String::from_utf8_lossy(&fail_out.stderr);
    assert!(
        stderr.contains("--dissociate") || stderr.contains("corrupt"),
        "failure must explain dissociation error: {stderr}"
    );
}

/// CFP-17 AC2 & AC3 (#756 / `t6421#3` TC-0735 `objects-many`): general sparse
/// partial-clone merge with multiple renamed directories, file modifications,
/// 3-way content merges, untouched out-of-cone blobs left unfetched, and
/// `GIT_TRACE2_PERF` `fetch_count` telemetry.
#[test]
fn test_clone_sparse_partial_merge_objects_many_t6421_3() {
    use crate::command::{
        assert_cli_success, configure_identity_via_cli, run_libra_command,
        run_libra_command_with_env,
    };

    let source = tempdir().expect("source");
    let sp = source.path();
    assert_cli_success(&run_libra_command(&["init"], sp), "init source");
    configure_identity_via_cli(sp);

    fs::create_dir_all(sp.join("dir1")).expect("mkdir dir1");
    fs::create_dir_all(sp.join("dir2")).expect("mkdir dir2");
    fs::create_dir_all(sp.join("shared")).expect("mkdir shared");
    fs::create_dir_all(sp.join("untouched")).expect("mkdir untouched");

    fs::write(sp.join("top.txt"), "top-base\n").expect("write top");
    fs::write(sp.join("dir1/f1.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n").expect("write f1");
    fs::write(sp.join("dir1/f2.txt"), "f2-content\n").expect("write f2");
    fs::write(sp.join("dir2/g1.txt"), "g1-content\n").expect("write g1");
    fs::write(sp.join("dir2/g2.txt"), "g2-content\n").expect("write g2");
    fs::write(
        sp.join("shared/mod.txt"),
        "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n",
    )
    .expect("write shared/mod.txt");
    fs::write(sp.join("untouched/u1.txt"), "untouched-one\n").expect("write u1");
    fs::write(sp.join("untouched/u2.txt"), "untouched-two\n").expect("write u2");
    fs::write(sp.join("untouched/u3.txt"), "untouched-three\n").expect("write u3");

    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "add O");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "O", "--no-verify"], sp),
        "commit O",
    );
    assert_cli_success(&run_libra_command(&["branch", "A"], sp), "branch A");
    assert_cli_success(
        &run_libra_command(&["branch", "B-many"], sp),
        "branch B-many",
    );

    // Branch A: rename TWO directories (`dir1/`->`folder1/`, `dir2/`->`folder2/`),
    // modify `folder1/f1.txt` (inexact rename), and edit top of `shared/mod.txt`.
    assert_cli_success(&run_libra_command(&["switch", "A"], sp), "switch A");
    fs::rename(sp.join("dir1"), sp.join("folder1")).expect("rename dir1->folder1");
    fs::rename(sp.join("dir2"), sp.join("folder2")).expect("rename dir2->folder2");
    fs::write(
        sp.join("folder1/f1.txt"),
        "1\n2\n3\n4\n5\n6\n7\n8\nA-line\n",
    )
    .expect("edit f1");
    fs::write(
        sp.join("shared/mod.txt"),
        "A-top\nl2\nl3\nl4\nl5\nl6\nl7\nl8\n",
    )
    .expect("edit shared on A");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "stage A");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "A", "--no-verify"], sp),
        "commit A",
    );

    // Branch B-many: add files into both original dirs, edit bottom of `shared/mod.txt`,
    // and edit in-cone `top.txt`.
    assert_cli_success(
        &run_libra_command(&["switch", "B-many"], sp),
        "switch B-many",
    );
    fs::write(sp.join("dir1/new1.txt"), "new-in-dir1\n").expect("write new1");
    fs::write(sp.join("dir2/new2.txt"), "new-in-dir2\n").expect("write new2");
    fs::write(
        sp.join("shared/mod.txt"),
        "l1\nl2\nl3\nl4\nl5\nl6\nl7\nB-bottom\n",
    )
    .expect("edit shared on B-many");
    fs::write(sp.join("top.txt"), "top-from-B-many\n").expect("edit top on B-many");
    assert_cli_success(&run_libra_command(&["add", "-A"], sp), "stage B-many");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "B-many", "--no-verify"], sp),
        "commit B-many",
    );

    let rev_parse = |repo: &std::path::Path, spec: &str| {
        let out = run_libra_command(&["rev-parse", spec], repo);
        assert_cli_success(&out, "rev-parse");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    let untouched_oids: Vec<String> = ["untouched/u1.txt", "untouched/u2.txt", "untouched/u3.txt"]
        .into_iter()
        .map(|path| rev_parse(sp, &format!("A:{path}")))
        .collect();

    let dest_root = tempdir().expect("dest root");
    let dest = dest_root.path().join("sparse_partial");
    let source_url = format!("file://{}", sp.display());
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--sparse",
                "--filter=blob:none",
                "--branch",
                "A",
                &source_url,
                dest.to_str().unwrap(),
            ],
            dest_root.path(),
        ),
        "clone --sparse --filter=blob:none --branch A",
    );
    assert!(
        dest.join(".libra/info/sparse-checkout").is_file(),
        "clone --sparse must persist .libra/info/sparse-checkout"
    );
    configure_identity_via_cli(&dest);
    let _ = run_libra_command(&["config", "set", "commit.gpgSign", "false"], &dest);
    let _ = run_libra_command(&["config", "set", "vault.signing", "false"], &dest);

    let trace_path = dest_root.path().join("trace2-perf.log");
    let merge = run_libra_command_with_env(
        &[
            "-c",
            "merge.directoryRenames=true",
            "merge",
            "--no-stat",
            "--no-progress",
            "origin/B-many",
        ],
        &dest,
        &[("GIT_TRACE2_PERF", trace_path.to_str().unwrap())],
    );
    assert_cli_success(&merge, "CFP-17 general sparse partial-clone merge B-many");

    // Verify `GIT_TRACE2_PERF` emitted `promisor` / `fetch_count`.
    let trace_text = fs::read_to_string(&trace_path).expect("read GIT_TRACE2_PERF log");
    assert!(
        trace_text.contains("promisor") && trace_text.contains("..fetch_count:"),
        "expected GIT_TRACE2_PERF promisor fetch_count telemetry, got:\n{trace_text}"
    );

    // Verify untouched out-of-cone blobs were NEVER fetched!
    for oid in &untouched_oids {
        assert!(
            !run_libra_command(&["--offline", "cat-file", "-e", oid], &dest)
                .status
                .success(),
            "untouched out-of-cone blob {oid} must NOT have been fetched"
        );
    }

    // Verify both directory renames relocated new files into `folder1/` and `folder2/`
    // with `skip-worktree` set and absent from disk.
    let ls_t = run_libra_command(&["ls-files", "-t"], &dest);
    assert_cli_success(&ls_t, "ls-files -t");
    let ls_text = String::from_utf8_lossy(&ls_t.stdout);
    assert!(
        ls_text.contains("H top.txt"),
        "top.txt stays in cone:\n{ls_text}"
    );
    assert!(
        ls_text.contains("S folder1/new1.txt"),
        "folder1/new1.txt relocated out of cone:\n{ls_text}"
    );
    assert!(
        ls_text.contains("S folder2/new2.txt"),
        "folder2/new2.txt relocated out of cone:\n{ls_text}"
    );
    assert!(
        ls_text.contains("S shared/mod.txt"),
        "shared/mod.txt merged out of cone:\n{ls_text}"
    );
    assert!(!dest.join("folder1").exists());
    assert!(!dest.join("folder2").exists());
    assert!(!dest.join("shared").exists());
    assert!(!dest.join("untouched").exists());

    // In-cone `top.txt` was materialized with `B-many`'s updated content.
    assert_eq!(
        fs::read_to_string(dest.join("top.txt")).expect("read top.txt"),
        "top-from-B-many\n"
    );

    // 3-way merged out-of-cone `shared/mod.txt` has BOTH sides' edits in HEAD!
    let merged_shared = run_libra_command(
        &["--offline", "cat-file", "-p", "HEAD:shared/mod.txt"],
        &dest,
    );
    assert_cli_success(&merged_shared, "cat-file HEAD:shared/mod.txt");
    assert_eq!(
        String::from_utf8_lossy(&merged_shared.stdout),
        "A-top\nl2\nl3\nl4\nl5\nl6\nl7\nB-bottom\n"
    );
}

fn verify_local_clone_filter_policy(env: &[(&str, &str)]) {
    use crate::command::{assert_cli_success, run_libra_command_with_env};

    let root = tempdir().expect("tempdir");
    let src = root.path().join("src");
    fs::create_dir_all(src.join("sub")).expect("mkdir src/sub");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &src, env),
        "init source",
    );
    for (k, v) in [
        ("user.name", "Local Filter"),
        ("user.email", "local-filter@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, env),
            k,
        );
    }
    fs::write(src.join("root.txt"), "root\n").expect("write root.txt");
    fs::write(src.join("sub/deep.txt"), "deep\n").expect("write deep.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "root.txt", "sub/deep.txt"], &src, env),
        "add files",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], &src, env),
        "commit c1",
    );

    let url = format!("file://{}", src.display());

    // 1. Compatibility guard: unconfigured local source allows `clone --filter=blob:none`.
    let dst_unconf = root.path().join("dst-unconfigured");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "clone",
                "--bare",
                "--filter=blob:none",
                &url,
                dst_unconf.to_str().unwrap(),
            ],
            root.path(),
            env,
        ),
        "unconfigured local filter clone must remain permissive",
    );

    // 2. Explicit `uploadpack.allowfilter = false` refuses `--filter` on local clone.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "uploadpack.allowfilter", "false"],
            &src,
            env,
        ),
        "set allowfilter=false",
    );
    let dst_denied = root.path().join("dst-denied");
    let denied = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=blob:none",
            &url,
            dst_denied.to_str().unwrap(),
        ],
        root.path(),
        env,
    );
    assert!(
        !denied.status.success(),
        "allowfilter=false must reject --filter"
    );
    assert!(
        String::from_utf8_lossy(&denied.stderr).contains("not allowed"),
        "expected policy denial message, got: {}",
        String::from_utf8_lossy(&denied.stderr)
    );
    assert!(
        !dst_denied.exists(),
        "failed clone must clean up destination"
    );

    // 3. Configure `uploadpackfilter.*` policy without `uploadpack.allowfilter`: strictly enforced.
    let _ = run_libra_command_with_env(&["config", "unset", "uploadpack.allowfilter"], &src, env);
    for (k, v) in [
        ("uploadpackfilter.allow", "false"),
        ("uploadpackfilter.blob:none.allow", "true"),
        ("uploadpackfilter.tree.maxDepth", "1"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &src, env),
            k,
        );
    }
    let dst_blob_ok = root.path().join("dst-blob-ok");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "clone",
                "--bare",
                "--filter=blob:none",
                &url,
                dst_blob_ok.to_str().unwrap(),
            ],
            root.path(),
            env,
        ),
        "blob:none explicitly allowed",
    );
    let dst_tree_denied = root.path().join("dst-tree-denied");
    let tree_denied = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=tree:1",
            &url,
            dst_tree_denied.to_str().unwrap(),
        ],
        root.path(),
        env,
    );
    assert!(
        !tree_denied.status.success(),
        "tree falls back to uploadpackfilter.allow=false"
    );

    // 4. `uploadpackfilter.allow = true` allows `tree:1` and rejects `tree:2` & `combine:+tree:2`.
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "uploadpackfilter.allow", "true"],
            &src,
            env,
        ),
        "set uploadpackfilter.allow=true",
    );
    let dst_tree1 = root.path().join("dst-tree1");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "clone",
                "--bare",
                "--filter=tree:1",
                &url,
                dst_tree1.to_str().unwrap(),
            ],
            root.path(),
            env,
        ),
        "tree:1 within maxDepth=1",
    );
    let dst_tree2 = root.path().join("dst-tree2");
    let tree2 = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=tree:2",
            &url,
            dst_tree2.to_str().unwrap(),
        ],
        root.path(),
        env,
    );
    assert!(!tree2.status.success(), "tree:2 exceeds maxDepth=1");
    assert!(
        String::from_utf8_lossy(&tree2.stderr).contains("exceeds maxDepth 1"),
        "stderr={}",
        String::from_utf8_lossy(&tree2.stderr)
    );

    let dst_combine2 = root.path().join("dst-combine2");
    let combine2 = run_libra_command_with_env(
        &[
            "clone",
            "--bare",
            "--filter=combine:blob:none+tree:2",
            &url,
            dst_combine2.to_str().unwrap(),
        ],
        root.path(),
        env,
    );
    assert!(
        !combine2.status.success(),
        "combine with tree:2 exceeds maxDepth=1"
    );
    assert!(
        String::from_utf8_lossy(&combine2.stderr).contains("exceeds maxDepth 1"),
        "stderr={}",
        String::from_utf8_lossy(&combine2.stderr)
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn test_local_clone_filter_policy_sqlite() {
    verify_local_clone_filter_policy(&[("LIBRA_STORAGE_BACKEND", "sqlite")]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn test_local_clone_filter_policy_redb() {
    verify_local_clone_filter_policy(&[("LIBRA_STORAGE_BACKEND", "redb")]);
}

#[test]
fn test_local_clone_filter_policy_git_source() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let git_src = root.path().join("git-src");
    fs::create_dir_all(git_src.join("sub")).expect("mkdir git-src");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&git_src)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_src)
            .args(["config", "user.name", "G"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_src)
            .args(["config", "user.email", "g@example.com"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(git_src.join("a.txt"), "a\n").unwrap();
    fs::write(git_src.join("sub/b.txt"), "b\n").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_src)
            .args(["add", "a.txt", "sub/b.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_src)
            .args(["commit", "-q", "-m", "c1"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_src)
            .args(["config", "uploadpackfilter.tree.maxDepth", "1"])
            .status()
            .unwrap()
            .success()
    );

    let url = format!("file://{}", git_src.display());
    let dst_ok = root.path().join("dst-ok");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                "--filter=tree:1",
                &url,
                dst_ok.to_str().unwrap(),
            ],
            root.path(),
        ),
        "git source tree:1 within maxDepth 1",
    );

    let dst_bad = root.path().join("dst-bad");
    let bad = run_libra_command(
        &[
            "clone",
            "--bare",
            "--filter=tree:2",
            &url,
            dst_bad.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(!bad.status.success(), "git source tree:2 must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("exceeds maxDepth 1"),
        "stderr={}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

fn verify_promisor_quiet_pty(env: &[(&str, &str)]) {
    use crate::command::{assert_cli_success, run_libra_command_with_env};

    let root = tempdir().expect("tempdir");
    let source = root.path().join("src");
    fs::create_dir_all(&source).expect("mkdir src");
    assert_cli_success(
        &run_libra_command_with_env(&["init"], &source, env),
        "init source",
    );
    for (k, v) in [
        ("user.name", "Promisor Quiet"),
        ("user.email", "promisor@example.com"),
        ("commit.gpgSign", "false"),
        ("vault.signing", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", k, v], &source, env),
            k,
        );
    }
    fs::write(source.join("a.txt"), "alpha\n").expect("write a.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "a.txt"], &source, env),
        "add a.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c1", "--no-verify"], &source, env),
        "commit c1",
    );
    let s1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &source, env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["rm", "a.txt"], &source, env),
        "rm a.txt",
    );
    fs::write(source.join("b.txt"), "beta\n").expect("write b.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "b.txt"], &source, env),
        "add b.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c2", "--no-verify"], &source, env),
        "commit c2",
    );

    let url = format!("file://{}", source.display());
    let clone_partial = |name: &str| {
        let dest = root.path().join(name);
        let out = run_libra_command_with_env(
            &[
                "clone",
                "--bare",
                "--filter=blob:none",
                &url,
                dest.to_str().unwrap(),
            ],
            root.path(),
            env,
        );
        assert_cli_success(&out, name);
        dest
    };

    let libra = env!("CARGO_BIN_EXE_libra");
    let spec = format!("{s1}:a.txt");

    // 1. `promisor.quiet = true` silences `"Receiving objects"` even on a PTY.
    let d_quiet = clone_partial("d-quiet");
    assert_cli_success(
        &run_libra_command_with_env(&["config", "set", "promisor.quiet", "true"], &d_quiet, env),
        "set promisor.quiet=true",
    );
    let out_quiet = root.path().join("out-quiet.txt");
    let (ok_quiet, term_quiet) = run_libra_in_pty_with_stdout_file_and_env(
        &[libra, "cat-file", "-p", &spec],
        &d_quiet,
        &out_quiet,
        env,
    );
    assert!(ok_quiet, "pty cat-file failed: {term_quiet}");
    assert_eq!(fs::read_to_string(&out_quiet).unwrap(), "alpha\n");
    assert!(
        !term_quiet.contains("Receiving objects"),
        "promisor.quiet=true must suppress lazy fetch progress on PTY: {term_quiet}"
    );

    // 2. `promisor.quiet = false` retains `"Receiving objects"` on a PTY.
    let d_loud = clone_partial("d-loud");
    assert_cli_success(
        &run_libra_command_with_env(&["config", "set", "promisor.quiet", "false"], &d_loud, env),
        "set promisor.quiet=false",
    );
    let out_loud = root.path().join("out-loud.txt");
    let (ok_loud, term_loud) = run_libra_in_pty_with_stdout_file_and_env(
        &[libra, "cat-file", "-p", &spec],
        &d_loud,
        &out_loud,
        env,
    );
    assert!(ok_loud, "pty cat-file failed: {term_loud}");
    assert_eq!(fs::read_to_string(&out_loud).unwrap(), "alpha\n");
    assert!(
        term_loud.contains("Receiving objects"),
        "promisor.quiet=false must report progress on PTY: {term_loud}"
    );

    // 3. Invalid `promisor.quiet` value fails closed during lazy fetch.
    let d_bad = clone_partial("d-bad");
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "set", "promisor.quiet", "invalid-bool"],
            &d_bad,
            env,
        ),
        "set invalid promisor.quiet",
    );
    let bad = run_libra_command_with_env(&["cat-file", "-p", &spec], &d_bad, env);
    assert!(
        !bad.status.success(),
        "invalid promisor.quiet must fail closed"
    );
    let stderr_bad = String::from_utf8_lossy(&bad.stderr);
    assert!(
        stderr_bad.contains("promisor.quiet") || stderr_bad.contains("unreadable object"),
        "expected promisor.quiet or unreadable-object failure on stderr, got: {stderr_bad}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn test_promisor_quiet_pty_sqlite() {
    verify_promisor_quiet_pty(&[("LIBRA_STORAGE_BACKEND", "sqlite")]);
}

#[cfg(feature = "storage-redb")]
#[test]
fn test_promisor_quiet_pty_redb() {
    verify_promisor_quiet_pty(&[("LIBRA_STORAGE_BACKEND", "redb")]);
}

#[test]
fn test_promisor_quiet_cli_override_pty_e2e() {
    use crate::command::{assert_cli_success, run_libra_command};

    let root = tempdir().expect("tempdir");
    let source = root.path().join("src");
    fs::create_dir_all(&source).expect("mkdir src");
    assert_cli_success(&run_libra_command(&["init"], &source), "init");
    run_libra_command(&["config", "set", "user.name", "t"], &source);
    run_libra_command(&["config", "set", "user.email", "t@t"], &source);
    fs::write(source.join("a.txt"), "alpha\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "a.txt"], &source), "add a");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c1", "--no-verify"], &source),
        "c1",
    );
    let s1 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &source).stdout)
        .trim()
        .to_string();
    assert_cli_success(&run_libra_command(&["rm", "a.txt"], &source), "rm a");
    fs::write(source.join("b.txt"), "beta\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "b.txt"], &source), "add b");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "c2", "--no-verify"], &source),
        "c2",
    );

    let url = format!("file://{}", source.display());
    let dest = root.path().join("dest");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--bare",
                "--filter=blob:none",
                &url,
                dest.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone",
    );
    let libra = env!("CARGO_BIN_EXE_libra");
    let out_file = root.path().join("out.txt");
    let (ok, term) = run_libra_in_pty_with_stdout_file(
        &[
            libra,
            "-c",
            "promisor.quiet=true",
            "cat-file",
            "-p",
            &format!("{s1}:a.txt"),
        ],
        &dest,
        &out_file,
    );
    assert!(ok, "pty -c promisor.quiet=true failed: {term}");
    assert_eq!(fs::read_to_string(&out_file).unwrap(), "alpha\n");
    assert!(
        !term.contains("Receiving objects"),
        "expected quiet PTY: {term}"
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r16_open_sqlite_pair(
    path: &Path,
) -> (sea_orm::DatabaseConnection, sea_orm::DatabaseConnection) {
    use libra::internal::db;
    let path = path.to_str().expect("SQLite fixture path");
    let first = db::create_database(path)
        .await
        .expect("create fixture database");
    let second = db::establish_connection_for_role(path, db::DatabaseRole::Repository)
        .await
        .expect("open competing fixture connection");
    (first, second)
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r16_insert_reference(
    conn: &sea_orm::DatabaseConnection,
    kind: libra::internal::model::reference::ConfigKind,
    name: Option<&str>,
    commit: Option<&str>,
    remote: Option<&str>,
    worktree_id: Option<&str>,
) -> i64 {
    use libra::internal::model::reference;
    use sea_orm::{ActiveModelTrait, Set};
    reference::ActiveModel {
        name: Set(name.map(str::to_string)),
        kind: Set(kind),
        commit: Set(commit.map(str::to_string)),
        remote: Set(remote.map(str::to_string)),
        worktree_id: Set(worktree_id.map(str::to_string)),
        ..Default::default()
    }
    .insert(conn)
    .await
    .expect("insert reference fixture")
    .id
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r16_clone_head_and_branch_mutations_preserve_sqlite_transactions() {
    use libra::internal::{branch::BranchStoreError, db, head::Head, model::reference};
    use sea_orm::{ColumnTrait, ConnectionTrait, EntityTrait, QueryFilter};

    let root = tempdir().expect("transaction fixture");
    let (first, second) = r16_open_sqlite_pair(&root.path().join("libra.db")).await;
    r16_insert_reference(
        &first,
        reference::ConfigKind::Head,
        Some("main"),
        None,
        None,
        None,
    )
    .await;
    let detached = git_internal::hash::ObjectHash::from_hex_for_kind(
        git_internal::hash::HashKind::Sha1,
        "1111111111111111111111111111111111111111",
    )
    .expect("detached fixture OID");
    let error = command::clone::with_clone_failpoint_for_test(
        "head-update-before-commit",
        command::clone::clone_update_head_sqlite_for_test(&first, Head::Detached(detached), None),
    )
    .await
    .expect_err("post-update failure must roll back HEAD");
    assert!(error.to_string().contains("head-update-before-commit"));
    assert!(matches!(
        Head::current_result_with_conn(&first).await.expect("read rolled-back HEAD"),
        Head::Branch(name) if name == "main"
    ));
    first
        .execute_unprepared(
            "UPDATE reference SET name = 'initial' \
             WHERE kind = 'Head' AND worktree_id IS NULL",
        )
        .await
        .expect("move initial HEAD off the competing branch name");

    // A competing writer installs another worktree's checkout before mirror
    // HEAD setup can begin. Its eligibility check and mutation must share one
    // writer transaction rather than reading stale state before the commit.
    let competing = db::begin_write_transaction(&second)
        .await
        .expect("begin competing HEAD writer");
    // Insert through the transaction, not the pool handle used to create it.
    use sea_orm::{ActiveModelTrait, Set};
    reference::ActiveModel {
        name: Set(Some("main".to_string())),
        kind: Set(reference::ConfigKind::Head),
        commit: Set(None),
        remote: Set(None),
        worktree_id: Set(Some("other-worktree".to_string())),
        ..Default::default()
    }
    .insert(&competing)
    .await
    .expect("insert competing checkout inside its transaction");
    let writer = tokio::spawn({
        let first = first.clone();
        async move {
            command::clone::clone_update_head_sqlite_for_test(
                &first,
                Head::Branch("main".to_string()),
                None,
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !writer.is_finished(),
        "HEAD writer bypassed the SQLite writer lock"
    );
    competing
        .commit()
        .await
        .expect("commit competing HEAD writer");
    let error = writer
        .await
        .expect("join HEAD writer")
        .expect_err("mirror HEAD must observe the competing checkout");
    assert!(matches!(
        error,
        BranchStoreError::CheckedOutElsewhere { .. }
    ));

    r16_insert_reference(
        &first,
        reference::ConfigKind::Branch,
        Some("refs/remotes/origin/main"),
        Some("2222222222222222222222222222222222222222"),
        Some("origin"),
        None,
    )
    .await;
    let competing = db::begin_write_transaction(&second)
        .await
        .expect("begin competing branch writer");
    reference::Entity::delete_many()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq("refs/remotes/origin/main"))
        .filter(reference::Column::Remote.eq("origin"))
        .exec(&competing)
        .await
        .expect("delete branch in competing transaction");
    let writer = tokio::spawn({
        let first = first.clone();
        async move {
            command::clone::clone_delete_branch_sqlite_for_test(&first, "main", Some("origin"))
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !writer.is_finished(),
        "branch delete bypassed the writer lock"
    );
    competing
        .commit()
        .await
        .expect("commit competing branch deletion");
    let error = writer
        .await
        .expect("join branch writer")
        .expect_err("branch lookup and delete must see one committed state");
    assert!(matches!(error, BranchStoreError::NotFound(_)));

    r16_insert_reference(
        &first,
        reference::ConfigKind::Branch,
        Some("refs/remotes/origin/main"),
        Some("2222222222222222222222222222222222222222"),
        Some("origin"),
        None,
    )
    .await;
    let error = command::clone::with_clone_failpoint_for_test(
        "branch-delete-before-commit",
        command::clone::clone_delete_branch_sqlite_for_test(&first, "main", Some("origin")),
    )
    .await
    .expect_err("post-delete failure must roll back branch deletion");
    assert!(error.to_string().contains("branch-delete-before-commit"));
    assert!(
        libra::internal::branch::Branch::find_branch_result_with_conn(
            &first,
            "main",
            Some("origin"),
        )
        .await
        .expect("read rolled-back branch")
        .is_some()
    );
    first
        .close()
        .await
        .expect("close first transaction fixture");
    second
        .close()
        .await
        .expect("close second transaction fixture");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r16_clone_tag_cleanup_rolls_back_all_tags_and_reflogs() {
    use libra::internal::{
        db,
        model::{reference, reflog},
    };
    use sea_orm::{ActiveModelTrait, ConnectionTrait, EntityTrait, Set};

    let root = tempdir().expect("tag rollback fixture");
    let path = root.path().join("libra.db");
    let conn = db::create_database(path.to_str().expect("tag database path"))
        .await
        .expect("create tag database");
    for name in ["refs/tags/one", "refs/tags/two", "refs/tags/three"] {
        r16_insert_reference(
            &conn,
            reference::ConfigKind::Tag,
            Some(name),
            Some("3333333333333333333333333333333333333333"),
            None,
            None,
        )
        .await;
        reflog::ActiveModel {
            ref_name: Set(name.to_string()),
            old_oid: Set("0000000000000000000000000000000000000000".to_string()),
            new_oid: Set("3333333333333333333333333333333333333333".to_string()),
            timestamp: Set(0),
            committer_name: Set("R16".to_string()),
            committer_email: Set("r16@example.invalid".to_string()),
            action: Set("clone".to_string()),
            message: Set("fixture".to_string()),
            worktree_id: Set(None),
            ..Default::default()
        }
        .insert(&conn)
        .await
        .expect("insert tag reflog fixture");
    }
    r16_insert_reference(
        &conn,
        reference::ConfigKind::Branch,
        Some("main"),
        Some("3333333333333333333333333333333333333333"),
        None,
        None,
    )
    .await;
    r16_insert_reference(
        &conn,
        reference::ConfigKind::Tag,
        Some("legacy"),
        Some("3333333333333333333333333333333333333333"),
        None,
        None,
    )
    .await;
    for ref_name in ["HEAD", "refs/heads/main", "refs/tags/legacy"] {
        reflog::ActiveModel {
            ref_name: Set(ref_name.to_string()),
            old_oid: Set("0000000000000000000000000000000000000000".to_string()),
            new_oid: Set("3333333333333333333333333333333333333333".to_string()),
            timestamp: Set(0),
            committer_name: Set("R18".to_string()),
            committer_email: Set("r18@example.invalid".to_string()),
            action: Set("clone".to_string()),
            message: Set("fixture".to_string()),
            worktree_id: Set(None),
            ..Default::default()
        }
        .insert(&conn)
        .await
        .expect("insert protected reflog fixture");
    }
    conn.execute_unprepared(
        "CREATE TRIGGER r16_fail_second_tag_reflog BEFORE DELETE ON reflog \
         WHEN OLD.ref_name = 'refs/tags/two' BEGIN \
         SELECT RAISE(ABORT, 'injected second tag reflog failure'); END;",
    )
    .await
    .expect("install second-tag reflog fault");
    let error = command::clone::clone_clear_tags_sqlite_for_test(&conn)
        .await
        .expect_err("second-tag reflog deletion must fail");
    assert!(
        error
            .to_string()
            .contains("injected second tag reflog failure")
    );
    let rolled_back_refs = reference::Entity::find()
        .all(&conn)
        .await
        .expect("read refs after rollback");
    assert_eq!(
        rolled_back_refs.len(),
        5,
        "tag and branch deletions must roll back: {rolled_back_refs:?}"
    );
    for (kind, name) in [
        (reference::ConfigKind::Tag, Some("refs/tags/one")),
        (reference::ConfigKind::Tag, Some("refs/tags/two")),
        (reference::ConfigKind::Tag, Some("refs/tags/three")),
        (reference::ConfigKind::Tag, Some("legacy")),
        (reference::ConfigKind::Branch, Some("main")),
    ] {
        assert!(
            rolled_back_refs
                .iter()
                .any(|row| row.kind == kind && row.name.as_deref() == name),
            "missing surviving ref {name:?}"
        );
    }
    let rolled_back_reflogs = reflog::Entity::find()
        .all(&conn)
        .await
        .expect("read reflogs after rollback");
    assert_eq!(rolled_back_reflogs.len(), 6, "{rolled_back_reflogs:?}");
    for name in [
        "refs/tags/one",
        "refs/tags/two",
        "refs/tags/three",
        "refs/tags/legacy",
        "HEAD",
        "refs/heads/main",
    ] {
        assert!(
            rolled_back_reflogs.iter().any(|row| row.ref_name == name),
            "missing surviving reflog {name}"
        );
    }

    conn.execute_unprepared("DROP TRIGGER r16_fail_second_tag_reflog")
        .await
        .expect("remove second-tag reflog fault");
    for (name, remote, worktree_id, expected) in [
        (None, None, None, "missing or empty name"),
        (Some(""), None, None, "missing or empty name"),
        (
            Some("refs/tags/remote-scoped"),
            Some("origin"),
            None,
            "remote or worktree scope",
        ),
        (
            Some("refs/tags/worktree-scoped"),
            None,
            Some("worktree"),
            "remote or worktree scope",
        ),
        (Some("HEAD"), None, None, "invalid tag name"),
        (Some("ORIG_HEAD"), None, None, "invalid tag name"),
        (Some("refs/heads/main"), None, None, "invalid tag name"),
        (
            Some("refs/remotes/origin/main"),
            None,
            None,
            "invalid tag name",
        ),
        (Some("refs/tags/"), None, None, "invalid tag name"),
        (Some("refs/tags/foo.lock"), None, None, "invalid tag name"),
        (Some("refs/tags/a//b"), None, None, "invalid tag name"),
        (Some("refs/tags/.hidden"), None, None, "invalid tag name"),
        (Some(".hidden"), None, None, "invalid tag name"),
        (
            Some("refs/tags/releases/.candidate"),
            None,
            None,
            "invalid tag name",
        ),
        (Some("releases/.candidate"), None, None, "invalid tag name"),
        (Some("refs/tags/v1."), None, None, "invalid tag name"),
        (Some("v1."), None, None, "invalid tag name"),
        (Some("refs/tags/a:b"), None, None, "invalid tag name"),
        (Some("a:b"), None, None, "invalid tag name"),
        (Some("refs/tags/a~1"), None, None, "invalid tag name"),
        (Some("a~1"), None, None, "invalid tag name"),
        (Some("refs/tags/a^"), None, None, "invalid tag name"),
        (Some("a^"), None, None, "invalid tag name"),
        (Some("refs/tags/a?b"), None, None, "invalid tag name"),
        (Some("a?b"), None, None, "invalid tag name"),
        (Some("refs/tags/a*b"), None, None, "invalid tag name"),
        (Some("a*b"), None, None, "invalid tag name"),
        (Some("refs/tags/a[b"), None, None, "invalid tag name"),
        (Some("a[b"), None, None, "invalid tag name"),
    ] {
        conn.execute_unprepared("PRAGMA ignore_check_constraints = ON")
            .await
            .expect("permit malformed tag corruption fixture");
        let malformed = r16_insert_reference(
            &conn,
            reference::ConfigKind::Tag,
            name,
            Some("3333333333333333333333333333333333333333"),
            remote,
            worktree_id,
        )
        .await;
        conn.execute_unprepared("PRAGMA ignore_check_constraints = OFF")
            .await
            .expect("restore SQLite constraint checks");
        let error = command::clone::clone_clear_tags_sqlite_for_test(&conn)
            .await
            .expect_err("malformed or scoped tags must abort cleanup");
        assert!(
            error.to_string().contains("corrupt tag row") && error.to_string().contains(expected),
            "unexpected malformed-tag error: {error}"
        );
        let surviving = reference::Entity::find()
            .all(&conn)
            .await
            .expect("read tags after malformed-row rollback");
        assert_eq!(
            surviving.len(),
            6,
            "one malformed fixture plus valid tags and the branch"
        );
        for valid in [
            "refs/tags/one",
            "refs/tags/two",
            "refs/tags/three",
            "legacy",
            "main",
        ] {
            assert!(
                surviving
                    .iter()
                    .any(|tag| tag.name.as_deref() == Some(valid)),
                "valid ref {valid} was deleted by a transaction that later failed"
            );
        }
        let surviving_reflogs = reflog::Entity::find()
            .all(&conn)
            .await
            .expect("read reflogs after malformed-row rollback");
        assert_eq!(surviving_reflogs.len(), 6, "{surviving_reflogs:?}");
        for name in [
            "refs/tags/one",
            "refs/tags/two",
            "refs/tags/three",
            "refs/tags/legacy",
            "HEAD",
            "refs/heads/main",
        ] {
            assert!(
                surviving_reflogs.iter().any(|row| row.ref_name == name),
                "reflog {name} was deleted by a transaction that later failed"
            );
        }
        reference::Entity::delete_by_id(malformed)
            .exec(&conn)
            .await
            .expect("remove rejected malformed fixture");
    }
    command::clone::clone_clear_tags_sqlite_for_test(&conn)
        .await
        .expect("valid tag cleanup commits");
    let cleared = reference::Entity::find()
        .all(&conn)
        .await
        .expect("read refs after successful cleanup");
    assert!(
        cleared
            .iter()
            .all(|row| row.kind != reference::ConfigKind::Tag),
        "tag rows survived successful cleanup: {cleared:?}"
    );
    assert!(
        cleared.iter().any(|row| {
            row.kind == reference::ConfigKind::Branch && row.name.as_deref() == Some("main")
        }),
        "branch ref was deleted with the tags: {cleared:?}"
    );
    let cleared_reflogs = reflog::Entity::find()
        .all(&conn)
        .await
        .expect("read reflogs after successful cleanup");
    assert!(
        cleared_reflogs.iter().any(|row| row.ref_name == "HEAD"),
        "HEAD reflog was deleted: {cleared_reflogs:?}"
    );
    assert!(
        cleared_reflogs
            .iter()
            .any(|row| row.ref_name == "refs/heads/main"),
        "branch reflog was deleted: {cleared_reflogs:?}"
    );
    assert!(
        cleared_reflogs
            .iter()
            .all(|row| !row.ref_name.starts_with("refs/tags/")),
        "canonical tag reflogs survived successful cleanup: {cleared_reflogs:?}"
    );
    conn.close().await.expect("close tag rollback fixture");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r16_clone_partial_config_batch_rolls_back_every_required_key() {
    use libra::{
        internal::{config::ConfigKv, db},
        storage::{ConfigStore, SqliteConfigStore},
    };
    use sea_orm::ConnectionTrait;

    let operations = command::clone::clone_partial_clone_config_ops_for_test("origin", "blob:none");
    for failing in 0..operations.len() {
        let root = tempdir().expect("partial config rollback fixture");
        let path = root.path().join("libra.db");
        let conn = db::create_database(path.to_str().expect("partial database path"))
            .await
            .expect("create partial config database");
        let key = match &operations[failing] {
            libra::storage::ConfigBatchOp::Set { key, .. } => key.clone(),
            other => panic!("unexpected partial-clone operation: {other:?}"),
        };
        conn.execute_unprepared(&format!(
            "CREATE TRIGGER r16_fail_partial_config BEFORE INSERT ON config_kv \
             WHEN NEW.key = '{key}' BEGIN \
             SELECT RAISE(ABORT, 'injected partial config failure'); END;"
        ))
        .await
        .expect("install partial config fault");
        let store =
            SqliteConfigStore::from_connection(conn.clone(), db::DatabaseRole::Repository, false)
                .expect("construct production SQLite config store");
        store
            .apply_batch(&operations)
            .await
            .expect_err("each required key failure must abort the batch");
        for operation in &operations {
            let libra::storage::ConfigBatchOp::Set { key, .. } = operation else {
                continue;
            };
            assert!(
                ConfigKv::get_with_conn(&conn, key)
                    .await
                    .expect("read rolled-back partial config")
                    .is_none(),
                "{key} survived failure at operation {failing}"
            );
        }
        conn.close().await.expect("close partial config fixture");
    }
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
fn r17_run_admission_isolated_test(test_name: &str) {
    let child = Command::new(std::env::current_exe().expect("command test executable"))
        .args(["--exact", test_name, "--nocapture"])
        .env("SQR105_CLONE_ADMISSION_CHILD", "1")
        .output()
        .expect("run admission-isolated exact-test child");
    assert!(
        child.status.success()
            && String::from_utf8_lossy(&child.stdout).contains("completed clone admission child"),
        "admission child failed: {child:?}"
    );
    assert!(
        !libra::storage::capture_origin::admission_guards_active(),
        "the exact-test child must not install admission state in its parent"
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r16_clone_dissociation_tag_query_retires_failed_reconnect() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r16_clone_dissociation_tag_query_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r16_clone_dissociation_tag_query_retires_failed_reconnect",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r16_clone_dissociation_tag_query_child() {
    use libra::{
        internal::db,
        storage::capture_origin::{self, OpenLane},
    };

    let root = tempdir().expect("dissociation reconnect fixture");
    let repo = root.path().join("repo");
    super::assert_cli_success(
        &super::run_libra_command_with_env(
            &["init", "--vault=false"],
            &repo,
            &[("LIBRA_STORAGE_BACKEND", "sqlite")],
        ),
        "init dissociation reconnect repository",
    );
    let repo = fs::canonicalize(&repo).expect("canonicalize dissociation repository");
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    // Poison a retained pool to exercise the SQLite query body independently
    // of production backend dispatch and fresh cache acquisition. Retain the
    // borrower token before the fault so post-error accounting needs no query.
    let conn = db::get_db_conn_instance().await;
    let accounting = db::clone_test_pool_accounting(&conn)
        .await
        .expect("retain failed-reconnect accounting token")
        .expect("retained borrower accounting");
    let pool = conn.get_sqlite_connection_pool();
    pool.acquire()
        .await
        .expect("retain one cached SQLite borrower")
        .close()
        .await
        .expect("return retained SQLite borrower");
    pool.set_connect_options((*pool.connect_options()).clone().vfs("missing-sqr105-vfs"));
    assert!(matches!(
        libra::storage::runtime::detect_current_repo_backend()
            .expect("detect dissociation fixture backend"),
        libra::storage::StorageBackendKind::Sqlite
    ));
    let error = command::clone::clone_list_raw_tag_refs_sqlite_for_test(&conn)
        .await
        .expect_err("retained-pool SQLite tag query must return the VFS error");
    assert!(
        error.downcast_ref::<sea_orm::DbErr>().is_some(),
        "the query body must preserve its typed SeaORM error: {error:?}"
    );
    assert!(error.to_string().contains("missing-sqr105-vfs"), "{error}");
    assert_eq!(accounting.snapshot(), (false, 0));
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("subsequent admission succeeds after production-route failure");
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r17_clone_production_dispatch_returns_cache_errors_without_panicking() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r17_clone_production_dispatch_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r17_clone_production_dispatch_returns_cache_errors_without_panicking",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_init_sqlite_repo(label: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let root = tempdir().expect(label);
    let repo = root.path().join("repo");
    super::assert_cli_success(
        &super::run_libra_command_with_env(
            &["init", "--vault=false"],
            &repo,
            &[("LIBRA_STORAGE_BACKEND", "sqlite")],
        ),
        label,
    );
    let repo = fs::canonicalize(&repo).expect(label);
    (root, repo)
}

/// Unix keeps the admitted handle open across `rename`. Other platforms close
/// it first: SQLite does not share the file for delete, so an open-handle
/// rename cannot invalidate the cache there.
#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_invalidate_admitted_database(root: &std::path::Path, path: &std::path::Path) {
    use libra::internal::db;

    let replacement = root.join("replacement.db");
    let replacement_conn =
        db::create_database(replacement.to_str().expect("replacement database path"))
            .await
            .expect("create invalidated-cache replacement");
    // A bare schema has no HEAD row. Seed the unborn HEAD init writes so
    // recovery can exercise reflog insert and sparse missing-HEAD reporting
    // instead of panicking on a corrupt reference table.
    {
        use libra::internal::model::reference;
        use sea_orm::{ActiveModelTrait, Set};
        reference::ActiveModel {
            name: Set(Some("main".to_string())),
            kind: Set(reference::ConfigKind::Head),
            ..Default::default()
        }
        .insert(&replacement_conn)
        .await
        .expect("seed replacement HEAD");
    }
    replacement_conn
        .close()
        .await
        .expect("close invalidated-cache replacement");
    db::close_cached_db_conn_instance_for_path(&replacement)
        .await
        .expect("release the replacement database cache");
    #[cfg(unix)]
    {
        let _retained = db::get_db_conn_instance().await;
        fs::rename(&replacement, path).expect("replace the admitted database pathname");
        // The process cache retains the open pool after this binding drops.
        drop(_retained);
    }
    #[cfg(not(unix))]
    {
        let retained = db::get_db_conn_instance().await;
        retained
            .close()
            .await
            .expect("close the initial SQLite handle before replacement");
        db::close_cached_db_conn_instance_for_path(path)
            .await
            .expect("release the cached SQLite handle before replacement");
        fs::rename(&replacement, path).expect("replace the admitted database pathname");
    }
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_recover_admitted_database(path: &std::path::Path) {
    use libra::{
        internal::db,
        storage::capture_origin::{self, OpenLane},
    };

    capture_origin::clear_admission_guards();
    db::reset_db_conn_instance_for_path(path).await;
    capture_origin::install_admission_guard(path, OpenLane::Ordinary, false, false, true)
        .expect("subsequent admission succeeds after production-dispatch failure");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r17_clone_production_dispatch_child() {
    use libra::{
        internal::db,
        storage::capture_origin::{self, OpenLane},
    };

    let (root, repo) = r18_init_sqlite_repo("init production dispatch repository").await;
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("admit original production-dispatch database");
    r18_invalidate_admitted_database(root.path(), &path).await;

    let error = command::clone::clone_list_raw_tag_refs_for_test()
        .await
        .expect_err("invalidated production cache acquisition must return an ordinary error");
    let final_error = command::clone::clone_context_setup_error_for_test(
        "failed to list tags during --dissociate",
        &error,
    );
    let rendered = final_error.to_string();
    assert!(
        rendered.contains("failed to list tags during --dissociate")
            && rendered.contains("enumerate raw clone tag refs"),
        "final dissociation conversion dropped the operation context: {rendered}"
    );
    assert!(
        rendered.contains("replaced"),
        "final dissociation conversion dropped the replacement cause: {rendered}"
    );
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    capture_origin::clear_admission_guards();
    db::reset_db_conn_instance_for_path(&path).await;
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("subsequent admission succeeds after production-dispatch failure");
    let recovered = command::clone::clone_list_raw_tag_refs_for_test()
        .await
        .expect("production dispatch recovers with a valid database");
    assert!(recovered.is_empty(), "fresh repository has no raw tags");
    for operation in [
        "set up the bare clone database",
        "set up the clone database",
    ] {
        r18_invalidate_admitted_database(root.path(), &path).await;
        let setup_error = command::clone::clone_acquire_sqlite_for_test(operation)
            .await
            .expect_err("invalidated setup acquisition must return SetupFailed");
        r18_expect_cache_replacement(&setup_error, operation);
        r18_recover_admitted_database(&path).await;
    }
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
fn r18_expect_cache_replacement(error: &impl std::fmt::Display, context: &str) {
    let rendered = error.to_string();
    assert!(
        rendered.contains(context),
        "acquisition context missing from the final clone error: {rendered}"
    );
    assert!(
        rendered.contains("replaced"),
        "final clone error dropped the replacement cause: {rendered}"
    );
    assert!(
        !rendered.contains("no HEAD"),
        "storage failure was reported as a missing HEAD: {rendered}"
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r18_clone_partial_config_production_dispatch_returns_cache_errors_without_panicking() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r18_clone_partial_config_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r18_clone_partial_config_production_dispatch_returns_cache_errors_without_panicking",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_clone_partial_config_child() {
    use libra::{
        command::clone::CloneError,
        internal::{config::ConfigKv, db},
        storage::capture_origin::{self, OpenLane},
    };

    let (root, repo) = r18_init_sqlite_repo("init partial-config dispatch repository").await;
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("admit partial-config database");
    r18_invalidate_admitted_database(root.path(), &path).await;
    let error = command::clone::clone_set_partial_clone_config_for_test("origin", "blob:none")
        .await
        .expect_err("invalidated partial-config acquisition must return SetupFailed");
    assert!(matches!(error, CloneError::SetupFailed { .. }), "{error:?}");
    r18_expect_cache_replacement(&error, "persist partial-clone configuration");
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    r18_recover_admitted_database(&path).await;
    command::clone::clone_set_partial_clone_config_for_test("origin", "blob:none")
        .await
        .expect("partial-config production route recovers and persists");
    let db = db::get_db_conn_instance_for_path(&path)
        .await
        .expect("reopen recovered partial-config database");
    for (key, value) in [
        ("remote.origin.promisor", "true"),
        ("remote.origin.partialclonefilter", "blob:none"),
        ("extensions.partialClone", "origin"),
    ] {
        assert_eq!(
            ConfigKv::get_with_conn(&db, key)
                .await
                .expect("read recovered partial-config key")
                .expect("persisted partial-config key")
                .value,
            value
        );
    }
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r18_clone_bare_reflog_setup_returns_cache_errors_without_panicking() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r18_clone_reflog_child(
            "init bare reflog repository",
            "configure the bare clone repository",
            command::clone::clone_bare_setup_reflog_for_test(),
        )
        .await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r18_clone_bare_reflog_setup_returns_cache_errors_without_panicking",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r18_clone_ordinary_reflog_setup_returns_cache_errors_without_panicking() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r18_clone_reflog_child(
            "init ordinary reflog repository",
            "configure the ordinary clone repository",
            command::clone::clone_ordinary_setup_reflog_for_test(),
        )
        .await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r18_clone_ordinary_reflog_setup_returns_cache_errors_without_panicking",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_clone_reflog_child(
    label: &str,
    context: &str,
    failed: impl std::future::Future<Output = Result<(), command::clone::CloneError>>,
) {
    use libra::{
        command::clone::CloneError,
        internal::db,
        storage::capture_origin::{self, OpenLane},
    };

    let (root, repo) = r18_init_sqlite_repo(label).await;
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("admit reflog setup database");
    r18_invalidate_admitted_database(root.path(), &path).await;
    let error = failed
        .await
        .expect_err("invalidated reflog acquisition must return SetupFailed");
    assert!(matches!(error, CloneError::SetupFailed { .. }), "{error:?}");
    r18_expect_cache_replacement(&error, context);
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    r18_recover_admitted_database(&path).await;
    let recovered = if context.contains("bare") {
        command::clone::clone_bare_setup_reflog_for_test().await
    } else {
        command::clone::clone_ordinary_setup_reflog_for_test().await
    };
    recovered.expect("reflog setup acquisition recovers");
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r18_sparse_missing_head_reports_no_head() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        let (_root, repo) = r18_init_sqlite_repo("init missing-HEAD sparse repository").await;
        let _cwd = test::ChangeDirGuard::new(&repo);
        let error = command::clone::apply_sparse_cone_clone_for_test()
            .await
            .expect_err("an unborn HEAD cannot build a sparse index");
        assert!(
            error
                .to_string()
                .contains("the sparse clone has no HEAD to build the index from"),
            "{error}"
        );
        assert!(
            !error.to_string().contains("failed to resolve HEAD"),
            "missing HEAD was reported as a storage failure: {error}"
        );
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test("command::clone_test::r18_sparse_missing_head_reports_no_head");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r18_sparse_invalidated_cache_does_not_report_missing_head() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r18_sparse_invalidated_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r18_sparse_invalidated_cache_does_not_report_missing_head",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r18_sparse_invalidated_child() {
    use libra::{
        command::clone::CloneError,
        storage::capture_origin::{self, OpenLane},
    };

    let (root, repo) = r18_init_sqlite_repo("init invalidated sparse repository").await;
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("admit sparse database");
    r18_invalidate_admitted_database(root.path(), &path).await;
    let error = command::clone::apply_sparse_cone_clone_for_test()
        .await
        .expect_err("invalidated sparse HEAD lookup must return SetupFailed");
    assert!(matches!(error, CloneError::SetupFailed { .. }), "{error:?}");
    r18_expect_cache_replacement(&error, "failed to resolve HEAD for --sparse");
    assert!(
        !error.to_string().contains("no HEAD"),
        "invalidated sparse lookup reported a missing HEAD: {error}"
    );
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    r18_recover_admitted_database(&path).await;
    let recovered = command::clone::apply_sparse_cone_clone_for_test()
        .await
        .expect_err("recovered unborn HEAD is not a storage failure");
    assert!(
        recovered
            .to_string()
            .contains("the sparse clone has no HEAD to build the index from"),
        "{recovered}"
    );
    assert!(!recovered.to_string().contains("replaced"), "{recovered}");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r19_clone_reflog_insert_failure_rolls_back_without_panicking() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r19_clone_reflog_insert_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r19_clone_reflog_insert_failure_rolls_back_without_panicking",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r19_reflog_state(path: &std::path::Path) -> (Vec<(i64, String, String, String)>, bool) {
    use libra::internal::{config::ConfigKv, db};
    use sea_orm::{ConnectionTrait, Statement};

    let conn = db::get_db_conn_instance_for_path(path)
        .await
        .expect("open reflog rollback snapshot");
    let marker = ConfigKv::get_with_conn(&conn, "r19.business")
        .await
        .expect("read business marker")
        .is_some();
    let table = conn
        .query_one_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='reflog' LIMIT 1".to_string(),
        ))
        .await
        .expect("inspect sqlite_master before reading reflogs")
        .is_some();
    if !table {
        return (Vec::new(), marker);
    }
    let info = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "PRAGMA table_info('reflog')".to_string(),
        ))
        .await
        .expect("inspect reflog columns before reading rows");
    let columns: Vec<String> = info
        .into_iter()
        .map(|row| {
            row.try_get_by_index::<String>(1)
                .expect("reflog column name")
        })
        .collect();
    assert!(
        columns.iter().any(|column| column == "id"),
        "reflog table is missing its id column: {columns:?}"
    );
    let rows = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT id, ref_name, old_oid, new_oid FROM reflog ORDER BY id".to_string(),
        ))
        .await
        .expect("read reflogs");
    let rendered = rows
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<i64>(0).expect("reflog id"),
                row.try_get_by_index::<String>(1).expect("reflog ref"),
                row.try_get_by_index::<String>(2).expect("reflog old oid"),
                row.try_get_by_index::<String>(3).expect("reflog new oid"),
            )
        })
        .collect();
    (rendered, marker)
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r19_commit_sql(path: &std::path::Path, sql: &str) {
    use libra::internal::db;
    use sea_orm::ConnectionTrait;

    let conn = db::get_db_conn_instance_for_path(path)
        .await
        .expect("open reflog fixture");
    let txn = db::begin_write_transaction(&conn)
        .await
        .expect("begin reflog fixture write");
    txn.execute_unprepared(sql)
        .await
        .expect("apply reflog fixture sql");
    txn.commit().await.expect("commit reflog fixture sql");
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r19_clone_reflog_insert_child() {
    use libra::internal::db;

    const DELETE_HEAD: &str =
        "DELETE FROM reference WHERE kind = 'Head' AND remote IS NULL AND worktree_id IS NULL";
    const CORRUPT_HEAD: &str = "UPDATE reference SET name = NULL, `commit` = NULL WHERE kind = 'Head' AND remote IS NULL AND worktree_id IS NULL";

    struct Case {
        label: &'static str,
        insert_ref: bool,
        prepare: Option<&'static str>,
        mutate_head: Option<&'static str>,
        fail_operation: bool,
        failpoint: bool,
        expect_ok: bool,
        error_fragment: &'static str,
    }

    async fn run_case(case: Case) {
        use libra::command::clone::{CloneError, CloneReflogFixture};

        let Case {
            label,
            insert_ref,
            prepare,
            mutate_head,
            fail_operation,
            failpoint,
            expect_ok,
            error_fragment,
        } = case;
        let (_root, repo) = r18_init_sqlite_repo(label).await;
        let path = repo.join(".libra/libra.db");
        let _cwd = test::ChangeDirGuard::new(&repo);
        if let Some(sql) = prepare {
            r19_commit_sql(&path, sql).await;
        }
        let before = r19_reflog_state(&path).await;
        let fixture = if fail_operation {
            CloneReflogFixture::MarkerThenFail
        } else if let Some(sql) = mutate_head {
            CloneReflogFixture::MarkerThenSql(sql)
        } else {
            CloneReflogFixture::Marker
        };
        let future = command::clone::clone_with_reflog_sqlite_for_test(
            insert_ref,
            "configure the ordinary clone repository",
            fixture,
        );
        let result = if failpoint {
            command::clone::with_clone_failpoint_for_test("reflog-insert", future).await
        } else {
            future.await
        };
        if expect_ok {
            result.expect("insert_ref false must not panic or read HEAD");
            let (reflogs, marker) = r19_reflog_state(&path).await;
            assert!(
                marker,
                "successful reflog transaction dropped the business row"
            );
            assert!(
                reflogs.len() == before.0.len() + 1,
                "HEAD reflog was not recorded without reading HEAD: before {:?} after {reflogs:?}",
                before.0
            );
            assert!(
                reflogs.iter().any(|row| row.1 == "HEAD"),
                "missing HEAD reflog after insert_ref false: {reflogs:?}"
            );
        } else {
            let error = result.expect_err("reflog insertion failure must return SetupFailed");
            assert!(
                matches!(error, CloneError::SetupFailed { .. }),
                "unexpected reflog error: {error:?}"
            );
            let rendered = error.to_string();
            assert!(
                rendered.contains(error_fragment),
                "reflog failure dropped its cause: {rendered}"
            );
            assert!(
                rendered.contains("configure the ordinary clone repository"),
                "reflog failure dropped the operation context: {rendered}"
            );
            let after = r19_reflog_state(&path).await;
            assert_eq!(
                after, before,
                "business row or partial reflog survived rollback"
            );
        }
        db::reset_db_conn_instance_for_path(&path).await;
    }

    for case in [
        Case {
            label: "init missing-head reflog rollback",
            insert_ref: true,
            prepare: None,
            mutate_head: Some(DELETE_HEAD),
            fail_operation: false,
            failpoint: false,
            expect_ok: false,
            error_fragment: "HEAD reference is missing from storage",
        },
        Case {
            label: "init corrupt-head reflog rollback",
            insert_ref: true,
            prepare: None,
            mutate_head: Some(CORRUPT_HEAD),
            fail_operation: false,
            failpoint: false,
            expect_ok: false,
            error_fragment: "detached HEAD is missing commit hash",
        },
        Case {
            label: "init reflog-insert rollback",
            insert_ref: true,
            prepare: None,
            mutate_head: None,
            fail_operation: false,
            failpoint: true,
            expect_ok: false,
            error_fragment: "reflog-insert",
        },
        Case {
            label: "init absent-head insert-ref-false",
            insert_ref: false,
            prepare: Some(DELETE_HEAD),
            mutate_head: None,
            fail_operation: false,
            failpoint: false,
            expect_ok: true,
            error_fragment: "",
        },
        Case {
            label: "init corrupt-head insert-ref-false",
            insert_ref: false,
            prepare: Some(CORRUPT_HEAD),
            mutate_head: None,
            fail_operation: false,
            failpoint: false,
            expect_ok: true,
            error_fragment: "",
        },
        Case {
            label: "init corrupt-head insert-ref-false failure",
            insert_ref: false,
            prepare: Some(CORRUPT_HEAD),
            mutate_head: None,
            fail_operation: true,
            failpoint: false,
            expect_ok: false,
            error_fragment: "r19 operation failed before reflog insert",
        },
    ] {
        run_case(case).await;
    }
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[derive(Debug)]
struct R20ReflogLayout {
    columns: Vec<String>,
    index_sql: Vec<(String, String)>,
    index_columns: Vec<(String, Vec<String>)>,
    rows: Vec<(String, Option<String>)>,
    marker: bool,
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
impl R20ReflogLayout {
    fn has_index(&self, name: &str) -> bool {
        self.index_sql.iter().any(|(index, _)| index == name)
    }

    fn index_columns(&self, name: &str) -> &[String] {
        self.index_columns
            .iter()
            .find(|(index, _)| index == name)
            .map(|(_, columns)| columns.as_slice())
            .unwrap_or(&[])
    }
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r20_reflog_layout(path: &std::path::Path) -> R20ReflogLayout {
    use libra::internal::{config::ConfigKv, db};
    use sea_orm::{ConnectionTrait, Statement};

    let conn = db::get_db_conn_instance_for_path(path)
        .await
        .expect("open reflog schema snapshot");
    let marker = ConfigKv::get_with_conn(&conn, "r19.business")
        .await
        .expect("read schema business marker")
        .is_some();
    let table = conn
        .query_one_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='reflog' LIMIT 1".to_string(),
        ))
        .await
        .expect("inspect sqlite_master for reflog")
        .is_some();
    let columns = if table {
        conn.query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "PRAGMA table_info('reflog')".to_string(),
        ))
        .await
        .expect("inspect reflog columns")
        .into_iter()
        .map(|row| row.try_get_by_index::<String>(1).expect("reflog column"))
        .collect()
    } else {
        Vec::new()
    };
    let index_sql = conn
        .query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT name, sql FROM sqlite_master WHERE type='index' AND tbl_name='reflog' ORDER BY name"
                .to_string(),
        ))
        .await
        .expect("inspect reflog indexes")
        .into_iter()
        .filter_map(|row| {
            let name = row.try_get_by_index::<String>(0).expect("index name");
            row.try_get_by_index::<Option<String>>(1)
                .expect("index sql")
                .map(|sql| (name, sql))
        })
        .collect::<Vec<_>>();
    let mut index_columns = Vec::with_capacity(index_sql.len());
    for (name, _) in &index_sql {
        let mut ordered = conn
            .query_all_raw(Statement::from_string(
                sea_orm::DatabaseBackend::Sqlite,
                format!("PRAGMA index_info('{}')", name.replace('\'', "''")),
            ))
            .await
            .expect("inspect reflog index columns")
            .into_iter()
            .map(|row| {
                (
                    row.try_get_by_index::<i64>(0).expect("index seqno"),
                    row.try_get_by_index::<String>(2).expect("index column"),
                )
            })
            .collect::<Vec<_>>();
        ordered.sort_by_key(|(seqno, _)| *seqno);
        index_columns.push((
            name.clone(),
            ordered.into_iter().map(|(_, column)| column).collect(),
        ));
    }
    let rows = if table && columns.iter().any(|column| column == "worktree_id") {
        conn.query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT ref_name, worktree_id FROM reflog ORDER BY id".to_string(),
        ))
        .await
        .expect("read reflog rows")
        .into_iter()
        .map(|row| {
            (
                row.try_get_by_index::<String>(0).expect("reflog ref"),
                row.try_get_by_index::<Option<String>>(1)
                    .expect("reflog worktree"),
            )
        })
        .collect()
    } else if table {
        conn.query_all_raw(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "SELECT ref_name FROM reflog ORDER BY id".to_string(),
        ))
        .await
        .expect("read reflog rows without worktree_id")
        .into_iter()
        .map(|row| (row.try_get_by_index::<String>(0).expect("reflog ref"), None))
        .collect()
    } else {
        Vec::new()
    };
    R20ReflogLayout {
        columns,
        index_sql,
        index_columns,
        rows,
        marker,
    }
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
fn r20_assert_canonical_reflog(layout: &R20ReflogLayout) {
    assert_eq!(
        layout.columns,
        [
            "id",
            "ref_name",
            "old_oid",
            "new_oid",
            "committer_name",
            "committer_email",
            "timestamp",
            "action",
            "message",
            "worktree_id",
        ]
    );
    assert_eq!(
        layout.index_columns("idx_ref_name_timestamp"),
        ["ref_name".to_string(), "timestamp".to_string()],
        "idx_ref_name_timestamp columns: {:?}",
        layout.index_columns
    );
    assert_eq!(
        layout.index_columns("idx_reflog_worktree"),
        [
            "ref_name".to_string(),
            "worktree_id".to_string(),
            "timestamp".to_string(),
        ],
        "idx_reflog_worktree columns: {:?}",
        layout.index_columns
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
fn r20_assert_nullable_reflog_rows(layout: &R20ReflogLayout) {
    assert!(
        layout
            .rows
            .iter()
            .any(|(name, worktree)| name == "HEAD" && worktree.is_none()),
        "HEAD reflog missing or not nullable: {:?}",
        layout.rows
    );
    assert!(
        layout
            .rows
            .iter()
            .any(|(name, worktree)| name.starts_with("refs/heads/") && worktree.is_none()),
        "branch reflog missing or not nullable: {:?}",
        layout.rows
    );
    assert!(
        layout.rows.iter().all(|(_, worktree)| worktree.is_none()),
        "reflog worktree_id was not nullable: {:?}",
        layout.rows
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r20_clone_reflog_schema_recovery_restores_indexes_and_rolls_back() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r20_clone_reflog_schema_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r20_clone_reflog_schema_recovery_restores_indexes_and_rolls_back",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r20_clone_reflog_schema_child() {
    use libra::{
        command::clone::{CloneDdlScript, CloneDdlStep, CloneError, CloneReflogFixture},
        internal::db,
    };

    const INCOMPATIBLE_TABLE: &str = "CREATE TABLE reflog (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        ref_name TEXT NOT NULL,
        old_oid TEXT NOT NULL,
        new_oid TEXT NOT NULL,
        committer_name TEXT NOT NULL,
        committer_email TEXT NOT NULL,
        timestamp INTEGER NOT NULL,
        action TEXT NOT NULL,
        message TEXT NOT NULL
    )";

    async fn exercise(
        label: &str,
        setup: &[&str],
        failpoint: bool,
        steps: Option<Vec<CloneDdlStep>>,
    ) -> (
        Result<(), CloneError>,
        usize,
        R20ReflogLayout,
        R20ReflogLayout,
    ) {
        let (_root, repo) = r18_init_sqlite_repo(label).await;
        let path = repo.join(".libra/libra.db");
        let _cwd = test::ChangeDirGuard::new(&repo);
        for sql in setup {
            r19_commit_sql(&path, sql).await;
        }
        let before = r20_reflog_layout(&path).await;
        let script = steps.map(CloneDdlScript::new);
        let future = command::clone::clone_with_reflog_sqlite_for_test(
            true,
            "configure the ordinary clone repository",
            CloneReflogFixture::Marker,
        );
        let result = match script.clone() {
            Some(script) => {
                let scripted = command::clone::with_clone_ddl_script_for_test(script, future);
                if failpoint {
                    command::clone::with_clone_failpoint_for_test("reflog-insert", scripted).await
                } else {
                    scripted.await
                }
            }
            None if failpoint => {
                command::clone::with_clone_failpoint_for_test("reflog-insert", future).await
            }
            None => future.await,
        };
        let attempts = script.as_ref().map(|script| script.attempts()).unwrap_or(0);
        let after = r20_reflog_layout(&path).await;
        db::reset_db_conn_instance_for_path(&path).await;
        (result, attempts, before, after)
    }

    fn require_setup_failed(result: Result<(), CloneError>, fragment: &str) -> String {
        let error = result.expect_err("schema failure must return SetupFailed");
        assert!(
            matches!(error, CloneError::SetupFailed { .. }),
            "unexpected schema error: {error:?}"
        );
        let rendered = error.to_string();
        assert!(
            rendered.contains("configure the ordinary clone repository"),
            "schema failure dropped the operation context: {rendered}"
        );
        assert!(
            rendered.contains(fragment),
            "schema failure dropped its cause: {rendered}"
        );
        rendered
    }

    let (result, attempts, before, after) = exercise(
        "init missing reflog table",
        &["DROP TABLE reflog"],
        false,
        None,
    )
    .await;
    result.expect("missing reflog table must be recreated and committed");
    assert_eq!(attempts, 0);
    assert!(
        before.columns.is_empty(),
        "table was still present: {before:?}"
    );
    assert!(
        !before.marker,
        "business marker existed before the transaction"
    );
    assert!(after.marker, "business marker was not committed");
    r20_assert_canonical_reflog(&after);
    assert_eq!(
        after.rows.len(),
        2,
        "expected HEAD and branch reflogs: {:?}",
        after.rows
    );
    r20_assert_nullable_reflog_rows(&after);

    let (result, _, before, after) = exercise(
        "init missing reflog indexes",
        &[
            "DROP INDEX idx_ref_name_timestamp",
            "DROP INDEX idx_reflog_worktree",
        ],
        false,
        None,
    )
    .await;
    result.expect("missing reflog indexes must be restored");
    assert!(!before.has_index("idx_ref_name_timestamp"));
    assert!(!before.has_index("idx_reflog_worktree"));
    assert!(after.marker, "index repair rolled back the business marker");
    r20_assert_canonical_reflog(&after);
    assert_eq!(
        after.rows.len(),
        before.rows.len() + 2,
        "{:?} -> {:?}",
        before.rows,
        after.rows
    );
    r20_assert_nullable_reflog_rows(&after);

    let (result, _, before, after) = exercise(
        "init missing only timestamp index",
        &["DELETE FROM reflog", "DROP INDEX idx_ref_name_timestamp"],
        false,
        None,
    )
    .await;
    result.expect("a lone missing timestamp index must be restored");
    assert!(
        !before.has_index("idx_ref_name_timestamp"),
        "timestamp index was still present: {:?}",
        before.index_columns
    );
    assert_eq!(
        before.index_columns("idx_reflog_worktree"),
        [
            "ref_name".to_string(),
            "worktree_id".to_string(),
            "timestamp".to_string(),
        ],
        "dropping the timestamp index changed the worktree index: {:?}",
        before.index_columns
    );
    assert!(
        after.marker,
        "timestamp-index repair rolled back the marker"
    );
    r20_assert_canonical_reflog(&after);
    assert_eq!(
        after.rows.len(),
        2,
        "expected exactly the recovered reflog rows: {:?}",
        after.rows
    );
    r20_assert_nullable_reflog_rows(&after);

    let (result, _, before, after) = exercise(
        "init missing only worktree index",
        &["DELETE FROM reflog", "DROP INDEX idx_reflog_worktree"],
        false,
        None,
    )
    .await;
    result.expect("a lone missing worktree index must be restored");
    assert!(
        !before.has_index("idx_reflog_worktree"),
        "worktree index was still present: {:?}",
        before.index_columns
    );
    assert_eq!(
        before.index_columns("idx_ref_name_timestamp"),
        ["ref_name".to_string(), "timestamp".to_string()],
        "dropping the worktree index changed the timestamp index: {:?}",
        before.index_columns
    );
    assert!(after.marker, "worktree-index repair rolled back the marker");
    r20_assert_canonical_reflog(&after);
    assert_eq!(
        after.rows.len(),
        2,
        "expected exactly the recovered reflog rows: {:?}",
        after.rows
    );
    r20_assert_nullable_reflog_rows(&after);

    let (result, _, before, after) = exercise(
        "init wrong reflog index column order",
        &[
            "DROP INDEX idx_reflog_worktree",
            "CREATE INDEX idx_reflog_worktree ON reflog(timestamp, ref_name)",
        ],
        false,
        None,
    )
    .await;
    require_setup_failed(result, "idx_reflog_worktree");
    assert_eq!(
        before.index_columns("idx_reflog_worktree"),
        ["timestamp".to_string(), "ref_name".to_string()],
        "fixture did not install the wrong column order: {:?}",
        before.index_columns
    );
    assert_eq!(
        after.index_columns("idx_reflog_worktree"),
        before.index_columns("idx_reflog_worktree"),
        "wrong-column index was accepted or rewritten: {:?} -> {:?}",
        before.index_columns,
        after.index_columns
    );
    assert!(
        !before.marker && !after.marker,
        "wrong-column index committed the business marker"
    );

    let (result, _, before, after) = exercise(
        "init case-variant reflog index column order",
        &[
            "DROP INDEX idx_reflog_worktree",
            "CREATE INDEX IDX_REFLOG_WORKTREE ON reflog(timestamp, ref_name)",
        ],
        false,
        None,
    )
    .await;
    require_setup_failed(result, "idx_reflog_worktree");
    assert_eq!(
        before.index_columns("IDX_REFLOG_WORKTREE"),
        ["timestamp".to_string(), "ref_name".to_string()],
        "fixture did not install the case-variant index: {:?}",
        before.index_columns
    );
    assert_eq!(
        after.index_columns("IDX_REFLOG_WORKTREE"),
        before.index_columns("IDX_REFLOG_WORKTREE"),
        "case-variant index was accepted or rewritten: {:?} -> {:?}",
        before.index_columns,
        after.index_columns
    );
    assert!(
        !after.has_index("idx_reflog_worktree"),
        "case-variant index was duplicated by the canonical name: {:?}",
        after.index_sql
    );
    assert!(
        !before.marker && !after.marker,
        "case-variant index committed the business marker"
    );

    let (result, _, before, after) = exercise(
        "init incompatible reflog table",
        &["DROP TABLE reflog", INCOMPATIBLE_TABLE],
        false,
        None,
    )
    .await;
    require_setup_failed(result, "worktree_id");
    assert!(
        !before.marker && !after.marker,
        "incompatible schema committed the business row"
    );
    assert!(
        !after.columns.iter().any(|column| column == "worktree_id"),
        "incompatible table was rewritten instead of rejected: {:?}",
        after.columns
    );
    assert_eq!(after.rows.len(), before.rows.len());

    let (result, _, before, after) = exercise(
        "init reflog schema rollback after insert",
        &["DROP TABLE reflog"],
        true,
        None,
    )
    .await;
    require_setup_failed(result, "reflog-insert");
    assert!(before.columns.is_empty() && after.columns.is_empty());
    assert!(before.index_sql.is_empty() && after.index_sql.is_empty());
    assert!(
        !before.marker && !after.marker,
        "failed schema recovery committed business state"
    );

    let recovery_steps = vec![
        CloneDdlStep::Busy,
        CloneDdlStep::SchemaBusy,
        CloneDdlStep::Execute,
        CloneDdlStep::Execute,
        CloneDdlStep::Execute,
    ];
    let (result, attempts, before, after) = exercise(
        "init reflog ddl busy recovery",
        &["DROP TABLE reflog"],
        false,
        Some(recovery_steps),
    )
    .await;
    result.expect("busy reflog DDL must recover and commit");
    assert_eq!(
        attempts, 5,
        "busy recovery did not retry then execute each DDL statement"
    );
    assert!(before.columns.is_empty());
    assert!(after.marker);
    r20_assert_canonical_reflog(&after);
    r20_assert_nullable_reflog_rows(&after);

    let (result, attempts, before, after) = exercise(
        "init reflog ddl busy exhaustion",
        &["DROP TABLE reflog"],
        false,
        Some(vec![CloneDdlStep::Busy; 16]),
    )
    .await;
    let rendered = require_setup_failed(result, "database is locked");
    assert!(
        rendered.contains("failed to create the reflog table"),
        "busy exhaustion was not attributed to reflog DDL: {rendered}"
    );
    assert!(!rendered.contains("script exhausted"), "{rendered}");
    assert_eq!(
        attempts, 16,
        "busy DDL did not stop after 15 retries: {attempts}"
    );
    assert!(before.columns.is_empty() && after.columns.is_empty());
    assert!(
        !after.marker,
        "exhausted DDL retry committed the business row"
    );

    let (result, attempts, before, after) = exercise(
        "init reflog ddl nonbusy failure",
        &["DROP TABLE reflog"],
        false,
        Some(vec![CloneDdlStep::Error("ddl syntax rejected")]),
    )
    .await;
    let rendered = require_setup_failed(result, "ddl syntax rejected");
    assert!(
        rendered.contains("failed to create the reflog table"),
        "non-busy DDL failure lost its statement context: {rendered}"
    );
    assert_eq!(attempts, 1, "non-busy DDL failure was retried: {attempts}");
    assert!(before.columns.is_empty() && after.columns.is_empty());
    assert!(before.index_sql.is_empty() && after.index_sql.is_empty());
    assert!(
        !after.marker,
        "non-busy DDL failure committed the business row"
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r20_clone_required_config_and_detached_cleanup_preserve_replacement_cause() {
    if std::env::var_os("SQR105_CLONE_ADMISSION_CHILD").is_some() {
        struct AdmissionReset;
        impl Drop for AdmissionReset {
            fn drop(&mut self) {
                libra::storage::capture_origin::clear_admission_guards();
            }
        }
        let _reset = AdmissionReset;
        r20_clone_config_cleanup_child().await;
        println!("completed clone admission child");
        return;
    }
    r17_run_admission_isolated_test(
        "command::clone_test::r20_clone_required_config_and_detached_cleanup_preserve_replacement_cause",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r20_clone_config_cleanup_child() {
    use libra::{
        command::clone::CloneError,
        internal::{config::ConfigKv, db},
        storage::capture_origin::{self, OpenLane},
    };

    let (root, repo) = r18_init_sqlite_repo("init required config and detached cleanup").await;
    let path = repo.join(".libra/libra.db");
    let _cwd = test::ChangeDirGuard::new(&repo);
    capture_origin::install_admission_guard(&path, OpenLane::Ordinary, false, false, true)
        .expect("admit required-config database");
    r18_invalidate_admitted_database(root.path(), &path).await;

    let config_error =
        command::clone::clone_write_required_config_for_test("remote.origin.tagOpt", "--no-tags")
            .await
            .expect_err("invalidated required config write must return SetupFailed");
    assert!(
        matches!(config_error, CloneError::SetupFailed { .. }),
        "{config_error:?}"
    );
    r18_expect_cache_replacement(
        &config_error,
        "failed to write config 'remote.origin.tagOpt'",
    );
    assert!(
        config_error
            .to_string()
            .contains("write clone configuration"),
        "required config write dropped the acquisition operation: {config_error}"
    );
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    r18_recover_admitted_database(&path).await;
    r18_invalidate_admitted_database(root.path(), &path).await;
    let cleanup_error = command::clone::clone_clear_detached_tags_for_test()
        .await
        .expect_err("invalidated detached tag cleanup must return SetupFailed");
    assert!(
        matches!(cleanup_error, CloneError::SetupFailed { .. }),
        "{cleanup_error:?}"
    );
    r18_expect_cache_replacement(&cleanup_error, "failed to clear tags for detached clone");
    assert!(
        cleanup_error.to_string().contains("clear clone tags"),
        "detached cleanup dropped the acquisition operation: {cleanup_error}"
    );
    assert_eq!(capture_origin::old_pool_lends(&path), 0);

    r18_recover_admitted_database(&path).await;
    command::clone::clone_write_required_config_for_test("remote.origin.tagOpt", "--no-tags")
        .await
        .expect("required config write recovers");
    command::clone::clone_clear_detached_tags_for_test()
        .await
        .expect("detached tag cleanup recovers");
    let db = db::get_db_conn_instance_for_path(&path)
        .await
        .expect("reopen recovered config database");
    assert_eq!(
        ConfigKv::get_with_conn(&db, "remote.origin.tagOpt")
            .await
            .expect("read recovered tagOpt")
            .expect("persisted tagOpt")
            .value,
        "--no-tags"
    );
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r21_clone_setup_mutation_preserves_nested_config_cause() {
    r21_clone_setup_cause_case(
        "r21 setup mutation nested cause",
        true,
        "branch.main.merge",
        &[
            "failed to write tracking config 'branch.main.merge'",
            "configure the ordinary clone repository",
        ],
    )
    .await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r21_clone_empty_repository_remote_url_preserves_nested_cause() {
    r21_clone_setup_cause_case(
        "r21 empty repository remote url",
        false,
        "remote.origin.url",
        &["failed to write remote config 'remote.origin.url'"],
    )
    .await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
async fn r21_clone_setup_cause_case(
    label: &str,
    seed_tracking_branch: bool,
    key: &str,
    contexts: &[&str],
) {
    use libra::{
        command::clone::CloneError,
        internal::{config::RemoteConfig, db},
    };

    let (_root, repo) = r18_init_sqlite_repo(label).await;
    let path = repo.join(".libra/libra.db");
    if seed_tracking_branch {
        r19_commit_sql(
            &path,
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (
                'refs/remotes/origin/main',
                'Branch',
                'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
                'origin'
            )",
        )
        .await;
    }
    let escaped = key.replace('\'', "''");
    r19_commit_sql(
        &path,
        &format!(
            "CREATE TRIGGER r21_fail_config_write BEFORE INSERT ON config_kv \
             WHEN NEW.key = '{escaped}' BEGIN \
             SELECT RAISE(ABORT, 'injected nested config failure'); END;"
        ),
    )
    .await;
    let _cwd = test::ChangeDirGuard::new(&repo);
    let error = command::clone::setup_repository_default_error_for_test(
        RemoteConfig {
            name: "origin".to_string(),
            url: "https://example.invalid/repo.git".to_string(),
        },
        false,
        false,
        false,
    )
    .await
    .expect_err("nested configuration failure must return SetupFailed");
    let rendered = error.to_string();
    assert!(
        matches!(error, CloneError::SetupFailed { .. }),
        "expected SetupFailed, got {rendered}"
    );
    assert!(
        rendered.contains(key),
        "SetupFailed dropped the config key '{key}': {rendered}"
    );
    for context in contexts {
        assert!(
            rendered.contains(context),
            "SetupFailed dropped operation context '{context}': {rendered}"
        );
    }
    assert!(
        rendered.contains("failed to insert config_kv")
            || rendered.contains("failed to update config_kv")
            || rendered.contains("failed to query config_kv for set"),
        "SetupFailed dropped the configuration operation cause: {rendered}"
    );
    assert!(
        rendered.contains("injected nested config failure"),
        "SetupFailed dropped the underlying nested cause: {rendered}"
    );
    drop(_cwd);
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[tokio::test]
async fn r22_clone_malformed_tag_target_preserves_oid_parse_cause() {
    use libra::{
        command::clone::CloneError,
        internal::{config::RemoteConfig, db},
    };

    let (_root, repo) = r18_init_sqlite_repo("r22 malformed tag target").await;
    let path = repo.join(".libra/libra.db");
    let target = "not-an-object-id";
    let tag_name = "bad-target";
    r19_commit_sql(
        &path,
        &format!(
            "INSERT INTO reference (`name`, `kind`, `commit`, `remote`) VALUES (
                'refs/tags/{tag_name}',
                'Tag',
                '{target}',
                NULL
            )"
        ),
    )
    .await;
    let _cwd = test::ChangeDirGuard::new(&repo);
    let error = command::clone::setup_repository_tag_error_for_test(
        RemoteConfig {
            name: "origin".to_string(),
            url: "https://example.invalid/repo.git".to_string(),
        },
        tag_name,
    )
    .await
    .expect_err("malformed tag target must return SetupFailed");
    let rendered = error.to_string();
    assert!(
        matches!(error, CloneError::SetupFailed { .. }),
        "expected SetupFailed, got {rendered}"
    );
    let kind = git_internal::hash::get_hash_kind();
    let kind_name = kind.as_str();
    assert!(
        rendered.contains(&format!(
            "invalid object id '{target}' for tag '{tag_name}'"
        )),
        "SetupFailed dropped the tag context: {rendered}"
    );
    assert!(
        rendered.contains(&format!("invalid object id for {kind_name}")),
        "SetupFailed dropped the repository hash-kind diagnostic: {rendered}"
    );
    assert!(
        rendered.contains(&format!(
            "from_hex_for_kind: invalid {kind_name} hash length: expected {}, got {}",
            kind.hex_len(),
            target.len()
        )),
        "SetupFailed dropped the underlying object-id parser failure: {rendered}"
    );
    drop(_cwd);
    db::reset_db_conn_instance_for_path(&path).await;
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[test]
fn r16_clone_required_failures_propagate_and_clean_up() {
    use crate::command::{assert_cli_success, run_libra_command_with_env};

    let root = tempdir().expect("required failure fixture");
    let source = root.path().join("source");
    let backend = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    fs::create_dir_all(&source).expect("create source");
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &source, &backend),
        "init required-failure source",
    );
    for (key, value) in [
        ("user.name", "R16"),
        ("user.email", "r16@example.invalid"),
        ("commit.gpgSign", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", key, value], &source, &backend),
            "configure required-failure source",
        );
    }
    fs::write(source.join("tracked.txt"), "tracked\n").expect("write tracked file");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "tracked.txt"], &source, &backend),
        "add tracked file",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-m", "fixture"],
            &source,
            &backend,
        ),
        "commit required-failure source",
    );
    for tag in ["one", "two", "three"] {
        assert_cli_success(
            &run_libra_command_with_env(&["tag", tag], &source, &backend),
            "create detached-clone tag fixture",
        );
    }
    let branch = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "--abbrev-ref", "HEAD"], &source, &backend)
            .stdout,
    )
    .trim()
    .to_string();
    let url = format!("file://{}", source.display());
    let fail_clone = |name: &str, extra: &[&str], failpoint: &str| {
        let destination = root.path().join(name);
        let mut args = vec!["clone"];
        if name != "tracking-config-failure" {
            args.push("--bare");
        }
        args.extend_from_slice(extra);
        args.push(&url);
        args.push(destination.to_str().expect("destination path"));
        let mut env = backend.to_vec();
        env.push(("LIBRA_TEST", "1"));
        env.push(("LIBRA_TEST_CLONE_FAILPOINT", failpoint));
        let output = run_libra_command_with_env(&args, root.path(), &env);
        assert!(
            !output.status.success(),
            "{failpoint} unexpectedly published a clone: {}",
            String::from_utf8_lossy(&output.stdout)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(failpoint) || stderr.contains("injected clone failpoint"),
            "{failpoint} did not propagate its diagnostic: {stderr}"
        );
        assert!(
            !destination.exists(),
            "{failpoint} left a partial destination"
        );
    };
    for key in [
        "remote.origin.promisor",
        "remote.origin.partialclonefilter",
        "extensions.partialClone",
    ] {
        fail_clone(
            &format!("partial-{}", key.replace('.', "-")),
            &["--filter=blob:none"],
            &format!("config:{key}"),
        );
    }
    fail_clone(
        "no-tags-failure",
        &["--no-tags"],
        "config:remote.origin.tagOpt",
    );
    fail_clone("mirror-config-failure", &["--mirror"], "mirror-config");
    fail_clone(
        "tracking-config-failure",
        &["--no-checkout"],
        "tracking-config",
    );
    fail_clone(
        "revision-head-failure",
        &[&format!("--revision=refs/heads/{branch}")],
        "head-update",
    );
    let source_oid = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &source, &backend).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["checkout", "--detach", &source_oid], &source, &backend),
        "detach source HEAD",
    );
    assert!(
        !run_libra_command_with_env(&["symbolic-ref", "-q", "HEAD"], &source, &backend)
            .status
            .success(),
        "source fixture must be detached before exercising detached-source clone"
    );
    // Keep the detached tip distinct from every branch tip; clone's remote
    // discovery deliberately treats a HEAD that still aliases a branch as attached.
    fs::write(source.join("detached.txt"), "detached\n").expect("write detached-only file");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "detached.txt"], &source, &backend),
        "add detached-only file",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-m", "detached only"],
            &source,
            &backend,
        ),
        "commit detached-only tip",
    );
    fail_clone(
        "revision-tag-cleanup-failure",
        &[&format!("--revision=refs/heads/{branch}")],
        "clear-tags",
    );
    fail_clone(
        "detached-source-head-failure",
        &["--single-branch"],
        "head-update",
    );
}

#[cfg(all(feature = "storage-sqlite", feature = "test-bridge-hooks"))]
#[test]
fn r17_revision_no_tags_persists_named_remote_and_gates_failpoints() {
    use crate::command::{assert_cli_success, run_libra_command_with_env};

    let root = tempdir().expect("revision no-tags fixture");
    let source = root.path().join("source");
    let backend = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    fs::create_dir_all(&source).expect("create revision no-tags source");
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &source, &backend),
        "init revision no-tags source",
    );
    for (key, value) in [
        ("user.name", "R17"),
        ("user.email", "r17@example.invalid"),
        ("commit.gpgSign", "false"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", "set", key, value], &source, &backend),
            "configure revision no-tags source",
        );
    }
    fs::write(source.join("tracked.txt"), "tracked\n").expect("write revision no-tags file");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "tracked.txt"], &source, &backend),
        "add revision no-tags file",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "--no-verify", "-m", "fixture"],
            &source,
            &backend,
        ),
        "commit revision no-tags source",
    );
    let branch = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "--abbrev-ref", "HEAD"], &source, &backend)
            .stdout,
    )
    .trim()
    .to_string();
    let revision = format!("--revision=refs/heads/{branch}");
    let url = format!("file://{}", source.display());
    let destination = root.path().join("published");
    let output = run_libra_command_with_env(
        &[
            "clone",
            &revision,
            "--no-tags",
            "--origin",
            "upstream",
            &url,
            destination.to_str().expect("published destination path"),
        ],
        root.path(),
        &backend,
    );
    assert_cli_success(&output, "clone --revision --no-tags --origin upstream");
    let tag_opt = run_libra_command_with_env(
        &["config", "get", "remote.upstream.tagOpt"],
        &destination,
        &backend,
    );
    assert_cli_success(&tag_opt, "read persistent named-remote tagOpt");
    assert_eq!(String::from_utf8_lossy(&tag_opt.stdout).trim(), "--no-tags");

    for (name, libra_test, should_succeed) in [
        ("failed-required-write", "1", false),
        ("disabled-failpoint", "0", true),
    ] {
        let destination = root.path().join(name);
        let output = run_libra_command_with_env(
            &[
                "clone",
                &revision,
                "--no-tags",
                "--origin",
                "upstream",
                &url,
                destination.to_str().expect("controlled destination path"),
            ],
            root.path(),
            &[
                ("LIBRA_STORAGE_BACKEND", "sqlite"),
                ("LIBRA_TEST", libra_test),
                (
                    "LIBRA_TEST_CLONE_FAILPOINT",
                    "config:remote.upstream.tagOpt",
                ),
            ],
        );
        assert_eq!(
            output.status.success(),
            should_succeed,
            "LIBRA_TEST={libra_test} failpoint control: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if should_succeed {
            let tag_opt = run_libra_command_with_env(
                &["config", "get", "remote.upstream.tagOpt"],
                &destination,
                &backend,
            );
            assert_cli_success(&tag_opt, "LIBRA_TEST=0 leaves clone operational");
            assert_eq!(String::from_utf8_lossy(&tag_opt.stdout).trim(), "--no-tags");
        } else {
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("config:remote.upstream.tagOpt"),
                "required-write failure lost its context"
            );
            assert!(
                !destination.exists(),
                "failed revision no-tags write left a partial destination"
            );
        }
    }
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

#[cfg(all(unix, feature = "test-bridge-hooks"))]
#[test]
fn sqr104_controlled_local_clone_seals_the_final_tree() {
    use super::{assert_cli_success, run_libra_command_with_env};

    let libra_bin = env!("CARGO_BIN_EXE_libra");
    let temp = tempdir().unwrap();
    let source = temp.path().join("source");
    fs::create_dir_all(&source).unwrap();
    // Pin SQLite. Dual `storage-redb` builds default new repositories to redb,
    // and this card witnesses the SQLite capture database (`libra.db`).
    assert_cli_success(
        &run_libra_command_with_env(
            &["init", "--vault", "false"],
            &source,
            &[("LIBRA_STORAGE_BACKEND", "sqlite")],
        ),
        "source init",
    );
    let custodian = temp.path().join("custodian");
    let child_env_file = temp.path().join("child-env.txt");
    write_sqr104_child_env(&temp.path().join("clone-identity"), &child_env_file);
    let child_env = sqr_capture_witness::read_child_env(&child_env_file);
    let dest = temp.path().join("cloned");
    let mut request = sqr_capture_witness::witness_request(temp.path(), "cloned", &["clone"]);
    let argv = vec![
        libra_bin.to_string(),
        "clone".to_string(),
        source.display().to_string(),
        dest.display().to_string(),
    ];
    request.commands.insert("clone".into(), argv.clone());
    let begun = sqr_capture_witness::begin(&custodian, &request).expect("begin");
    sqr_capture_witness::repository_watermark(&custodian);
    fs::create_dir_all(&dest).unwrap();
    let settled = sqr_capture_witness::serve_run(
        &custodian,
        &begun.registration_id,
        "clone",
        &argv,
        &child_env,
        Some(temp.path()),
    )
    .expect("serve");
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
    let independent = sqr_capture_witness::oracle(&dest);
    assert_eq!(settled.digest, independent);
    assert_eq!(settled.state, "completed");
    assert!(
        settled
            .handover_events
            .iter()
            .any(|event| event == "clone-finalized"),
        "handover events: {:?}",
        settled.handover_events
    );
    assert!(dest.join(".libra").join("libra.db").is_file());
}
