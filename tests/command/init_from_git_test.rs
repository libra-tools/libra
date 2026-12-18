//! Tests `libra init --from-git-repository` for converting an existing Git repository into a Libra repo.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{fs, path::Path, process::Command};

use tempfile::tempdir;

use super::{parse_cli_error_stderr, run_libra_command};

/// Helper to create a simple local Git repository with a single commit and return its path.
fn create_simple_git_repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("git-src");
    fs::create_dir_all(&git_dir).unwrap();

    assert!(
        Command::new("git")
            .args(["init", "-b", "main", git_dir.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .unwrap()
            .success()
    );

    fs::write(git_dir.join("README.md"), "hello from git").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["add", "README.md"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["commit", "-m", "initial from git"])
            .status()
            .unwrap()
            .success()
    );

    (temp_root, git_dir)
}

fn libra_command(cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("failed to create isolated HOME for CLI test");

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
    cmd.current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    cmd
}

fn run_git_success(args: &[&str], cwd: &Path) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_init_from_git_repository_converts_repo() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let status = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .status()
        .expect("failed to execute libra init");
    assert!(status.success(), "libra init should succeed");

    // Verify origin remote is configured and points at the source .git directory
    let remote_out = libra_command(&libra_dir)
        .args(["remote", "-v"])
        .output()
        .expect("failed to run remote -v");
    let remote_stdout = String::from_utf8_lossy(&remote_out.stdout);
    let expected_remote =
        libra::utils::util::normalize_canonical_path(git_dir.join(".git").canonicalize().unwrap());
    assert!(
        remote_stdout.contains(expected_remote.to_str().unwrap()),
        "origin should point at {}, got: {remote_stdout}",
        expected_remote.display()
    );

    // Verify HEAD points to a branch
    let branch_out = libra_command(&libra_dir)
        .args(["branch", "--show-current"])
        .output()
        .expect("failed to run branch --show-current");
    let branch_name = String::from_utf8_lossy(&branch_out.stdout)
        .trim()
        .to_string();
    assert!(
        !branch_name.is_empty(),
        "HEAD should point to a branch after conversion"
    );

    // Verify that branch exists in the local branch list
    let list_out = libra_command(&libra_dir)
        .args(["branch"])
        .output()
        .expect("failed to run branch");
    let branches = String::from_utf8_lossy(&list_out.stdout);
    assert!(
        branches.contains(&branch_name),
        "local branch '{branch_name}' should exist in branch list: {branches}"
    );
}

#[test]
fn test_init_from_git_repository_preserves_non_main_source_head() {
    let (temp_root, git_dir) = create_simple_git_repo();
    run_git_success(&["switch", "-c", "feature"], &git_dir);
    fs::write(git_dir.join("feature.txt"), "feature branch\n").unwrap();
    run_git_success(&["add", "feature.txt"], &git_dir);
    run_git_success(&["commit", "-m", "feature commit"], &git_dir);

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let conversion = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .output()
        .expect("failed to execute libra init");
    assert!(
        conversion.status.success(),
        "libra init failed: {}",
        String::from_utf8_lossy(&conversion.stderr)
    );

    let branch = libra_command(&libra_dir)
        .args(["branch", "--show-current"])
        .output()
        .expect("failed to inspect converted HEAD");
    assert!(branch.status.success());
    assert_eq!(String::from_utf8_lossy(&branch.stdout).trim(), "feature");
    assert_eq!(
        fs::read_to_string(libra_dir.join("feature.txt")).unwrap(),
        "feature branch\n"
    );
}

#[test]
fn test_init_from_git_repository_converts_all_gitignore_files() {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("git-src");
    fs::create_dir_all(git_dir.join("nested")).unwrap();

    run_git_success(
        &["init", "-b", "main", git_dir.to_str().unwrap()],
        temp_root.path(),
    );
    run_git_success(&["config", "user.name", "Libra Tester"], &git_dir);
    run_git_success(&["config", "user.email", "tester@example.com"], &git_dir);

    fs::write(git_dir.join("README.md"), "hello from git\n").unwrap();
    fs::write(git_dir.join(".gitignore"), "ignored-root.log\ncache/\n").unwrap();
    fs::write(git_dir.join("nested").join(".gitignore"), "*.tmp\n").unwrap();
    run_git_success(
        &["add", "README.md", ".gitignore", "nested/.gitignore"],
        &git_dir,
    );
    run_git_success(&["commit", "-m", "initial with ignore files"], &git_dir);

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();
    let output = libra_command(&libra_dir)
        .args([
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute libra init");
    assert!(
        output.status.success(),
        "libra init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        fs::read_to_string(libra_dir.join(".libraignore")).unwrap(),
        "ignored-root.log\ncache/\n"
    );
    assert_eq!(
        fs::read_to_string(libra_dir.join("nested").join(".libraignore")).unwrap(),
        "*.tmp\n"
    );

    fs::write(libra_dir.join("ignored-root.log"), "ignored\n").unwrap();
    fs::write(libra_dir.join("nested").join("ignored.tmp"), "ignored\n").unwrap();
    fs::write(libra_dir.join("visible.txt"), "visible\n").unwrap();

    let status = libra_command(&libra_dir)
        .args(["status", "--short"])
        .output()
        .expect("failed to execute libra status");
    assert!(
        status.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(
        stdout.contains("?? .libraignore") && stdout.contains("?? nested/.libraignore"),
        "converted .libraignore files should be visible for commit, got: {stdout}"
    );
    assert!(
        stdout.contains("?? visible.txt"),
        "non-ignored untracked files should remain visible, got: {stdout}"
    );
    assert!(
        !stdout.contains("ignored-root.log") && !stdout.contains("ignored.tmp"),
        "converted ignore rules should hide matching files, got: {stdout}"
    );
}

#[test]
fn test_init_from_git_repository_json_reports_skipped_libraignore_warning() {
    let (temp_root, git_dir) = create_simple_git_repo();
    fs::write(git_dir.join(".gitignore"), "ignored.log\n").unwrap();
    run_git_success(&["add", ".gitignore"], &git_dir);
    run_git_success(&["commit", "-m", "add gitignore"], &git_dir);

    let libra_dir = temp_root.path().join("libra-repo-existing-ignore");
    fs::create_dir_all(&libra_dir).unwrap();
    fs::write(libra_dir.join(".libraignore"), "user-owned.log\n").unwrap();

    let output = libra_command(&libra_dir)
        .args([
            "--json",
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute libra init");
    assert!(
        output.status.success(),
        "json init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "json init should not print human warning text, got: {stderr}"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("expected JSON output, got: {stdout}\nerror: {error}"));
    let warnings = parsed["data"]["warnings"]
        .as_array()
        .expect("warnings should be an array");
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .is_some_and(|text| text.contains("kept existing .libraignore"))),
        "expected skipped .libraignore warning, got: {warnings:?}"
    );
    assert_eq!(
        fs::read_to_string(libra_dir.join(".libraignore")).unwrap(),
        "user-owned.log\n",
        "conversion must not overwrite a user-owned .libraignore"
    );
}

#[tokio::test]
async fn test_init_from_git_repository_missing_source_fails() {
    let temp_root = tempdir().unwrap();
    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let missing = temp_root.path().join("missing-git");

    let output = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", missing.to_str().unwrap()])
        .output()
        .expect("failed to execute libra init");
    assert!(
        !output.status.success(),
        "libra init should fail for missing source repository"
    );

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("source git repository"),
        "expected missing-source error, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-IO-001");
    assert_eq!(report.exit_code, 128);
}

#[tokio::test]
async fn test_init_from_git_repository_non_git_path_fails() {
    let temp_root = tempdir().unwrap();
    let non_git_dir = temp_root.path().join("not-a-git");
    fs::create_dir_all(&non_git_dir).unwrap();

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let output = libra_command(&libra_dir)
        .args([
            "init",
            "--from-git-repository",
            non_git_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute libra init");
    assert!(
        !output.status.success(),
        "libra init should fail when source path is not a git repository"
    );

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("is not a valid Git repository"),
        "expected invalid-git error, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert_eq!(report.exit_code, 129);
    assert_eq!(
        report.hints,
        vec!["a valid Git repository must contain HEAD, config, and objects.".to_string()]
    );
}

#[tokio::test]
async fn test_init_from_git_repository_empty_git_repo_fails() {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("empty-git");
    fs::create_dir_all(&git_dir).unwrap();

    assert!(
        Command::new("git")
            .args(["init", "-b", "main", git_dir.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let output = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .output()
        .expect("failed to execute libra init");
    assert!(
        !output.status.success(),
        "libra init should fail for empty git repository"
    );

    let (stderr, report) = parse_cli_error_stderr(&output.stderr);
    assert!(
        stderr.contains("source Git HEAD points to unborn branch 'refs/heads/main'"),
        "expected empty-git conversion failure, got: {stderr}"
    );
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert_eq!(report.exit_code, 128);
}

#[tokio::test]
async fn test_init_from_git_repository_multiple_branches() {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("git-src");
    fs::create_dir_all(&git_dir).unwrap();

    assert!(
        Command::new("git")
            .args(["init", "-b", "main", git_dir.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .unwrap()
            .success()
    );

    fs::write(git_dir.join("file-main.txt"), "main branch").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["add", "file-main.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["commit", "-m", "main commit"])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["checkout", "-b", "feature"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(git_dir.join("file-feature.txt"), "feature branch").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["add", "file-feature.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["commit", "-m", "feature commit"])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["checkout", "main"])
            .status()
            .unwrap()
            .success()
    );

    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["pack-refs", "--all"])
            .status()
            .unwrap()
            .success()
    );

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let output = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .output()
        .expect("failed to execute libra init");

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!("libra init failed: {stderr}");
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("Unsupported ref type during fetch: HEAD"),
        "fetch should skip symbolic HEAD without warning, got stderr: {stderr}"
    );

    let output = libra_command(&libra_dir)
        .args(["branch", "-r"])
        .output()
        .expect("failed to execute libra branch");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let remote_branches: Vec<&str> = stdout
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect();
    assert!(remote_branches.len() >= 2);
    assert!(
        remote_branches.contains(&"origin/main"),
        "expected origin/main in remote branches, got: {remote_branches:?}"
    );
    assert!(
        remote_branches.contains(&"origin/feature"),
        "expected origin/feature in remote branches, got: {remote_branches:?}"
    );
    assert!(
        remote_branches.iter().all(|b| !b.contains("refs/remotes/")),
        "remote branch output should not expose internal refs/remotes paths: {remote_branches:?}"
    );
}

#[tokio::test]
async fn test_init_from_git_repository_with_gitlink_entry_succeeds() {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("git-src");
    let sub_repo = temp_root.path().join("sub-src");
    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&git_dir).unwrap();
    fs::create_dir_all(&sub_repo).unwrap();
    fs::create_dir_all(&libra_dir).unwrap();

    // Build a sub-repository commit that will be referenced as a gitlink.
    assert!(
        Command::new("git")
            .args(["init", "-b", "master", sub_repo.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&sub_repo)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&sub_repo)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(sub_repo.join("sub.txt"), "submodule content").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&sub_repo)
            .args(["add", "sub.txt"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&sub_repo)
            .args(["commit", "-m", "submodule commit"])
            .status()
            .unwrap()
            .success()
    );
    let sub_head = String::from_utf8(
        Command::new("git")
            .current_dir(&sub_repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();

    // Build the source repo with a gitlink entry (mode 160000).
    assert!(
        Command::new("git")
            .args(["init", "-b", "master", git_dir.to_str().unwrap()])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.name", "Libra Tester"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["config", "user.email", "tester@example.com"])
            .status()
            .unwrap()
            .success()
    );
    fs::write(git_dir.join("README.md"), "root repo").unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["add", "README.md"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["commit", "-m", "initial"])
            .status()
            .unwrap()
            .success()
    );

    fs::write(
        git_dir.join(".gitmodules"),
        "[submodule \"vendor/sub\"]\n\tpath = vendor/sub\n\turl = ../sub-src\n",
    )
    .unwrap();
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["add", ".gitmodules"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args([
                "update-index",
                "--add",
                "--cacheinfo",
                "160000",
                &sub_head,
                "vendor/sub",
            ])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .current_dir(&git_dir)
            .args(["commit", "-m", "add gitlink entry"])
            .status()
            .unwrap()
            .success()
    );

    let output = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .output()
        .expect("failed to execute libra init");

    assert!(
        output.status.success(),
        "libra init should succeed for source repos with gitlink entries; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        libra_dir.join("vendor/sub").is_dir(),
        "gitlink checkout should materialize an empty directory"
    );

    let ls_files = libra_command(&libra_dir)
        .args(["ls-files", "--stage", "vendor/sub"])
        .output()
        .expect("failed to inspect converted gitlink index entry");
    assert!(
        ls_files.status.success(),
        "ls-files failed: {}",
        String::from_utf8_lossy(&ls_files.stderr)
    );
    let stdout = String::from_utf8_lossy(&ls_files.stdout);
    assert!(
        stdout.starts_with(&format!("160000 {sub_head} 0\tvendor/sub")),
        "converted gitlink should retain mode and object ID, got: {stdout}"
    );
}

#[test]
fn test_init_from_git_repository_bare_source_repo() {
    let (temp_root, git_workdir) = create_simple_git_repo();
    let git_dir = temp_root.path().join("git-src-bare");
    assert!(
        Command::new("git")
            .args([
                "clone",
                "--bare",
                git_workdir.to_str().unwrap(),
                git_dir.to_str().unwrap()
            ])
            .status()
            .unwrap()
            .success()
    );

    let libra_dir = temp_root.path().join("libra-repo");
    fs::create_dir_all(&libra_dir).unwrap();

    let status = libra_command(&libra_dir)
        .args(["init", "--from-git-repository", git_dir.to_str().unwrap()])
        .status()
        .expect("failed to execute libra init");
    assert!(status.success(), "libra init should succeed for bare repo");

    let remote_out = libra_command(&libra_dir)
        .args(["remote", "-v"])
        .output()
        .expect("failed to run remote -v");
    let remote_stdout = String::from_utf8_lossy(&remote_out.stdout);
    assert!(
        remote_stdout.contains("origin"),
        "origin remote should be configured, got: {remote_stdout}"
    );
}

#[test]
fn test_init_from_git_repository_bare_target_repo() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let libra_dir = temp_root.path().join("libra-repo-bare");
    fs::create_dir_all(&libra_dir).unwrap();

    let status = libra_command(&libra_dir)
        .args([
            "init",
            "--bare",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
        ])
        .status()
        .expect("failed to execute libra init");
    assert!(status.success(), "bare libra init should succeed");

    let remote_out = libra_command(&libra_dir)
        .args(["remote", "-v"])
        .output()
        .expect("failed to run remote -v");
    let remote_stdout = String::from_utf8_lossy(&remote_out.stdout);
    assert!(
        remote_stdout.contains("origin"),
        "origin remote should be configured for bare init, got: {remote_stdout}"
    );
}

#[test]
fn test_init_from_git_repository_json_reports_converted_from_without_stderr_noise() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let libra_dir = temp_root.path().join("libra-repo-json");
    fs::create_dir_all(&libra_dir).unwrap();

    let output = libra_command(&libra_dir)
        .args([
            "--json",
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute libra init");
    assert!(
        output.status.success(),
        "json init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.trim().is_empty(),
        "json init should not leak fetch progress to stderr, got: {stderr}"
    );

    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|error| panic!("expected JSON output, got: {stdout}\nerror: {error}"));
    let converted_from = parsed["data"]["converted_from"]
        .as_str()
        .expect("converted_from should be a string");
    assert!(
        Path::new(converted_from).is_absolute()
            && Path::new(converted_from).file_name() == Some(std::ffi::OsStr::new(".git")),
        "converted_from should point at the canonical .git directory, got: {converted_from}"
    );
    #[cfg(windows)]
    assert!(
        !converted_from.starts_with(r"\\?\"),
        "converted_from should strip the Windows verbatim prefix, got: {converted_from}"
    );
}

#[test]
fn test_init_from_git_repository_human_progress_is_only_init_stage_text() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let libra_dir = temp_root.path().join("libra-repo-human");
    fs::create_dir_all(&libra_dir).unwrap();
    let canonical_git_dir =
        libra::utils::util::normalize_canonical_path(git_dir.join(".git").canonicalize().unwrap());

    let output = libra_command(&libra_dir)
        .args([
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
        ])
        .output()
        .expect("failed to execute libra init");
    assert!(
        output.status.success(),
        "human init failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "Converting from Git repository at {} ...",
            canonical_git_dir.display()
        )),
        "expected init-owned conversion progress, got: {stderr}"
    );
    assert!(
        !stderr.contains("Receiving objects:")
            && !stderr.contains("remote:")
            && !stderr.contains("\"ok\""),
        "nested fetch output should stay suppressed during init, got: {stderr}"
    );
}

fn snapshot_paths(root: &Path) -> Vec<String> {
    let mut entries = Vec::new();
    if !root.exists() {
        return entries;
    }
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = fs::read_dir(dir) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push(rel.clone());
            if path.is_dir() {
                walk(base, &path, out);
            }
        }
    }
    walk(root, root, &mut entries);
    entries.sort();
    entries
}

fn assert_convert_rejected_before_write(
    git_dir: &Path,
    target: &Path,
    extra_args: &[&str],
    expected_code: &str,
    expected_exit: i32,
) {
    let parent = target.parent().unwrap();
    // Pre-create the CLI test HOME so the harness does not appear as a
    // post-failure residual in the target snapshot.
    fs::create_dir_all(target.join(".libra-test-home").join(".config")).unwrap();
    let before_target = snapshot_paths(target);
    let before_parent = snapshot_paths(parent);
    let ignore_path = target.join(".libraignore");
    let before_ignore = ignore_path.exists();
    let vault_path = target.join(".libra").join("vault");
    let before_vault = vault_path.exists();

    let mut args = vec!["--json", "init", "--from-git-repository"];
    let git_s = git_dir.to_str().unwrap();
    args.push(git_s);
    args.extend_from_slice(extra_args);

    let output = libra_command(target)
        .args(&args)
        .output()
        .expect("run libra init --from-git-repository");
    assert_eq!(
        output.status.code(),
        Some(expected_exit),
        "exit: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let (_human, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, expected_code, "{report:?}");
    if expected_code == "LBR-CLI-002" {
        assert!(
            report.hints.iter().any(|h| h.contains("fresh")
                || h.contains("libra init --object-format")
                || h.contains("SHA-256/BLAKE3")),
            "hint must point at fresh init: {:?}",
            report.hints
        );
    }
    assert_eq!(snapshot_paths(target), before_target, "target snapshot");
    assert_eq!(snapshot_paths(parent), before_parent, "parent snapshot");
    assert_eq!(ignore_path.exists(), before_ignore, ".libraignore");
    assert_eq!(vault_path.exists(), before_vault, "vault");
    assert!(!target.join(".libra").exists(), "no .libra residual");
}

#[test]
fn init_from_git_rejects_sha256_object_format() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let target = temp_root.path().join("libra-repo");
    fs::create_dir_all(&target).unwrap();
    assert_convert_rejected_before_write(
        &git_dir,
        &target,
        &["--vault", "false", "--object-format", "sha256"],
        "LBR-CLI-002",
        129,
    );
}

#[test]
fn init_from_git_rejects_blake3_object_format() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let target = temp_root.path().join("libra-repo");
    fs::create_dir_all(&target).unwrap();
    assert_convert_rejected_before_write(
        &git_dir,
        &target,
        &["--vault", "false", "--object-format", "blake3"],
        "LBR-CLI-002",
        129,
    );
}

#[test]
fn init_from_git_rejects_sha256_source_git() {
    let (temp_root, git_dir) = create_simple_git_repo();
    // Fake a SHA-256 Git source via config (Convert preflight reads config only).
    let git_config = git_dir.join(".git").join("config");
    let mut text = fs::read_to_string(&git_config).unwrap();
    if !text.contains("repositoryformatversion") {
        text.push_str("\n[core]\n\trepositoryformatversion = 1\n");
    } else {
        text = text.replace("repositoryformatversion = 0", "repositoryformatversion = 1");
    }
    text.push_str("\n[extensions]\n\tobjectformat = sha256\n");
    fs::write(&git_config, text).unwrap();

    let target = temp_root.path().join("libra-repo");
    fs::create_dir_all(&target).unwrap();
    assert_convert_rejected_before_write(
        &git_dir,
        &target,
        &["--vault", "false"],
        "LBR-CLI-002",
        129,
    );
}

#[test]
fn init_from_git_rejects_unknown_source_format() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let git_config = git_dir.join(".git").join("config");
    let mut text = fs::read_to_string(&git_config).unwrap();
    text = text.replace("repositoryformatversion = 0", "repositoryformatversion = 1");
    if !text.contains("repositoryformatversion = 1") {
        text.push_str("\n[core]\n\trepositoryformatversion = 1\n");
    }
    text.push_str("\n[extensions]\n\tobjectformat = not-a-hash\n");
    fs::write(&git_config, text).unwrap();

    let target = temp_root.path().join("libra-repo");
    fs::create_dir_all(&target).unwrap();
    assert_convert_rejected_before_write(
        &git_dir,
        &target,
        &["--vault", "false"],
        "LBR-REPO-002",
        128,
    );
}

#[test]
fn init_from_git_rejects_unreadable_source_config() {
    let (temp_root, git_dir) = create_simple_git_repo();
    let git_config = git_dir.join(".git").join("config");
    fs::remove_file(&git_config).unwrap();
    // Directory-as-config: read_to_string fails with IsADirectory / equivalent.
    fs::create_dir(&git_config).unwrap();

    let target = temp_root.path().join("libra-repo");
    fs::create_dir_all(&target).unwrap();
    assert_convert_rejected_before_write(
        &git_dir,
        &target,
        &["--vault", "false"],
        "LBR-IO-001",
        128,
    );
}

#[test]
fn init_from_git_source_config_parser_fixtures() {
    use git_internal::hash::HashKind;
    use libra::internal::protocol::local_client::{
        GitSourceObjectFormatError, parse_git_source_objectformat,
    };

    // Missing objectformat → Sha1
    assert_eq!(
        parse_git_source_objectformat("[core]\n\trepositoryformatversion = 0\n").unwrap(),
        HashKind::Sha1
    );

    // v1 + sha256
    assert_eq!(
        parse_git_source_objectformat(
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = sha256\n"
        )
        .unwrap(),
        HashKind::Sha256
    );

    // objectformat without v1 → fail-closed
    assert!(matches!(
        parse_git_source_objectformat(
            "[core]\n\trepositoryformatversion = 0\n[extensions]\n\tobjectformat = sha256\n"
        ),
        Err(GitSourceObjectFormatError::ExtensionWithoutV1)
    ));

    // Comments must not match
    assert_eq!(
        parse_git_source_objectformat(
            "# [extensions]\n#\tobjectformat = sha256\n[core]\n\trepositoryformatversion = 1\n"
        )
        .unwrap(),
        HashKind::Sha1
    );

    // Last value wins; case-insensitive keys
    assert_eq!(
        parse_git_source_objectformat(
            "[Core]\n\tRepositoryFormatVersion = 1\n[Extensions]\n\tObjectFormat = sha1\n\tobjectformat = sha256\n"
        )
        .unwrap(),
        HashKind::Sha256
    );

    // Unknown value fail-closed
    assert!(matches!(
        parse_git_source_objectformat(
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\tobjectformat = blake3\n"
        ),
        Err(GitSourceObjectFormatError::UnknownValue(_))
    ));

    // include / includeIf are NOT followed: include-reachable sha256 stays Sha1
    let temp = tempdir().unwrap();
    let included = temp.path().join("extra.conf");
    fs::write(&included, "[extensions]\n\tobjectformat = sha256\n").unwrap();
    let main = format!(
        "[core]\n\trepositoryformatversion = 1\n[include]\n\tpath = {}\n",
        included.display()
    );
    assert_eq!(
        parse_git_source_objectformat(&main).unwrap(),
        HashKind::Sha1,
        "include must not be followed"
    );
}

/// IN-10 (M-GITFILE G1/G2/G3/G4): a Git worktree whose `.git` is a `gitdir:`
/// pointer file (and the pointer path itself) convert; relative pointers
/// resolve against the pointer dir; malformed pointers are 129 LBR-CLI-003.
#[test]
fn test_init_from_git_gitdir_file_matrix() {
    let root = tempdir().unwrap();
    let worktree = root.path().join("wt");
    let realgit = root.path().join("realgit");
    fs::create_dir_all(&worktree).unwrap();
    let status = Command::new("git")
        .args([
            "init",
            "-q",
            &format!("--separate-git-dir={}", realgit.display()),
        ])
        .current_dir(&worktree)
        .status()
        .unwrap();
    assert!(status.success(), "git init --separate-git-dir");
    fs::write(worktree.join("f"), "x\n").unwrap();
    let status = Command::new("git")
        .args(["-c", "user.email=a@b", "-c", "user.name=a", "add", "f"])
        .current_dir(&worktree)
        .status()
        .unwrap();
    assert!(status.success());
    let status = Command::new("git")
        .args([
            "-c",
            "user.email=a@b",
            "-c",
            "user.name=a",
            "commit",
            "-qm",
            "x",
        ])
        .current_dir(&worktree)
        .status()
        .unwrap();
    assert!(status.success());

    // G1: worktree path.
    let out = run_libra_command(
        &[
            "init",
            "--from-git-repository",
            worktree.to_str().unwrap(),
            "conv",
        ],
        root.path(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(root.path().join("conv/f").exists());
    let log_out = run_libra_command(&["log", "-n", "1", "--oneline"], &root.path().join("conv"));
    assert!(
        log_out.status.success(),
        "libra log failed: {}",
        String::from_utf8_lossy(&log_out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&log_out.stdout).contains("x"),
        "expected converted commit message in log, got: {}",
        String::from_utf8_lossy(&log_out.stdout)
    );

    // G2: pointer file path.
    let out = run_libra_command(
        &[
            "init",
            "--from-git-repository",
            worktree.join(".git").to_str().unwrap(),
            "conv2",
        ],
        root.path(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // G4: malformed pointer.
    let bad = root.path().join("bad");
    fs::create_dir_all(&bad).unwrap();
    fs::write(bad.join(".git"), "not a pointer\n").unwrap();
    let out = run_libra_command(
        &[
            "init",
            "--from-git-repository",
            bad.to_str().unwrap(),
            "conv3",
        ],
        root.path(),
    );
    assert_eq!(out.status.code(), Some(129));
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        !root.path().join("conv3").exists(),
        "malformed gitdir pointer must not create target directory"
    );
}

/// Build a minimal valid bare SHA-1 Git repository in pure Rust (GC-IN-01: new tests
/// must not invoke the system `git` binary).
fn create_pure_rust_bare_git_repo(git_dir: &Path, filename: &str, content: &[u8], message: &str) {
    use git_internal::internal::object::{
        ObjectTrait,
        commit::Commit,
        signature::{Signature, SignatureType},
        tree::{Tree, TreeItem, TreeItemMode},
    };

    fs::create_dir_all(git_dir.join("objects")).unwrap();
    fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
    fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(
        git_dir.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = true\n",
    )
    .unwrap();

    let blob_id = libra::utils::object::write_git_object(git_dir, "blob", content).unwrap();
    let tree = Tree::from_tree_items(vec![TreeItem::new(
        TreeItemMode::Blob,
        blob_id,
        filename.to_string(),
    )])
    .unwrap();
    let tree_id =
        libra::utils::object::write_git_object(git_dir, "tree", &tree.to_data().unwrap()).unwrap();
    let author = Signature::new(
        SignatureType::Author,
        "Libra Tester".to_string(),
        "tester@example.com".to_string(),
    );
    let committer = Signature::new(
        SignatureType::Committer,
        "Libra Tester".to_string(),
        "tester@example.com".to_string(),
    );
    let commit = Commit::new(author, committer, tree_id, vec![], message);
    let commit_id =
        libra::utils::object::write_git_object(git_dir, "commit", &commit.to_data().unwrap())
            .unwrap();
    fs::write(git_dir.join("refs/heads/main"), format!("{commit_id}\n")).unwrap();
}

/// IN-18 (M-DEFHASH H6): `--from-git-repository` ignores `GIT_DEFAULT_HASH` and
/// `init.defaultObjectFormat`, preserving the source Git repository's SHA-1 format.
#[test]
fn test_init_from_git_ignores_default_hash() {
    let root = tempdir().unwrap();
    let git_dir = root.path().join("src.git");
    create_pure_rust_bare_git_repo(&git_dir, "hello.txt", b"hello\n", "source commit");

    let target = root.path().join("converted");
    let out = super::run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        root.path(),
        &[("GIT_DEFAULT_HASH", "sha256")],
    );
    assert!(
        out.status.success(),
        "init --from-git-repository failed under GIT_DEFAULT_HASH=sha256: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stored = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &target,
    );
    assert_eq!(String::from_utf8_lossy(&stored.stdout).trim(), "sha1");

    // Global `init.defaultObjectFormat=sha256` must also be bypassed by `--from-git-repository`.
    let global_db = root.path().join("global-config.db");
    let env = [("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap())];
    let set_cfg = super::run_libra_command_with_env(
        &["config", "--global", "init.defaultObjectFormat", "sha256"],
        root.path(),
        &env,
    );
    assert!(set_cfg.status.success());

    let target_cfg = root.path().join("converted_cfg");
    let out_cfg = super::run_libra_command_with_env(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
            target_cfg.to_str().unwrap(),
        ],
        root.path(),
        &env,
    );
    assert!(
        out_cfg.status.success(),
        "init --from-git-repository failed under init.defaultObjectFormat=sha256: {}",
        String::from_utf8_lossy(&out_cfg.stderr)
    );
    let stored_cfg = run_libra_command(
        &["config", "--local", "--get", "core.objectformat"],
        &target_cfg,
    );
    assert_eq!(String::from_utf8_lossy(&stored_cfg.stdout).trim(), "sha1");
}

/// IN-10 (M-GITFILE G3): relative `gitdir: real` resolves against the pointer file's parent directory.
#[test]
fn test_init_from_git_relative_gitdir() {
    let root = tempdir().unwrap();
    let worktree = root.path().join("wt");
    let real_git_dir = worktree.join("real");
    create_pure_rust_bare_git_repo(
        &real_git_dir,
        "rel.txt",
        b"relative payload\n",
        "relative gitdir commit",
    );
    fs::write(worktree.join(".git"), "gitdir: real\n").unwrap();

    let target = root.path().join("converted_rel");
    let out = run_libra_command(
        &[
            "--json",
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            worktree.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        root.path(),
    );
    assert!(
        out.status.success(),
        "relative gitdir conversion failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let envelope: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("valid JSON envelope");
    let converted_from = envelope["data"]["converted_from"]
        .as_str()
        .expect("converted_from string");
    let expected_real =
        libra::utils::util::normalize_canonical_path(real_git_dir.canonicalize().unwrap());
    assert_eq!(
        std::path::PathBuf::from(converted_from),
        expected_real,
        "relative `gitdir: real` must resolve to pointer parent's `real` directory"
    );

    let log_out = run_libra_command(&["log", "-n", "1", "--oneline"], &target);
    assert!(log_out.status.success());
    assert!(
        String::from_utf8_lossy(&log_out.stdout).contains("relative gitdir commit"),
        "expected commit from relative gitdir in log, got: {}",
        String::from_utf8_lossy(&log_out.stdout)
    );
}

/// IN-10 (M-GITFILE G5): a `gitdir:` pointer targeting a linked worktree's private gitdir
/// (which lacks `config` and `objects`) is rejected with exit 129 (`LBR-CLI-003`) and zero writes.
#[test]
fn test_init_from_git_linked_worktree_private_gitdir() {
    let root = tempdir().unwrap();
    let main_git = root.path().join("main.git");
    create_pure_rust_bare_git_repo(&main_git, "a.txt", b"a\n", "main commit");

    let private_wt_dir = main_git.join("worktrees/linked");
    fs::create_dir_all(&private_wt_dir).unwrap();
    fs::write(private_wt_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(private_wt_dir.join("commondir"), "../..\n").unwrap();

    let linked_wt = root.path().join("linked_wt");
    fs::create_dir_all(&linked_wt).unwrap();
    fs::write(
        linked_wt.join(".git"),
        format!("gitdir: {}\n", private_wt_dir.display()),
    )
    .unwrap();

    let target = root.path().join("converted_linked");
    let out = run_libra_command(
        &[
            "init",
            "--vault",
            "false",
            "--from-git-repository",
            linked_wt.to_str().unwrap(),
            target.to_str().unwrap(),
        ],
        root.path(),
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "linked worktree private gitdir must exit 129, stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let (_h, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        !target.exists(),
        "rejected linked worktree gitdir must not create target directory"
    );
}

#[test]
fn test_init_from_git_repository_large_history_does_not_hang() {
    let temp_root = tempdir().unwrap();
    let git_dir = temp_root.path().join("git-large");
    fs::create_dir_all(&git_dir).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&git_dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        output
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Libra Tester"]);
    git(&["config", "user.email", "tester@example.com"]);
    // 100 commits touching 21 files each: well past the old ~2,000-object
    // channel-capacity deadlock while staying bounded for L1.
    for commit in 0..100 {
        for file in 0..21 {
            fs::write(
                git_dir.join(format!("f{file}.txt")),
                format!("commit {commit} file {file}\n"),
            )
            .unwrap();
        }
        git(&["add", "."]);
        git(&["commit", "-m", &format!("commit {commit}")]);
    }

    let dest = temp_root.path().join("libra-dest");
    let output = run_libra_command(
        &[
            "init",
            "--from-git-repository",
            git_dir.to_str().unwrap(),
            dest.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert!(
        output.status.success(),
        "large init --from-git-repository failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let head = run_libra_command(&["rev-parse", "HEAD"], &dest);
    assert!(head.status.success(), "converted HEAD is readable");
    let git_head = git(&["rev-parse", "HEAD"]);
    assert_eq!(
        String::from_utf8_lossy(&head.stdout).trim(),
        String::from_utf8_lossy(&git_head.stdout).trim()
    );

    // S5: an incremental fetch with another >2,000-object batch completes.
    for file in 0..2100 {
        fs::write(
            git_dir.join(format!("bulk-{file}.txt")),
            format!("bulk {file}\n"),
        )
        .unwrap();
    }
    git(&["add", "."]);
    git(&["commit", "-m", "large increment"]);
    let new_head = String::from_utf8_lossy(&git(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let fetch = run_libra_command(&["fetch", git_dir.to_str().unwrap(), "main"], &dest);
    assert!(
        fetch.status.success(),
        "large incremental fetch failed: {}",
        String::from_utf8_lossy(&fetch.stderr)
    );
    let fetch_head = fs::read_to_string(dest.join(".libra").join("FETCH_HEAD")).unwrap();
    assert!(
        fetch_head.contains(&new_head),
        "FETCH_HEAD records the large increment: {fetch_head}"
    );
}
