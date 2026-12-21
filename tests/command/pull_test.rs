//! Tests pull command integration that combines fetch with merge or rebase behaviors.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use git_internal::internal::object::commit::Commit;
use libra::{command::load_object, internal::head::Head, utils::test::ChangeDirGuard};
use serial_test::serial;
use tempfile::{TempDir, tempdir};

use super::{
    assert_cli_success, configure_identity_via_cli, create_committed_repo_via_cli,
    init_repo_via_cli, parse_cli_error_stderr, parse_json_stdout, run_libra_command,
    run_libra_command_with_env,
};

mod squash_conflicts;

fn set_mtime(path: &Path, mtime: std::time::SystemTime) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        fs::File::open(path)?.set_modified(mtime)
    }

    #[cfg(windows)]
    {
        let original_permissions = fs::metadata(path)?.permissions();
        let was_readonly = original_permissions.readonly();
        if was_readonly {
            let mut writable = original_permissions.clone();
            #[expect(clippy::permissions_set_readonly_false)]
            writable.set_readonly(false);
            fs::set_permissions(path, writable)?;
        }
        let result = fs::OpenOptions::new()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(mtime));
        if was_readonly {
            fs::set_permissions(path, original_permissions)?;
        }
        result
    }
}

fn git(args: &[&str], cwd: &Path) {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

#[cfg(unix)]
#[test]
#[serial(cwd, env)]
fn test_pull_ssh_publickey_auth_diagnostic() {
    use super::{
        SSH_PUBLICKEY_AUTH_OUTPUT_MODES, assert_repo_refs_unchanged,
        assert_ssh_publickey_auth_failure, create_ssh_publickey_auth_failure_script,
        snapshot_repo_refs,
    };

    let repo = create_committed_repo_via_cli();
    let ssh = create_ssh_publickey_auth_failure_script(repo.path());
    assert_cli_success(
        &run_libra_command(
            &["remote", "add", "origin", "git@fixture.invalid:repo"],
            repo.path(),
        ),
        "add SSH fixture remote",
    );
    let refs = snapshot_repo_refs(repo.path());
    for mode in SSH_PUBLICKEY_AUTH_OUTPUT_MODES {
        assert_ssh_publickey_auth_failure(
            &["pull", "--ff-only", "origin", "main"],
            repo.path(),
            &ssh,
            mode,
        );
        assert_repo_refs_unchanged(&refs, repo.path(), mode);
    }
}

fn git_stdout(args: &[&str], cwd: &Path) -> String {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("failed to execute git");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("git output should be utf8")
        .trim()
        .to_string()
}

fn create_remote_fixture() -> (TempDir, PathBuf, PathBuf, String) {
    let temp_root = tempdir().expect("failed to create temp root");
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");

    git(
        &["init", "--bare", remote_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git(&["init", work_dir.to_str().unwrap()], temp_root.path());
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);

    fs::write(work_dir.join("README.md"), "hello libra\n").expect("failed to write README");
    git(&["add", "README.md"], &work_dir);
    git(&["commit", "-m", "initial commit"], &work_dir);

    let branch = git_stdout(&["rev-parse", "--abbrev-ref", "HEAD"], &work_dir);
    git(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        &work_dir,
    );
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    (temp_root, remote_dir, work_dir, branch)
}

fn push_remote_commit(
    work_dir: &Path,
    branch: &str,
    file: &str,
    content: &str,
    message: &str,
) -> String {
    fs::write(work_dir.join(file), content).expect("failed to write remote file");
    git(&["add", file], work_dir);
    git(&["commit", "-m", message], work_dir);
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        work_dir,
    );
    git_stdout(&["rev-parse", "HEAD"], work_dir)
}

fn configure_pull_tracking(repo: &Path, remote_dir: &Path, branch: &str) {
    let remote_output = run_libra_command(
        &["remote", "add", "origin", remote_dir.to_str().unwrap()],
        repo,
    );
    assert_cli_success(&remote_output, "remote add");

    let branch_remote = run_libra_command(&["config", "branch.main.remote", "origin"], repo);
    assert_cli_success(&branch_remote, "set branch.main.remote");

    let merge_ref = format!("refs/heads/{branch}");
    let branch_merge = run_libra_command(&["config", "branch.main.merge", &merge_ref], repo);
    assert_cli_success(&branch_merge, "set branch.main.merge");
}

fn parse_json_stderr(stderr: &[u8]) -> serde_json::Value {
    serde_json::from_str(String::from_utf8_lossy(stderr).trim())
        .expect("stderr should contain a JSON error report")
}

#[test]
fn test_pull_cli_without_tracking_returns_repo_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["pull"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        stderr.starts_with(concat!(
            "There is no tracking information for the current branch.\n",
            "Please specify which branch you want to merge with.\n",
            "See git-pull(1) for details.\n\n",
            "    libra pull <remote> <branch>\n\n",
            "If you wish to set tracking information for this branch you can do so with:\n\n",
            "    libra branch --set-upstream-to=<remote>/<branch> main",
        )),
        "pull without tracking should match git-style advice: {stderr}"
    );
    assert!(
        !stderr.starts_with("error:"),
        "git-style pull advice is unprefixed: {stderr}"
    );
}

#[test]
fn test_pull_cli_without_tracking_uses_single_remote_in_advice() {
    let repo = create_committed_repo_via_cli();
    let remote = tempdir().expect("failed to create remote root");

    let remote_output = run_libra_command(
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
        repo.path(),
    );
    assert_cli_success(&remote_output, "remote add");

    let output = run_libra_command(&["pull"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report.error_code, "LBR-REPO-003");
    assert!(
        stderr.contains("    libra branch --set-upstream-to=origin/<branch> main"),
        "single remote should appear in git-style set-upstream advice: {stderr}"
    );
}

#[test]
fn test_pull_cli_remote_not_found_returns_cli_exit_code() {
    let repo = create_committed_repo_via_cli();

    let output = run_libra_command(&["pull", "origin", "main"], repo.path());
    let (stderr, report) = parse_cli_error_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(stderr.contains("remote 'origin' not found"));
}

#[test]
fn test_pull_no_rebase_countermands_rebase_at_parse_time() {
    let repo = tempdir().expect("failed to create local repo");

    // `--rebase --no-rebase` (last wins) is NOT a clap conflict: `--no-rebase`
    // countermands `--rebase` via the symmetric override, so it parses and
    // fails later at remote/tracking resolution, not at clap.
    let output = run_libra_command(&["pull", "--rebase", "--no-rebase"], repo.path());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("cannot be used with") && !stderr.contains("unexpected argument"),
        "pull --rebase --no-rebase parses (override, no conflict): {stderr}"
    );

    // `--no-rebase` is compatible with merge options like `--no-ff` (unlike
    // `--rebase`, which conflicts with them).
    let merge_opts = run_libra_command(&["pull", "--no-ff", "--no-rebase"], repo.path());
    let merge_stderr = String::from_utf8_lossy(&merge_opts.stderr);
    assert!(
        !merge_stderr.contains("cannot be used with"),
        "pull --no-ff --no-rebase parses (merge path): {merge_stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_fast_forward_updates_head_from_tracking_remote() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let remote_head = git_stdout(&["rev-parse", "HEAD"], &work_dir);

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let output = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&output, "pull fast-forward");

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head = Head::current_commit()
        .await
        .expect("pull should update HEAD to the fetched commit");
    assert_eq!(head.to_string(), remote_head);
    assert!(
        local_repo.path().join("README.md").exists(),
        "pull should restore the fetched worktree"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_ff_only_fast_forward_updates_head_from_tracking_remote() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");
    let new_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    let output = run_libra_command(&["pull", "--ff-only"], local_repo.path());
    assert_cli_success(&output, "pull --ff-only fast-forward");

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head = Head::current_commit()
        .await
        .expect("pull --ff-only should update HEAD to the fetched commit");
    assert_eq!(head.to_string(), new_head);
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "pull --ff-only should restore the fetched worktree"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_pull_fast_forward_skips_untracked_artifacts_during_restore() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    fs::write(local_repo.path().join(".libraignore"), "target/\n")
        .expect("failed to write ignore file");
    let artifact_dir = local_repo.path().join("target/deep");
    fs::create_dir_all(&artifact_dir).expect("failed to create artifact dir");
    fs::write(artifact_dir.join("artifact.bin"), b"untracked build output")
        .expect("failed to write artifact");
    fs::set_permissions(&artifact_dir, fs::Permissions::from_mode(0o000))
        .expect("failed to lock artifact dir");

    let new_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );
    let output = run_libra_command(&["pull", "--ff-only"], local_repo.path());

    fs::set_permissions(&artifact_dir, fs::Permissions::from_mode(0o700))
        .expect("failed to unlock artifact dir");

    assert_cli_success(&output, "pull should not scan untracked build artifacts");

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head = Head::current_commit()
        .await
        .expect("pull should update HEAD to the fetched commit");
    assert_eq!(head.to_string(), new_head);
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "pull should restore tracked files from the fetched commit"
    );
    assert!(
        artifact_dir.join("artifact.bin").exists(),
        "pull should leave untracked artifacts alone"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_diverged_remote_creates_three_way_merge() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let _remote_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    let add = run_libra_command(&["add", "local.txt"], local_repo.path());
    assert_cli_success(&add, "stage local change");
    let commit = run_libra_command(
        &["commit", "-m", "local update", "--no-verify"],
        local_repo.path(),
    );
    assert_cli_success(&commit, "commit local change");

    let output = run_libra_command(&["pull", "--no-rebase"], local_repo.path());
    assert_cli_success(&output, "pull three-way merge");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Merge made by the 'three-way' strategy."),
        "pull should report three-way strategy, stdout: {stdout}"
    );

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head = Head::current_commit()
        .await
        .expect("pull should create a merge commit");
    let commit: Commit = load_object(&head).expect("load pull merge commit");
    assert_eq!(commit.parent_commit_ids.len(), 2);
    assert!(
        commit.message.starts_with('\n'),
        "pull merge commit body must retain Git's blank-line separator before the message"
    );
    assert!(local_repo.path().join("remote.txt").exists());
    assert!(local_repo.path().join("local.txt").exists());
}

/// MG-11: pull is a consumer of the shared three-way engine and inherits
/// `merge.renormalize` even though pull does not expose merge's `-X` surface.
#[test]
fn test_pull_inherits_merge_renormalize_config() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    // Preserve a historical CRLF base, then record a real local LF
    // normalization commit now that explicit add already performs clean.
    fs::create_dir_all(work_dir.join(".git/info")).expect("create local attributes directory");
    fs::write(work_dir.join(".git/info/attributes"), "shared.txt -text\n").unwrap();
    fs::write(work_dir.join("shared.txt"), "top\r\nbase\r\nbottom\r\n")
        .expect("write historical base");
    fs::write(work_dir.join(".gitattributes"), "*.txt text eol=lf\n").expect("write attributes");
    git(&["add", "shared.txt", ".gitattributes"], &work_dir);
    git(&["commit", "-m", "add shared text"], &work_dir);
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );

    fs::write(work_dir.join("shared.txt"), "top\nfeature\nbottom\n").expect("write remote edit");
    git(&["add", "shared.txt"], &work_dir);
    git(&["commit", "-m", "remote text edit"], &work_dir);
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    fs::write(local_repo.path().join("shared.txt"), b"top\nbase\nbottom\n")
        .expect("write local LF normalization");
    assert_cli_success(
        &run_libra_command(&["add", "shared.txt"], local_repo.path()),
        "stage local LF normalization",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "local line endings", "--no-verify"],
            local_repo.path(),
        ),
        "commit local LF normalization",
    );
    assert_cli_success(
        &run_libra_command(&["config", "merge.renormalize", "true"], local_repo.path()),
        "configure merge.renormalize",
    );

    let output = run_libra_command(&["pull", "--no-rebase"], local_repo.path());
    assert_cli_success(&output, "pull with merge.renormalize");
    assert_eq!(
        fs::read(local_repo.path().join("shared.txt")).expect("read pulled text"),
        b"top\nfeature\nbottom\n"
    );
}

/// MG-04 (Codex R1): pull inherits merge's directory/file handling; under
/// `--json` the human announcement stays off stdout, the conflict is the
/// `LBR-CONFLICT-002` envelope on stderr, and the moved file is in place.
#[test]
fn test_pull_df_conflict_json_keeps_stdout_clean() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );

    // Remote: README.md becomes a directory.
    git(&["rm", "-q", "README.md"], &work_dir);
    fs::create_dir_all(work_dir.join("README.md")).expect("remote dir");
    fs::write(work_dir.join("README.md/inside.txt"), "dir\n").expect("remote dir file");
    git(&["add", "README.md"], &work_dir);
    git(&["commit", "-m", "README becomes a directory"], &work_dir);
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    // Local: edit the file.
    fs::write(local_repo.path().join("README.md"), "edited locally\n").expect("local edit");
    assert_cli_success(
        &run_libra_command(&["add", "README.md"], local_repo.path()),
        "stage local edit",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "local edit", "--no-verify"],
            local_repo.path(),
        ),
        "commit local edit",
    );

    let output = run_libra_command(&["--json", "pull", "--no-rebase"], local_repo.path());
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "stdout must stay machine-clean: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let error = parse_json_stderr(&output.stderr);
    assert_eq!(error["error_code"], "LBR-CONFLICT-002");
    assert!(local_repo.path().join("README.md").is_dir());
    assert_eq!(
        fs::read_to_string(local_repo.path().join("README.md~HEAD")).expect("moved file"),
        "edited locally\n"
    );
}

/// `pull --squash` integrates the diverged upstream into the index/worktree but
/// does not commit, move HEAD, or record merge state; the staged result then
/// finalizes as an ordinary single-parent commit.
#[tokio::test]
#[serial(cwd)]
async fn test_pull_squash_stages_merge_without_committing() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );
    push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], local_repo.path()),
        "stage local change",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "local update", "--no-verify"],
            local_repo.path(),
        ),
        "commit local change",
    );

    let local_head = {
        let _guard = ChangeDirGuard::new(local_repo.path());
        Head::current_commit()
            .await
            .expect("local commit should leave HEAD")
    };

    let output = run_libra_command(&["pull", "--no-rebase", "--squash"], local_repo.path());
    assert_cli_success(&output, "pull --squash");

    {
        let _guard = ChangeDirGuard::new(local_repo.path());
        let head_after = Head::current_commit().await.expect("HEAD after squash");
        assert_eq!(head_after, local_head, "pull --squash must not move HEAD");
    }
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "squash should apply the merged worktree"
    );
    assert!(
        !local_repo
            .path()
            .join(".libra")
            .join("merge-state.json")
            .exists(),
        "pull --squash must not record merge state"
    );

    // The staged merge result finalizes as a normal single-parent commit.
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "squashed merge", "--no-verify"],
            local_repo.path(),
        ),
        "commit squashed result",
    );
    {
        let _guard = ChangeDirGuard::new(local_repo.path());
        let squashed = Head::current_commit().await.expect("squashed HEAD");
        let commit: Commit = load_object(&squashed).expect("load squashed commit");
        assert_eq!(
            commit.parent_commit_ids.len(),
            1,
            "a squashed pull commits a single-parent commit, not a merge"
        );
    }
}

/// `pull --no-commit` performs the merge and stages it but stops before
/// committing, recording merge state so `merge --continue` finalizes the
/// two-parent merge commit.
#[tokio::test]
#[serial(cwd)]
async fn test_pull_no_commit_stops_before_commit_and_records_merge_state() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );
    push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    assert_cli_success(
        &run_libra_command(&["add", "local.txt"], local_repo.path()),
        "stage local change",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "local update", "--no-verify"],
            local_repo.path(),
        ),
        "commit local change",
    );

    let local_head = {
        let _guard = ChangeDirGuard::new(local_repo.path());
        Head::current_commit()
            .await
            .expect("local commit should leave HEAD")
    };

    let output = run_libra_command(&["pull", "--no-rebase", "--no-commit"], local_repo.path());
    assert_cli_success(&output, "pull --no-commit");

    {
        let _guard = ChangeDirGuard::new(local_repo.path());
        let head_after = Head::current_commit().await.expect("HEAD after no-commit");
        assert_eq!(
            head_after, local_head,
            "pull --no-commit must not move HEAD"
        );
    }
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "no-commit should apply the merged worktree"
    );
    assert!(
        local_repo
            .path()
            .join(".libra")
            .join("merge-state.json")
            .exists(),
        "pull --no-commit must record merge state for `merge --continue`"
    );

    // `merge --continue` finalizes the two-parent merge commit.
    assert_cli_success(
        &run_libra_command(&["merge", "--continue"], local_repo.path()),
        "merge --continue after pull --no-commit",
    );
    {
        let _guard = ChangeDirGuard::new(local_repo.path());
        let merged = Head::current_commit().await.expect("merged HEAD");
        assert_ne!(merged, local_head, "merge --continue should advance HEAD");
        let commit: Commit = load_object(&merged).expect("load merge commit");
        assert_eq!(
            commit.parent_commit_ids.len(),
            2,
            "finalized no-commit merge must have two parents"
        );
    }
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_ff_only_diverged_remote_rejects_without_changing_head_or_worktree() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let _remote_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    let add = run_libra_command(&["add", "local.txt"], local_repo.path());
    assert_cli_success(&add, "stage local change");
    let commit = run_libra_command(
        &["commit", "-m", "local update", "--no-verify"],
        local_repo.path(),
    );
    assert_cli_success(&commit, "commit local change");

    let guard = ChangeDirGuard::new(local_repo.path());
    let local_head = Head::current_commit()
        .await
        .expect("local commit should leave HEAD");
    drop(guard);

    let output = run_libra_command(&["--json", "pull", "--ff-only"], local_repo.path());
    let report = parse_json_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(128));
    assert_eq!(report["ok"], false);
    assert_eq!(report["error_code"], "LBR-CONFLICT-002");
    assert_eq!(report["details"]["phase"], "merge");
    assert!(
        report["message"]
            .as_str()
            .is_some_and(|text| text.contains("Not possible to fast-forward")),
        "pull --ff-only should explain the rejected merge: {report}"
    );
    assert!(
        report["hints"]
            .as_array()
            .expect("hints")
            .iter()
            .any(|hint| hint
                .as_str()
                .is_some_and(|text| text.contains("without --ff-only"))),
        "pull --ff-only should hint how to allow a merge commit: {report}"
    );

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head_after = Head::current_commit()
        .await
        .expect("failed pull --ff-only should leave HEAD unchanged");
    assert_eq!(head_after, local_head);
    assert!(
        local_repo.path().join("local.txt").exists(),
        "local worktree file must remain"
    );
    assert!(
        !local_repo.path().join("remote.txt").exists(),
        "ff-only rejection must not apply remote worktree changes"
    );
    assert!(
        !local_repo
            .path()
            .join(".libra")
            .join("merge-state.json")
            .exists(),
        "ff-only rejection must not create merge state"
    );
}

#[test]
#[serial(env)]
fn test_pull_quiet_suppresses_stdout() {
    let (_temp_root, remote_dir, _work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let output = run_libra_command(&["--quiet", "pull"], local_repo.path());
    assert_cli_success(&output, "quiet pull");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.trim().is_empty(),
        "quiet pull should suppress stdout, got: {stdout}"
    );
}

#[test]
#[serial(env)]
fn test_pull_human_output_reports_update_range_after_follow_up_fast_forward() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let new_head = push_remote_commit(
        &work_dir,
        &branch,
        "next.txt",
        "next change\n",
        "remote follow-up",
    );
    let previous_head = git_stdout(&["rev-parse", "HEAD~1"], &work_dir);

    let output = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&output, "follow-up pull");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("From "),
        "pull should report the fetched remote on stderr, stderr: {stderr}"
    );
    assert!(
        stdout.contains(&format!(
            "Updating {}..{}",
            &previous_head[..7],
            &new_head[..7]
        )),
        "pull should report the fast-forward range, stdout: {stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == "Fast-forward"),
        "pull should report the merge strategy, stdout: {stdout}"
    );
    assert!(
        stdout.contains("1 file changed"),
        "pull should summarize changed files, stdout: {stdout}"
    );
}

#[test]
fn test_pull_json_fetch_error_includes_phase_detail() {
    let repo = create_committed_repo_via_cli();

    let missing_remote = repo.path().join("missing-remote.git");
    let missing_remote_str = missing_remote.to_string_lossy().to_string();

    let remote_output = run_libra_command(
        &["remote", "add", "origin", &missing_remote_str],
        repo.path(),
    );
    assert_cli_success(&remote_output, "remote add");
    let branch_remote = run_libra_command(&["config", "branch.main.remote", "origin"], repo.path());
    assert_cli_success(&branch_remote, "set branch.main.remote");
    let branch_merge = run_libra_command(
        &["config", "branch.main.merge", "refs/heads/main"],
        repo.path(),
    );
    assert_cli_success(&branch_merge, "set branch.main.merge");

    let output = run_libra_command(&["--json", "pull"], repo.path());
    let report = parse_json_stderr(&output.stderr);

    assert_eq!(report["ok"], false);
    assert_eq!(report["details"]["phase"], "fetch");
}

#[test]
#[serial(env)]
fn test_pull_json_diverged_remote_reports_three_way_merge() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let _remote_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    let add = run_libra_command(&["add", "local.txt"], local_repo.path());
    assert_cli_success(&add, "stage local change");
    let commit = run_libra_command(
        &["commit", "-m", "local update", "--no-verify"],
        local_repo.path(),
    );
    assert_cli_success(&commit, "commit local change");

    let output = run_libra_command(&["--json", "pull", "--no-rebase"], local_repo.path());
    assert_cli_success(&output, "json pull three-way merge");
    assert!(output.stderr.is_empty());
    let report = parse_json_stdout(&output);

    assert_eq!(report["ok"], true);
    assert_eq!(report["command"], "pull");
    assert_eq!(report["data"]["merge"]["strategy"], "three-way");
    assert_eq!(
        report["data"]["merge"]["parents"]
            .as_array()
            .expect("parents")
            .len(),
        2
    );
}

#[test]
#[serial(env)]
fn test_pull_conflict_error_includes_merge_phase_and_hints() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let _remote_head = push_remote_commit(
        &work_dir,
        &branch,
        "README.md",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("README.md"), "local change\n").expect("write local change");
    let add = run_libra_command(&["add", "README.md"], local_repo.path());
    assert_cli_success(&add, "stage local change");
    let commit = run_libra_command(
        &["commit", "-m", "local update", "--no-verify"],
        local_repo.path(),
    );
    assert_cli_success(&commit, "commit local change");

    let output = run_libra_command(&["--json", "pull", "--no-rebase"], local_repo.path());
    let report = parse_json_stderr(&output.stderr);

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(report["ok"], false);
    assert_eq!(report["error_code"], "LBR-CONFLICT-002");
    assert_eq!(report["details"]["phase"], "merge");
    assert!(
        report["hints"]
            .as_array()
            .expect("hints")
            .iter()
            .any(|hint| hint
                .as_str()
                .is_some_and(|text| text.contains("merge --continue"))),
        "pull conflict should hint merge --continue: {report}"
    );

    let conflicted =
        fs::read_to_string(local_repo.path().join("README.md")).expect("read conflict markers");
    assert!(conflicted.contains("<<<<<<< HEAD"), "{conflicted}");
    assert!(conflicted.contains(">>>>>>>"), "{conflicted}");
}

/// `libra pull --rebase` replays the local-only commit on top of the
/// freshly-fetched upstream tip when the histories have diverged.
#[tokio::test]
#[serial(env)]
async fn test_pull_rebase_replays_local_commit_onto_diverged_upstream() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");

    let remote_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    fs::write(local_repo.path().join("local.txt"), "local change\n").expect("write local change");
    let add = run_libra_command(&["add", "local.txt"], local_repo.path());
    assert_cli_success(&add, "stage local change");
    let commit = run_libra_command(
        &["commit", "-m", "local update", "--no-verify"],
        local_repo.path(),
    );
    assert_cli_success(&commit, "commit local change");

    let output = run_libra_command(&["--json", "pull", "--rebase"], local_repo.path());
    assert_cli_success(&output, "rebase pull");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    let data = &parsed["data"];

    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["command"], "pull");
    assert!(data["merge"].is_null());
    assert_eq!(data["rebase"]["status"], "completed");
    assert_eq!(data["rebase"]["replay_count"], 1);
    assert_eq!(data["rebase"]["up_to_date"], false);
    assert!(data["rebase"]["commit"].is_string());
    assert!(data["rebase"]["old_commit"].is_string());
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "rebase should have brought in remote.txt"
    );
    assert!(
        local_repo.path().join("local.txt").exists(),
        "rebase should keep local.txt"
    );

    let new_commit = data["rebase"]["commit"].as_str().expect("commit string");
    assert_ne!(
        new_commit, remote_head,
        "rebased commit must be a child of upstream, not the upstream tip itself"
    );
}

#[cfg(unix)]
#[tokio::test]
#[serial(env)]
async fn test_pull_rebase_runs_pre_rebase_before_moving_local_history() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );

    push_remote_commit(
        &work_dir,
        &branch,
        "remote-hook.txt",
        "remote hook change\n",
        "remote hook update",
    );
    fs::write(
        local_repo.path().join("local-hook.txt"),
        "local hook change\n",
    )
    .expect("write local hook fixture");
    assert_cli_success(
        &run_libra_command(&["add", "local-hook.txt"], local_repo.path()),
        "stage local hook fixture",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "--no-verify", "-m", "local hook update"],
            local_repo.path(),
        ),
        "commit local hook fixture",
    );
    let head_before =
        String::from_utf8(run_libra_command(&["rev-parse", "HEAD"], local_repo.path()).stdout)
            .expect("HEAD output is utf8")
            .trim()
            .to_string();

    let hook = local_repo.path().join(".libra/hooks/pre-rebase");
    fs::write(
        &hook,
        "#!/bin/sh\nprintf 'hook-stdout-must-not-pollute-json\\n'\nprintf 'hook-stderr-must-not-pollute-json\\n' >&2\nprintf '%s:%s\\n' \"$1\" \"$2\" > \"$LIBRA_WORK_TREE/pre-rebase.log\"\nexit 23\n",
    )
    .expect("write pull pre-rebase hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))
        .expect("make pull pre-rebase hook executable");

    let blocked = run_libra_command(&["--json", "pull", "--rebase"], local_repo.path());
    assert!(
        !blocked.status.success(),
        "pre-rebase must be able to block pull --rebase"
    );
    assert!(
        String::from_utf8_lossy(&blocked.stderr).contains("pre-rebase hook failed"),
        "{}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert!(
        blocked.stdout.is_empty(),
        "nested hook stdout must not pollute pull's JSON error surface: {}",
        String::from_utf8_lossy(&blocked.stdout)
    );
    assert!(
        !String::from_utf8_lossy(&blocked.stderr).contains("hook-stderr-must-not-pollute-json"),
        "nested hook stderr must be suppressed in JSON mode: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    assert_eq!(
        fs::read_to_string(local_repo.path().join("pre-rebase.log"))
            .expect("read pull pre-rebase argv"),
        format!("origin/{branch}:\n")
    );
    let head_after =
        String::from_utf8(run_libra_command(&["rev-parse", "HEAD"], local_repo.path()).stdout)
            .expect("HEAD output is utf8")
            .trim()
            .to_string();
    assert_eq!(
        head_after, head_before,
        "blocked pull must not rewrite HEAD"
    );
}

#[tokio::test]
#[serial(env)]
async fn test_pull_rebase_already_up_to_date_reports_noop() {
    let (_temp_root, remote_dir, _work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");
    let head_before = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], local_repo.path()).stdout,
    )
    .trim()
    .to_string();

    let output = run_libra_command(&["--json", "pull", "--rebase"], local_repo.path());
    assert_cli_success(&output, "rebase pull (no-op)");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    let data = &parsed["data"];

    // ADR-PL-02 / PL-15: an already-up-to-date `--rebase` pull dispatches
    // through fast-forward merge, reporting `data.merge.up_to_date == true`.
    assert_eq!(data["merge"]["up_to_date"], true, "data: {data}");
    assert!(data["rebase"].is_null(), "data: {data}");
    let head_after = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "HEAD"], local_repo.path()).stdout,
    )
    .trim()
    .to_string();
    assert_eq!(
        head_before, head_after,
        "HEAD must not move when there is nothing to rebase"
    );
}

/// `libra pull --no-ff` against a fast-forwardable upstream records a real
/// two-parent merge commit instead of fast-forwarding HEAD to the remote tip.
#[tokio::test]
#[serial(cwd)]
async fn test_pull_no_ff_forces_merge_commit_on_fast_forwardable_history() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();

    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);

    let first_pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&first_pull, "initial pull");
    let new_head = push_remote_commit(
        &work_dir,
        &branch,
        "remote.txt",
        "remote change\n",
        "remote update",
    );

    let output = run_libra_command(&["--json", "pull", "--no-ff"], local_repo.path());
    assert_cli_success(&output, "pull --no-ff");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let parsed: serde_json::Value = serde_json::from_str(stdout.trim())
        .unwrap_or_else(|e| panic!("expected JSON on stdout, got: {stdout}\nerror: {e}"));
    let data = &parsed["data"];

    assert_eq!(
        data["merge"]["strategy"], "three-way",
        "--no-ff must force a merge commit even when fast-forward is possible"
    );
    let parents = data["merge"]["parents"]
        .as_array()
        .expect("merge parents array");
    assert_eq!(
        parents.len(),
        2,
        "--no-ff merge commit must have two parents"
    );
    assert!(
        parents
            .iter()
            .any(|p| p.as_str() == Some(new_head.as_str())),
        "the fetched upstream tip must be one of the merge parents"
    );

    let _guard = ChangeDirGuard::new(local_repo.path());
    let head = Head::current_commit()
        .await
        .expect("pull --no-ff should record a merge commit at HEAD");
    assert_ne!(
        head.to_string(),
        new_head,
        "--no-ff must not fast-forward HEAD to the remote tip"
    );
    assert!(
        local_repo.path().join("remote.txt").exists(),
        "pull --no-ff should still bring in the fetched content"
    );
}

#[test]
fn pull_autostash_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();

    // `--autostash` parses and reaches the runtime: without an upstream it fails
    // with a tracking-information error, NOT a clap "unexpected argument" error.
    // (The stash/integrate/pop orchestration itself requires a remote and is
    // covered by the network-gated pull tests; the stash mechanics it reuses are
    // covered by the stash command tests.)
    let out = run_libra_command(&["pull", "--autostash"], p);
    assert!(!out.status.success(), "pull without an upstream fails");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.contains("unexpected argument"),
        "--autostash is accepted by the parser: {err:?}"
    );
    assert!(
        err.contains("tracking information"),
        "--autostash reaches the tracking check: {err:?}"
    );
}

#[test]
fn pull_no_progress_flag_is_accepted() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    // `--no-progress` parses and reaches the runtime (the fetch progress
    // suppression is covered by fetch's `apply_no_progress` unit test, which
    // pull reuses). With no upstream it fails with a tracking error, not clap.
    let out = run_libra_command(&["pull", "--no-progress"], p);
    assert!(!out.status.success(), "pull without an upstream fails");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !err.contains("unexpected argument"),
        "--no-progress is accepted by the parser: {err}"
    );
}

/// W2 §C.4.3: `pull --rebase --autostash` runs in a LINKED worktree — the
/// autostash wrap pushes onto the shared stack, rebases, then pops EXACTLY
/// its own entry by id: the linked worktree's dirty change survives the
/// pull, and a pre-existing foreign entry on the shared stack is untouched.
#[tokio::test]
#[serial(env)]
async fn test_pull_rebase_autostash_in_linked_worktree_pops_only_its_own_entry() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "seed pull",
    );

    // A linked worktree on its own branch tracking the same remote branch.
    let wt_root = tempdir().expect("wt root");
    let wt = wt_root.path().join("autostash-wt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "autostash-wt",
                "--path",
                wt.to_str().unwrap(),
            ],
            local_repo.path(),
        ),
        "worktree add",
    );
    assert_cli_success(
        &run_libra_command(&["switch", "-c", "wt-line"], &wt),
        "wt branch",
    );
    assert_cli_success(
        &run_libra_command(&["config", "branch.wt-line.remote", "origin"], &wt),
        "wt branch remote",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "branch.wt-line.merge",
                &format!("refs/heads/{branch}"),
            ],
            &wt,
        ),
        "wt branch merge",
    );

    // A FOREIGN stash pushed from the main worktree sits on the shared stack.
    fs::write(local_repo.path().join("README.md"), "main dirty\n").expect("dirty main");
    assert_cli_success(
        &run_libra_command(&["stash", "push", "-m", "foreign-entry"], local_repo.path()),
        "foreign stash push",
    );

    // The remote moves ahead; the linked worktree has a dirty tracked file.
    push_remote_commit(
        &work_dir,
        &branch,
        "upstream.txt",
        "up\n",
        "upstream change",
    );
    fs::write(wt.join("README.md"), "wt dirty\n").expect("dirty wt");

    let pulled = run_libra_command(&["pull", "--rebase", "--autostash"], &wt);
    assert_cli_success(&pulled, "pull --rebase --autostash in linked worktree");

    // The linked worktree got the upstream commit AND kept its dirty change.
    assert!(wt.join("upstream.txt").exists(), "rebased onto upstream");
    assert_eq!(
        fs::read_to_string(wt.join("README.md")).expect("read wt file"),
        "wt dirty\n",
        "the autostash was popped back into the LINKED worktree"
    );
    // The foreign entry survives untouched as the only stack entry, and the
    // main worktree's file was never touched by the linked pull.
    let listed = run_libra_command(&["stash", "list"], local_repo.path());
    assert_cli_success(&listed, "stash list");
    let listing = String::from_utf8_lossy(&listed.stdout);
    assert!(
        listing.contains("foreign-entry") && listing.lines().count() == 1,
        "exactly the foreign entry remains: {listing}"
    );
    // "never touched": the foreign stash restored main's README.md to its
    // COMMITTED content — if the linked pull had popped the foreign entry,
    // "main dirty" would be back in main's tree.
    assert_ne!(
        fs::read_to_string(local_repo.path().join("README.md")).expect("read main file"),
        "main dirty\n",
        "the linked pull must not pop the foreign entry into main's worktree"
    );
}

/// W2 §C.4.3 packed-HEAD regression: a HEAD that arrived via `pull` lives in
/// a PACK — `stash push` must still see the dirty tracked file and stash it
/// (the pre-W2 loose-only object reads made it silently no-op with
/// "No local changes to save").
#[tokio::test]
#[serial(env)]
async fn test_stash_push_works_on_a_packed_head_from_pull() {
    let (_temp_root, remote_dir, _work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "seed pull",
    );

    fs::write(local_repo.path().join("README.md"), "dirty after pull\n").expect("dirty file");
    let pushed = run_libra_command(&["stash", "push", "-m", "packed-head"], local_repo.path());
    assert_cli_success(&pushed, "stash push on packed HEAD");
    assert!(
        String::from_utf8_lossy(&pushed.stdout).contains("Saved working directory"),
        "the push actually saved (not a silent no-op): {}",
        String::from_utf8_lossy(&pushed.stdout)
    );
    assert_eq!(
        fs::read_to_string(local_repo.path().join("README.md")).expect("read"),
        "hello libra\n",
        "the working tree was restored to HEAD"
    );
    let popped = run_libra_command(&["stash", "pop"], local_repo.path());
    assert_cli_success(&popped, "stash pop on packed HEAD");
    assert_eq!(
        fs::read_to_string(local_repo.path().join("README.md")).expect("read"),
        "dirty after pull\n",
        "pop restored the stashed change"
    );
}

/// W2 §C.4.3: `incremental-repack` actually CONSOLIDATES in a multi-worktree
/// repository — the five fetch packs collapse into one (old packs deleted),
/// while history and a blob staged only in a linked worktree stay readable.
#[tokio::test]
#[serial(cwd, env, hash_kind)]
async fn test_incremental_repack_consolidates_with_linked_worktree_roots() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(&run_libra_command(&["pull"], local_repo.path()), "pull 1");
    for i in 0..4 {
        push_remote_commit(
            &work_dir,
            &branch,
            &format!("packfill-{i}.txt"),
            "x\n",
            &format!("packfill {i}"),
        );
        assert_cli_success(&run_libra_command(&["pull"], local_repo.path()), "pull n");
    }
    let pack_dir = local_repo.path().join(".libra/objects/pack");
    let count_packs = |dir: &std::path::Path| {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .filter(|e| e.path().extension().is_some_and(|x| x == "pack"))
                    .count()
            })
            .unwrap_or(0)
    };
    assert!(
        count_packs(&pack_dir) >= 5,
        "fixture produced enough packs to trigger consolidation"
    );

    // A linked worktree with a staged-only blob (an index root).
    let wt_root = tempdir().expect("wt root");
    let wt = wt_root.path().join("repack-wt");
    assert_cli_success(
        &run_libra_command(
            &[
                "worktree",
                "add",
                "repack-wt",
                "--path",
                wt.to_str().unwrap(),
            ],
            local_repo.path(),
        ),
        "worktree add",
    );
    fs::write(wt.join("staged-only.txt"), "packed root\n").expect("stage file");
    assert_cli_success(
        &run_libra_command(&["add", "staged-only.txt"], &wt),
        "wt add",
    );
    let oid = String::from_utf8_lossy(
        &run_libra_command(&["hash-object", "staged-only.txt"], &wt).stdout,
    )
    .trim()
    .to_string();

    // Age the fetch packs past the deletion grace window (a just-written
    // pack is deliberately RETAINED so an in-flight fetch's ref update can
    // land — here we prove the aged-out deletion path).
    let mtime = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    for entry in std::fs::read_dir(&pack_dir).expect("read pack dir") {
        let entry = entry.expect("pack entry");
        set_mtime(&entry.path(), mtime).expect("backdating pack must succeed");
    }
    let repack = run_libra_command(
        &["maintenance", "run", "--task", "incremental-repack"],
        local_repo.path(),
    );
    assert_cli_success(&repack, "incremental-repack");
    let text = String::from_utf8_lossy(&repack.stdout) + String::from_utf8_lossy(&repack.stderr);
    assert!(
        !text.contains("skipped repack"),
        "no skip in a multi-worktree repository: {text}"
    );
    assert_eq!(
        count_packs(&pack_dir),
        1,
        "aged-out old packs were deleted and consolidated into one"
    );
    // History from the deleted packs and the linked worktree's staged blob
    // are both still readable.
    assert_cli_success(
        &run_libra_command(&["log", "--oneline", "-n", "3"], local_repo.path()),
        "history readable after consolidation",
    );
    let cat = run_libra_command(&["cat-file", "-p", &oid], local_repo.path());
    assert_cli_success(&cat, "staged-only blob readable after repack");
    assert!(String::from_utf8_lossy(&cat.stdout).contains("packed root"));
}

/// W2 §C.4.3: `maintenance run --task prefetch` goes through
/// `fetch_repository_safe`, which must RELEASE each pack's `.keep` pin on
/// success — a leaked pin would exempt every prefetched pack from repack
/// forever.
#[tokio::test]
#[serial(env)]
async fn test_prefetch_releases_pack_keep_pins() {
    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    // New remote content so the prefetch transfers a pack.
    push_remote_commit(&work_dir, &branch, "prefetched.txt", "p\n", "prefetch me");

    let prefetch = run_libra_command(
        &["maintenance", "run", "--task", "prefetch"],
        local_repo.path(),
    );
    assert_cli_success(&prefetch, "maintenance prefetch");

    // The prefetch actually transferred: the new remote commit is readable
    // locally and at least one pack exists (rules out a no-op pass).
    let remote_tip = git_stdout(&["rev-parse", "HEAD"], &work_dir);
    let cat = run_libra_command(&["cat-file", "-t", &remote_tip], local_repo.path());
    assert_cli_success(&cat, "prefetched commit readable");
    let pack_dir = local_repo.path().join(".libra/objects/pack");
    let mut packs = 0usize;
    let mut leftover_keeps: Vec<std::path::PathBuf> = Vec::new();
    for entry in std::fs::read_dir(&pack_dir).expect("read pack dir") {
        let path = entry.expect("pack dir entry").path();
        match path.extension().and_then(|x| x.to_str()) {
            Some("pack") => packs += 1,
            Some("keep") => leftover_keeps.push(path),
            _ => {}
        }
    }
    assert!(packs >= 1, "the prefetch wrote at least one pack");
    assert!(
        leftover_keeps.is_empty(),
        "prefetch released every pack .keep pin: {leftover_keeps:?}"
    );
}

fn setup_local_upstream_current_branch() -> (TempDir, String) {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let current = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&current, "show current branch");
    let base = String::from_utf8_lossy(&current.stdout).trim().to_string();
    assert_cli_success(&run_libra_command(&["branch", "alpha"], p), "create alpha");
    assert_cli_success(&run_libra_command(&["switch", "alpha"], p), "switch alpha");
    assert_cli_success(
        &run_libra_command(&["branch", "-u", &base], p),
        "set local upstream",
    );
    (repo, "alpha".to_string())
}

/// M-UPSTREAM P8 (#477 HF-30): `pull` refuses a configured local upstream
/// before any network or FETCH_HEAD write.
#[test]
fn test_pull_refuses_local_upstream() {
    let (repo, _branch) = setup_local_upstream_current_branch();
    let p = repo.path();

    // A local upstream is no longer refused (issues/480 HP-16): pulling merges
    // the local branch instead.
    let out = run_libra_command(&["pull"], p);
    assert_cli_success(&out, "pull with local upstream");

    // `pull .` (no refspec) is now an anonymous local-path pull, which succeeds.
    let explicit = run_libra_command(&["pull", "."], p);
    assert_cli_success(&explicit, "pull .");
}

/// FM-01 (M-MAT T7): pulling a fast-forward commit materializes its
/// executable entry with the execute bit.
#[cfg(unix)]
#[tokio::test]
#[serial(cwd)]
async fn test_pull_fast_forward_materializes_executable_bit() {
    use std::os::unix::fs::PermissionsExt;

    let (_temp_root, remote_dir, work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "initial pull",
    );

    let script = work_dir.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho run\n").expect("write remote script");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).expect("chmod remote script");
    git(&["add", "run.sh"], &work_dir);
    git(&["commit", "-m", "remote executable"], &work_dir);
    git(
        &["push", "origin", &format!("HEAD:refs/heads/{branch}")],
        &work_dir,
    );

    assert_cli_success(
        &run_libra_command(&["pull"], local_repo.path()),
        "pull executable commit",
    );
    assert_eq!(
        fs::symlink_metadata(local_repo.path().join("run.sh"))
            .expect("pulled script metadata")
            .permissions()
            .mode()
            & 0o777,
        0o755,
        "pull fast-forward must materialize the execute bit"
    );
}

/// M-BFETCH H2: pull fast-forwards from a replaced bundle remote.
#[test]
fn test_pull_from_bundle_remote_fast_forward() {
    let src = create_committed_repo_via_cli();
    let parent = tempdir().expect("bundle parent");
    let bundle = parent.path().join("remote.bundle");
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
            src.path(),
        ),
        "create bundle",
    );
    let dest = parent.path().join("cloned");
    assert_cli_success(
        &run_libra_command(
            &["clone", bundle.to_str().unwrap(), dest.to_str().unwrap()],
            parent.path(),
        ),
        "clone from bundle",
    );
    let old_head = run_libra_command(&["rev-parse", "HEAD"], &dest);
    assert_cli_success(&old_head, "old HEAD");
    let old = String::from_utf8_lossy(&old_head.stdout).trim().to_string();

    fs::write(src.path().join("next.txt"), "next\n").expect("next file");
    assert_cli_success(
        &run_libra_command(&["add", "next.txt"], src.path()),
        "add next",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "next", "--no-verify"], src.path()),
        "commit next",
    );
    assert_cli_success(
        &run_libra_command(
            &["bundle", "create", bundle.to_str().unwrap(), "--all"],
            src.path(),
        ),
        "replace bundle",
    );
    let new_src = run_libra_command(&["rev-parse", "HEAD"], src.path());
    assert_cli_success(&new_src, "src HEAD");
    let expected = String::from_utf8_lossy(&new_src.stdout).trim().to_string();

    let pull = run_libra_command(&["pull"], &dest);
    assert_cli_success(&pull, "H2 pull from replaced bundle");
    let new_head = run_libra_command(&["rev-parse", "HEAD"], &dest);
    assert_cli_success(&new_head, "new HEAD");
    let got = String::from_utf8_lossy(&new_head.stdout).trim().to_string();
    assert_ne!(got, old, "H2 pull must move HEAD");
    assert_eq!(got, expected, "H2 pull must fast-forward to the new tip");
    assert!(dest.join("next.txt").exists(), "H2 pull restores new file");
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_unrelated_histories_matrix() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);

    // Build a remote whose history is unrelated to the local repo's commit.
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(&["init", "--bare", remote_dir.to_str().unwrap()], &repo_dir);
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        &remote_dir,
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("remote.txt"), "remote").expect("write remote file");
    git(&["add", "remote.txt"], &work_dir);
    git(&["commit", "-m", "remote root"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);

    // Configure the remote URL and attempt a merge of unrelated histories.
    libra::internal::config::ConfigKv::set(
        "remote.origin.url",
        remote_dir.to_str().unwrap(),
        false,
    )
    .await
    .expect("set remote url");

    // N1: without --allow-unrelated-histories, pull refuses and adds the hint.
    let refused = run_libra_command(&["pull", "--no-rebase", "origin", "main"], &repo_dir);
    assert!(
        !refused.status.success(),
        "pulling unrelated histories must be refused: {}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr).to_string();
    assert!(
        stderr.contains("unrelated histories"),
        "N1: refusal mentions unrelated histories: {stderr}"
    );
    assert!(
        stderr.contains("--allow-unrelated-histories"),
        "N1: refusal carries the --allow-unrelated-histories hint: {stderr}"
    );
    let (_human, report) = parse_cli_error_stderr(&refused.stderr);
    assert!(
        report
            .hints
            .iter()
            .any(|hint| hint.contains("--allow-unrelated-histories")),
        "N5: JSON hints carry the flag: {:?}",
        report.hints
    );

    // N2/N3: with the flag, pull creates a merge commit.
    let ok = run_libra_command(
        &[
            "pull",
            "--no-rebase",
            "--allow-unrelated-histories",
            "origin",
            "main",
        ],
        &repo_dir,
    );
    assert_cli_success(&ok, "pull --allow-unrelated-histories origin main");
    let head = Head::current_commit_result()
        .await
        .expect("read HEAD commit")
        .expect("HEAD should point at a commit");
    let commit: Commit = load_object(&head).expect("load HEAD commit");
    assert_eq!(
        commit.parent_commit_ids.len(),
        2,
        "N2: the unrelated-histories pull produces a merge commit with two parents"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_allow_unrelated_with_rebase_and_ff_only() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(&["init", "--bare", remote_dir.to_str().unwrap()], &repo_dir);
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        &remote_dir,
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("remote.txt"), "remote").unwrap();
    git(&["add", "remote.txt"], &work_dir);
    git(&["commit", "-m", "remote root"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);
    libra::internal::config::ConfigKv::set(
        "remote.origin.url",
        remote_dir.to_str().unwrap(),
        false,
    )
    .await
    .expect("set remote url");

    // `--ff-only` cannot integrate an unrelated root: it refuses without a merge.
    let ff_only = run_libra_command(
        &[
            "pull",
            "--ff-only",
            "--allow-unrelated-histories",
            "origin",
            "main",
        ],
        &repo_dir,
    );
    assert!(
        !ff_only.status.success(),
        "N4: --ff-only must refuse unrelated histories"
    );

    // `--rebase` replays the local root onto the unrelated remote root.
    let rebased = run_libra_command(
        &[
            "pull",
            "--rebase",
            "--allow-unrelated-histories",
            "origin",
            "main",
        ],
        &repo_dir,
    );
    assert_cli_success(&rebased, "N4: pull --rebase --allow-unrelated-histories");
    let head = Head::current_commit_result()
        .await
        .expect("read HEAD")
        .expect("HEAD commit");
    let commit: Commit = load_object(&head).expect("load HEAD commit");
    assert_eq!(
        commit.parent_commit_ids.len(),
        1,
        "N4: rebase produces a linear commit"
    );
    assert!(
        repo_dir.join("remote.txt").exists(),
        "remote content applied"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_rebase_unrelated_histories_conflict_abort_and_continue() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);
    let before = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&before, "before head");
    let before = String::from_utf8_lossy(&before.stdout).trim().to_string();

    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(&["init", "--bare", remote_dir.to_str().unwrap()], &repo_dir);
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        &remote_dir,
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("tracked.txt"), "remote\n").unwrap();
    git(&["add", "tracked.txt"], &work_dir);
    git(&["commit", "-m", "remote root"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);
    libra::internal::config::ConfigKv::set(
        "remote.origin.url",
        remote_dir.to_str().unwrap(),
        false,
    )
    .await
    .expect("set remote url");

    let conflicted = run_libra_command(
        &[
            "pull",
            "--rebase",
            "--allow-unrelated-histories",
            "origin",
            "main",
        ],
        &repo_dir,
    );
    assert!(
        !conflicted.status.success(),
        "B3: rebase must stop on conflict"
    );
    let stderr = String::from_utf8_lossy(&conflicted.stderr);
    assert!(
        stderr.to_lowercase().contains("conflict"),
        "B3: conflict diagnostic: {stderr}"
    );
    let aborted = run_libra_command(&["rebase", "--abort"], &repo_dir);
    assert_cli_success(&aborted, "B3: rebase --abort");
    let after_abort = run_libra_command(&["rev-parse", "HEAD"], &repo_dir);
    assert_cli_success(&after_abort, "head after abort");
    assert_eq!(
        String::from_utf8_lossy(&after_abort.stdout).trim(),
        before,
        "B3: abort restores the pre-pull HEAD"
    );

    let again = run_libra_command(
        &[
            "pull",
            "--rebase",
            "--allow-unrelated-histories",
            "origin",
            "main",
        ],
        &repo_dir,
    );
    assert!(!again.status.success(), "B3: second conflict stop");
    fs::write(repo_dir.join("tracked.txt"), "resolved\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "tracked.txt"], &repo_dir),
        "stage",
    );
    let continued = run_libra_command(&["rebase", "--continue"], &repo_dir);
    assert_cli_success(&continued, "B3: rebase --continue");
    assert_eq!(
        fs::read_to_string(repo_dir.join("tracked.txt")).unwrap(),
        "resolved\n"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_repository_path_merges() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);

    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(&["init", "--bare", remote_dir.to_str().unwrap()], &repo_dir);
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        &remote_dir,
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("remote.txt"), "remote").expect("write remote file");
    git(&["add", "remote.txt"], &work_dir);
    git(&["commit", "-m", "remote root"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);

    // V2: an anonymous local-path pull merges the brought-down ref (unrelated
    // histories, so it must be allowed explicitly).
    let ok = run_libra_command(
        &[
            "pull",
            "--no-rebase",
            "--allow-unrelated-histories",
            remote_dir.to_str().unwrap(),
            "main",
        ],
        &repo_dir,
    );
    assert_cli_success(&ok, "pull --allow-unrelated-histories <path> main");
    let head = Head::current_commit_result()
        .await
        .expect("read HEAD commit")
        .expect("HEAD should be a commit after pull");
    let commit: Commit = load_object(&head).expect("load HEAD commit");
    assert_eq!(
        commit.parent_commit_ids.len(),
        2,
        "V2: the anonymous-path pull produces a merge commit"
    );
    let refs = run_libra_command(
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        &repo_dir,
    );
    assert_cli_success(&refs, "V2: list tracking refs");
    assert!(
        String::from_utf8_lossy(&refs.stdout).trim().is_empty(),
        "V2: an anonymous path pull keeps FETCH_HEAD-only semantics and creates no refs/remotes"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_missing_remote_ref_diagnostic() {
    let repo = create_committed_repo_via_cli();
    let repo_dir = repo.path().to_path_buf();
    let _guard = ChangeDirGuard::new(&repo_dir);

    // Configure a remote pointing at a bare local repository so the fetch phase
    // runs; requesting a nonexistent branch must stop in the fetch phase with a
    // git-parity diagnostic rather than reaching the merge phase.
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(&["init", "--bare", remote_dir.to_str().unwrap()], &repo_dir);
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        &remote_dir,
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("README.md"), "x").expect("write");
    git(&["add", "."], &work_dir);
    git(&["commit", "-m", "init"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);
    libra::internal::config::ConfigKv::set(
        "remote.origin.url",
        remote_dir.to_str().unwrap(),
        false,
    )
    .await
    .expect("set remote url");

    let out = run_libra_command(&["pull", "origin", "nosuchbranch"], &repo_dir);
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(out.status.code(), Some(129));
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("couldn't find remote ref nosuchbranch"),
        "M1: pull diagnostic, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_existing_branch_still_merges() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(
        &["init", "--bare", remote_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("README.md"), "one\n").unwrap();
    git(&["add", "."], &work_dir);
    git(&["commit", "-m", "one"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);

    let clone_dir = temp_root.path().join("cloned");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                remote_dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
            temp_root.path(),
        ),
        "clone remote",
    );

    fs::write(work_dir.join("README.md"), "two\n").unwrap();
    git(&["add", "."], &work_dir);
    git(&["commit", "-m", "two"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);

    let pulled = run_libra_command(&["pull", "origin", "main"], &clone_dir);
    assert_cli_success(&pulled, "pull existing branch");
    let subject = run_libra_command(&["log", "-1", "--format=%s"], &clone_dir);
    assert_cli_success(&subject, "log after pull");
    assert!(
        String::from_utf8_lossy(&subject.stdout).contains("two"),
        "M3: existing branch pull advances the clone: {}",
        String::from_utf8_lossy(&subject.stdout)
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_deleted_upstream_branch_diagnostic() {
    let temp_root = tempdir().unwrap();
    let remote_dir = temp_root.path().join("remote.git");
    let work_dir = temp_root.path().join("workdir");
    git(
        &["init", "--bare", remote_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git(
        &["init", "-b", "main", work_dir.to_str().unwrap()],
        temp_root.path(),
    );
    git(&["config", "user.name", "Libra Tester"], &work_dir);
    git(&["config", "user.email", "tester@example.com"], &work_dir);
    fs::write(work_dir.join("README.md"), "one\n").unwrap();
    git(&["add", "."], &work_dir);
    git(&["commit", "-m", "one"], &work_dir);
    git(&["push", remote_dir.to_str().unwrap(), "main"], &work_dir);

    let clone_dir = temp_root.path().join("cloned");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                remote_dir.to_str().unwrap(),
                clone_dir.to_str().unwrap(),
            ],
            temp_root.path(),
        ),
        "clone remote",
    );
    git(
        &["push", remote_dir.to_str().unwrap(), ":refs/heads/main"],
        &work_dir,
    );

    let out = run_libra_command(&["pull"], &clone_dir);
    assert!(!out.status.success(), "M4: bare pull must fail");
    let (stderr, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CLI-003");
    assert!(
        stderr.contains("couldn't find remote ref main"),
        "M4: deleted upstream diagnostic, got: {stderr}"
    );
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_with_local_upstream_remote_dot() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _guard = ChangeDirGuard::new(p);
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&cur, "show current branch");
    let cur = String::from_utf8_lossy(&cur.stdout).trim().to_string();

    // Create t1 tracking the local branch `cur` (branch.<t1>.remote=.).
    assert_cli_success(
        &run_libra_command(&["branch", "--track", "t1", cur.as_str()], p),
        "track t1 -> cur",
    );
    assert_cli_success(&run_libra_command(&["switch", "t1"], p), "switch to t1");

    // `pull` on t1 merges the local upstream (D1 / issues/480 HP-16), no longer
    // failing with the local-upstream refusal.
    let out = run_libra_command(&["pull"], p);
    assert_cli_success(&out, "pull with local upstream");

    // D4: `pull --rebase` on a local `.` upstream replays t1 onto the advanced
    // local branch instead of merging it.
    fs::write(p.join("t1.txt"), "t1\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "t1.txt"], p), "add t1");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "t1 local", "--no-verify"], p),
        "commit t1",
    );
    assert_cli_success(
        &run_libra_command(&["switch", cur.as_str()], p),
        "switch cur",
    );
    fs::write(p.join("cur2.txt"), "cur2\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "cur2.txt"], p), "add cur2");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "cur2", "--no-verify"], p),
        "commit cur2",
    );
    assert_cli_success(&run_libra_command(&["switch", "t1"], p), "switch t1");
    let rebased = run_libra_command(&["pull", "--rebase"], p);
    assert_cli_success(&rebased, "D4: pull --rebase local upstream");
    let parents = run_libra_command(&["log", "-1", "--format=%P"], p);
    assert_cli_success(&parents, "D4 parents");
    assert_eq!(
        String::from_utf8_lossy(&parents.stdout)
            .split_whitespace()
            .count(),
        1,
        "D4: rebase produces a linear single-parent tip"
    );
    let subjects = run_libra_command(&["log", "-2", "--format=%s"], p);
    assert_cli_success(&subjects, "D4 subjects");
    let subjects = String::from_utf8_lossy(&subjects.stdout);
    assert!(subjects.contains("t1 local"), "{subjects}");
    assert!(subjects.contains("cur2"), "{subjects}");
}

#[tokio::test]
#[serial(cwd)]
async fn test_pull_repository_dot_merges() {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    let _guard = ChangeDirGuard::new(p);
    let cur = run_libra_command(&["branch", "--show-current"], p);
    assert_cli_success(&cur, "show current branch");
    let cur = String::from_utf8_lossy(&cur.stdout).trim().to_string();

    // `pull . <branch>` merges the current repository's branch (anonymous d).
    let out = run_libra_command(&["pull", ".", cur.as_str()], p);
    assert_cli_success(&out, "pull . <branch>");
}

/// B3-12: rewrite a local Git repo's config to advertise `objectformat`.
fn force_git_source_objectformat(repo: &Path, value: &str) {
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
fn pull_rejects_sha256_git_source() {
    use super::{create_committed_repo_via_cli, create_linear_git_repo, parse_cli_error_stderr};

    let (git_src, _) = create_linear_git_repo(1);
    force_git_source_objectformat(git_src.path(), "sha256");

    let repo = create_committed_repo_via_cli();
    configure_pull_tracking(repo.path(), git_src.path(), "main");

    let head_before = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_before, "rev-parse before pull");
    let head_oid = String::from_utf8_lossy(&head_before.stdout)
        .trim()
        .to_string();

    let out = run_libra_command(&["--json", "pull"], repo.path());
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

    let head_after = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&head_after, "rev-parse after pull");
    assert_eq!(
        String::from_utf8_lossy(&head_after.stdout).trim(),
        head_oid,
        "pull reject must leave HEAD unchanged"
    );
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
fn storage_config_failure_hides_values_pull() {
    let source = create_committed_repo_via_cli();
    let dest = create_committed_repo_via_cli();
    let canary = "canary-secret-not-a-url";
    let output = run_libra_command_with_env(
        &[
            "--json",
            "pull",
            source.path().to_str().expect("utf8"),
            "refs/heads/main:refs/heads/main",
        ],
        dest.path(),
        &[
            ("LIBRA_STORAGE_TYPE", "s3"),
            ("LIBRA_STORAGE_BUCKET", "bucket"),
            ("LIBRA_STORAGE_ENDPOINT", canary),
        ],
    );
    let text = storage_config_text(&output);
    assert!(!text.contains(canary), "{text}");
    assert!(!output.status.success(), "{text}");
    let (_, report) = parse_cli_error_stderr(&output.stderr);
    assert_eq!(report.error_code, "LBR-IO-001", "{report:?}");
    let pack = dest.path().join(".libra").join("objects").join("pack");
    if pack.exists() {
        let found = fs::read_dir(&pack)
            .expect("pack")
            .flatten()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"));
        assert!(!found, "pull must not install a pack");
    }
}

#[test]
#[serial(cwd, env)]
fn storage_config_unresolved_fetch_stays_local_pull() {
    let source = create_committed_repo_via_cli();
    let dest = create_committed_repo_via_cli();
    let output = run_libra_command_with_env(
        &[
            "pull",
            source.path().to_str().expect("utf8"),
            "refs/heads/main",
        ],
        dest.path(),
        &[(
            "LIBRA_CONFIG_GLOBAL_DB",
            dest.path()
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
}

#[test]
fn i1062_pull_fast_forward_accepts_clean_representation_and_preserves_edits() {
    eol_pull_fast_forward_accepts_clean_representation_and_preserves_edits(false);
}

#[test]
fn i861_pull_fast_forward_accepts_clean_representation_and_preserves_edits() {
    eol_pull_fast_forward_accepts_clean_representation_and_preserves_edits(true);
}

fn eol_pull_fast_forward_accepts_clean_representation_and_preserves_edits(auto: bool) {
    use super::{
        add_test::{i1062_ok, i1062_run},
        status_test::i1062_fast_forward_scripts,
    };
    for dirty in [false, true] {
        let (temp, _tip) = if auto {
            super::status_test::i861_fast_forward_scripts()
        } else {
            i1062_fast_forward_scripts()
        };
        let source = temp.path().join("repo");
        // Have `upstream` modify `probe.ps1` so clean CRLF representation must
        // allow the fast-forward overwrite while a real worktree edit overlaps
        // and blocks the fast-forward.
        i1062_ok(&source, &["switch", "upstream"]);
        fs::write(source.join("probe.ps1"), b"one\ntwo\nthree\n").unwrap();
        i1062_ok(&source, &["add", "probe.ps1"]);
        i1062_ok(&source, &["commit", "--no-verify", "-m", "upstream probe"]);
        let tip = i1062_ok(&source, &["rev-parse", "HEAD"]);
        i1062_ok(&source, &["switch", "main"]);
        let bare = temp.path().join("remote.git");
        let local = temp.path().join("local");
        let git = Command::new("git")
            .args(["init", "--bare"])
            .arg(&bare)
            .env("HOME", temp.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(git.status.success(), "{git:?}");
        i1062_ok(
            &source,
            &["remote", "add", "origin", bare.to_str().unwrap()],
        );
        i1062_ok(&source, &["push", "origin", "main"]);
        fs::create_dir(&local).unwrap();
        i1062_ok(&local, &["init"]);
        i1062_ok(&local, &["config", "user.name", "EOL test"]);
        i1062_ok(&local, &["config", "user.email", "eol@example.test"]);
        i1062_ok(&local, &["remote", "add", "origin", bare.to_str().unwrap()]);
        i1062_ok(&local, &["pull", "origin", "main"]);
        i1062_ok(&source, &["push", "origin", "upstream:main"]);
        for name in ["probe.ps1", "probe.bat", "probe.cmd"] {
            fs::write(local.join(name), b"one\r\ntwo\r\n").unwrap();
        }
        if dirty {
            fs::write(local.join("probe.ps1"), b"real change\r\n").unwrap();
        }
        let before = i1062_ok(&local, &["rev-parse", "HEAD"]);
        let index = fs::read(local.join(".libra/index")).unwrap();
        let bytes = fs::read(local.join("probe.ps1")).unwrap();
        let output = i1062_run(&local, &["pull", "--ff-only", "origin", "main"]);
        assert_eq!(output.status.success(), !dirty, "{output:?}");
        if dirty {
            assert_eq!(i1062_ok(&local, &["rev-parse", "HEAD"]), before);
            assert_eq!(fs::read(local.join(".libra/index")).unwrap(), index);
            assert_eq!(fs::read(local.join("probe.ps1")).unwrap(), bytes);
        } else {
            assert_eq!(i1062_ok(&local, &["rev-parse", "HEAD"]), tip);
            assert_eq!(fs::read(local.join("upstream.txt")).unwrap(), b"upstream\n");
        }
    }
}

fn pull_tag_fixture() -> (tempfile::TempDir, std::path::PathBuf, String) {
    let root = tempdir().expect("root");
    let source = root.path().join("source");
    fs::create_dir_all(&source).unwrap();
    init_repo_via_cli(&source);
    configure_identity_via_cli(&source);
    fs::write(source.join("f.txt"), "base\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &source), "add base");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "base", "--no-verify"], &source),
        "base",
    );
    let dest = root.path().join("dest");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                source.to_str().expect("utf8"),
                dest.to_str().expect("utf8"),
            ],
            root.path(),
        ),
        "clone source",
    );
    configure_identity_via_cli(&dest);
    assert_cli_success(
        &run_libra_command(&["config", "set", "vault.signing", "false"], &dest),
        "disable vault signing in dest",
    );
    assert_cli_success(
        &run_libra_command(&["config", "set", "commit.gpgSign", "false"], &dest),
        "disable gpg sign in dest",
    );
    fs::write(source.join("f.txt"), "advanced\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "f.txt"], &source),
        "add advanced",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "advanced", "--no-verify"], &source),
        "advanced",
    );
    assert_cli_success(
        &run_libra_command(&["tag", "-a", "v1", "-m", "tag v1"], &source),
        "tag v1",
    );
    let peeled = String::from_utf8_lossy(
        &run_libra_command(&["rev-parse", "refs/tags/v1^{}"], &source).stdout,
    )
    .trim()
    .to_string();
    (root, dest, peeled)
}

/// I997-01 AC4: `pull <tag>:<branch>` fast-forwards to the peeled commit.
#[test]
fn tag_refspec_ff_uses_peeled_commit() {
    let (_root, dest, peeled) = pull_tag_fixture();
    let out = run_libra_command(&["pull", "origin", "refs/tags/v1:refs/heads/tmp"], &dest);
    assert_cli_success(&out, "pull tag fast-forward");
    let head = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dest).stdout)
        .trim()
        .to_string();
    assert_eq!(head, peeled, "AC4 HEAD is the peeled commit");
}

/// I997-01 AC4: a conflicting tag pull keeps the existing conflict error code.
#[test]
fn tag_refspec_conflict_keeps_existing_error_code() {
    let (_root, dest, peeled) = pull_tag_fixture();
    // A divergent local change to the same file forces a merge conflict.
    fs::write(dest.join("f.txt"), "local\n").unwrap();
    assert_cli_success(&run_libra_command(&["add", "f.txt"], &dest), "add local");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "local", "--no-verify"], &dest),
        "local commit",
    );
    let out = run_libra_command(
        &[
            "pull",
            "--no-rebase",
            "origin",
            "refs/tags/v1:refs/heads/tmp",
        ],
        &dest,
    );
    assert!(!out.status.success(), "conflicting pull must fail");
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert!(
        report.error_code.starts_with("LBR-CONFLICT-"),
        "AC4 existing conflict code, got {}",
        report.error_code
    );
    assert!(!peeled.is_empty());
}

#[tokio::test]
#[serial(cwd)]
async fn unborn_pull_reflog_initial_pull() {
    let (_temp_root, remote_dir, _work_dir, branch) = create_remote_fixture();
    let local_repo = tempdir().expect("failed to create local repo");
    init_repo_via_cli(local_repo.path());
    configure_identity_via_cli(local_repo.path());
    configure_pull_tracking(local_repo.path(), &remote_dir, &branch);
    let pull = run_libra_command(&["pull"], local_repo.path());
    assert_cli_success(&pull, "unborn pull");
    let head = run_libra_command(&["reflog", "-1"], local_repo.path());
    assert_cli_success(&head, "head reflog");
    assert!(
        String::from_utf8_lossy(&head.stdout).contains(": initial pull"),
        "{}",
        String::from_utf8_lossy(&head.stdout)
    );
    let branch_log = run_libra_command(&["reflog", "-1", "main"], local_repo.path());
    assert_cli_success(&branch_log, "branch reflog");
    assert!(
        String::from_utf8_lossy(&branch_log.stdout).contains(": initial pull"),
        "{}",
        String::from_utf8_lossy(&branch_log.stdout)
    );
}

fn local_commit(p: &std::path::Path, file: &str, content: &str, message: &str) {
    std::fs::write(p.join(file), content).unwrap();
    assert_cli_success(&run_libra_command(&["add", file], p), "add local");
    assert_cli_success(
        &run_libra_command(&["commit", "-m", message, "--no-gpg-sign"], p),
        "commit local",
    );
}

fn local_rebase_fixture() -> tempfile::TempDir {
    let repo = create_committed_repo_via_cli();
    let p = repo.path();
    local_commit(p, "c0", "c0\n", "c0");
    assert_cli_success(&run_libra_command(&["branch", "side"], p), "side");
    assert_cli_success(&run_libra_command(&["checkout", "side"], p), "co side");
    local_commit(p, "s", "s\n", "c1");
    assert_cli_success(&run_libra_command(&["checkout", "main"], p), "main");
    local_commit(p, "m", "m\n", "c2");
    repo
}

#[test]
fn pull_rebase_explicit_repo_refspec() {
    for args in [
        vec!["pull", "--rebase", ".", "side"],
        vec!["pull", "--rebase", "--no-ff", ".", "side"],
        vec!["pull", "--rebase", "--ff", ".", "side"],
    ] {
        let repo = local_rebase_fixture();
        let p = repo.path();
        let before = run_libra_command(&["rev-parse", "HEAD"], p);
        let out = run_libra_command(&args, p);
        assert_cli_success(&out, "local rebase pull");
        let log = run_libra_command(&["log", "--oneline", "-3"], p);
        assert!(String::from_utf8_lossy(&log.stdout).contains("c2"));
        let parents = run_libra_command(&["cat-file", "-p", "main"], p);
        assert!(!String::from_utf8_lossy(&parents.stdout).contains(&format!(
            "parent {}",
            String::from_utf8_lossy(&before.stdout).trim()
        )));
    }

    for args in [
        vec!["pull", "--ff-only", "--rebase", ".", "side"],
        vec!["pull", "--rebase", "--ff-only", ".", "side"],
    ] {
        let repo = local_rebase_fixture();
        let p = repo.path();
        let before = run_libra_command(&["rev-parse", "HEAD"], p);
        let out = run_libra_command(&args, p);
        assert_ne!(out.status.code(), Some(0));
        assert_eq!(
            run_libra_command(&["rev-parse", "HEAD"], p).stdout,
            before.stdout
        );
    }
}

// ---------------------------------------------------------------------------
// Issue #532 (GC-PL-04 / GC-PL-05) isolated harness, fixtures F1-F3, snapshot
// helper, and refusal-gate macro.
// ---------------------------------------------------------------------------

struct PlEnv {
    _root: TempDir,
    root: PathBuf,
    home: PathBuf,
    xdg_config_home: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl PlEnv {
    fn new() -> Self {
        let root_dir = tempdir().expect("create isolated pull test tempdir");
        let root = root_dir.path().to_path_buf();
        let home = root.join("_home");
        let xdg_config_home = home.join(".config");
        let global_db = home.join(".libra").join("config.db");
        let system_db = home.join(".libra").join("system.db");
        fs::create_dir_all(&xdg_config_home).expect("create isolated XDG_CONFIG_HOME");
        Self {
            _root: root_dir,
            root,
            home,
            xdg_config_home,
            global_db,
            system_db,
        }
    }

    fn run_with_env(
        &self,
        cwd: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> std::process::Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env("LIBRA_TEST", "1");
        #[cfg(not(windows))]
        cmd.env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        #[cfg(windows)]
        {
            for key in ["SYSTEMROOT", "WINDIR", "COMSPEC", "PATHEXT"] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            let system_root = std::env::var_os("SYSTEMROOT")
                .or_else(|| std::env::var_os("WINDIR"))
                .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows"));
            cmd.env("PATH", PathBuf::from(&system_root).join("System32"));
        }
        if let Some(llvm_profile_file) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", llvm_profile_file);
        }
        if let Some(backend) = std::env::var_os("LIBRA_STORAGE_BACKEND") {
            cmd.env("LIBRA_STORAGE_BACKEND", backend);
        }
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn isolated libra process")
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> std::process::Output {
        self.run_with_env(cwd, args, &[])
    }

    fn ok(&self, cwd: &Path, args: &[&str]) -> String {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "libra {:?} failed (code={:?})\nstdout:\n{}\nstderr:\n{}",
            args,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo(&self, dir: &Path) {
        fs::create_dir_all(dir).expect("create repo dir");
        self.ok(dir, &["init", "--vault", "false"]);
        self.ok(dir, &["config", "user.name", "PL Tester"]);
        self.ok(dir, &["config", "user.email", "pl@example.test"]);
    }

    fn commit(&self, repo: &Path, file: &str, content: &str, message: &str) -> String {
        let target = repo.join(file);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(&target, content).expect("write commit file");
        self.ok(repo, &["add", file]);
        self.ok(repo, &["commit", "-m", message, "--no-verify"]);
        self.ok(repo, &["rev-parse", "HEAD"])
    }
}

struct PlFixtureF1 {
    env: PlEnv,
    repo: PathBuf,
    c0: String,
    c1: String,
    c2: String,
}

impl PlFixtureF1 {
    fn new() -> Self {
        let env = PlEnv::new();
        let repo = env.root.join("f1");
        env.init_repo(&repo);
        let c0 = env.commit(&repo, "c0.c", "c0\n", "c0");
        env.ok(&repo, &["branch", "side"]);
        env.ok(&repo, &["switch", "side"]);
        let c1 = env.commit(&repo, "c1.c", "c1\n", "c1");
        // Lightweight tag on pulled commit per GC-PL-05 (R/M snapshot coverage).
        env.ok(&repo, &["tag", "t-up"]);
        env.ok(&repo, &["switch", "main"]);
        let c2 = env.commit(&repo, "c2.c", "c2\n", "c2");
        Self {
            env,
            repo,
            c0,
            c1,
            c2,
        }
    }

    fn from_c0() -> Self {
        let f1 = Self::new();
        f1.env.ok(&f1.repo, &["reset", "--hard", &f1.c0]);
        f1
    }

    fn new_conflict() -> Self {
        let env = PlEnv::new();
        let repo = env.root.join("f1c");
        env.init_repo(&repo);
        let c0 = env.commit(&repo, "shared", "base\n", "c0");
        env.ok(&repo, &["branch", "side"]);
        env.ok(&repo, &["switch", "side"]);
        let c1 = env.commit(&repo, "shared", "side\n", "c1");
        env.ok(&repo, &["switch", "main"]);
        let c2 = env.commit(&repo, "shared", "main\n", "c2");
        Self {
            env,
            repo,
            c0,
            c1,
            c2,
        }
    }
}

#[allow(dead_code)]
struct PlFixtureF2 {
    env: PlEnv,
    up: PathBuf,
    d: PathBuf,
    m1: String,
    m2: String,
    f1: String,
}

impl PlFixtureF2 {
    fn new() -> Self {
        let env = PlEnv::new();
        let up = env.root.join("up");
        env.init_repo(&up);
        let m1 = env.commit(&up, "m1.txt", "m1\n", "m1");
        env.ok(&up, &["branch", "feat"]);
        env.ok(&up, &["switch", "feat"]);
        let f1 = env.commit(&up, "f1.txt", "f1\n", "f1");
        env.ok(&up, &["switch", "main"]);
        let m2 = env.commit(&up, "m2.txt", "m2\n", "m2");

        let d = env.root.join("d");
        env.init_repo(&d);
        env.ok(&d, &["pull", "--no-rebase", "../up", "main"]);
        env.ok(&d, &["remote", "add", "origin", "../up"]);
        env.ok(&d, &["fetch", "origin"]);
        env.ok(&d, &["branch", "-u", "origin/main"]);

        Self {
            env,
            up,
            d,
            m1,
            m2,
            f1,
        }
    }
}

#[allow(dead_code)]
struct PlFixtureF3 {
    env: PlEnv,
    parent: PathBuf,
    child: PathBuf,
    p1: String,
}

#[allow(dead_code)]
impl PlFixtureF3 {
    fn new() -> Self {
        let env = PlEnv::new();
        let parent = env.root.join("parent");
        env.init_repo(&parent);
        let p1 = env.commit(&parent, "file", "one\n", "initial");
        let child = env.root.join("child");
        env.init_repo(&child);
        Self {
            env,
            parent,
            child,
            p1,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PlStateSnapshot {
    head_rev: (Option<i32>, Vec<u8>),
    head_sym: (Option<i32>, Vec<u8>),
    refs: Vec<u8>,
    sentinel_ref: Option<(Option<i32>, Vec<u8>)>,
    index_stage: Vec<u8>,
    worktree_files: Vec<(String, String)>,
}

fn collect_worktree_hashes(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
    use sha2::{Digest, Sha256};

    let mut entries: Vec<_> = fs::read_dir(dir)
        .expect("read worktree dir")
        .map(|entry| entry.expect("worktree dir entry"))
        .collect();
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let file_name = entry.file_name();
        if file_name == ".libra" {
            continue;
        }
        let metadata = fs::symlink_metadata(&path).expect("stat worktree entry");
        if metadata.is_dir() {
            collect_worktree_hashes(root, &path, out);
        } else {
            let rel = path
                .strip_prefix(root)
                .expect("relative worktree path")
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = fs::read(&path).expect("read worktree file");
            let digest = hex::encode(Sha256::digest(&bytes));
            out.push((rel, digest));
        }
    }
}

fn pl_state_snapshot(
    env: &PlEnv,
    repo: &Path,
    heads_only: bool,
    sentinel_ref: Option<&str>,
) -> PlStateSnapshot {
    let head_rev_out = env.run(repo, &["rev-parse", "HEAD"]);
    let head_sym_out = env.run(repo, &["symbolic-ref", "HEAD"]);
    let refs_out = if heads_only {
        env.run(repo, &["show-ref", "--heads"])
    } else {
        env.run(repo, &["show-ref"])
    };
    let sentinel_out = sentinel_ref.map(|r| {
        let out = env.run(repo, &["rev-parse", "--verify", r]);
        (out.status.code(), out.stdout)
    });
    let index_out = env.run(repo, &["ls-files", "--stage"]);
    let mut worktree_files = Vec::new();
    collect_worktree_hashes(repo, repo, &mut worktree_files);
    worktree_files.sort();
    PlStateSnapshot {
        head_rev: (head_rev_out.status.code(), head_rev_out.stdout),
        head_sym: (head_sym_out.status.code(), head_sym_out.stdout),
        refs: refs_out.stdout,
        sentinel_ref: sentinel_out,
        index_stage: index_out.stdout,
        worktree_files,
    }
}

#[allow(unused_macros)]
macro_rules! pull_refusal_gates {
    (
        r,
        names = [$code_fn:ident, $exit_fn:ident, $stdout_fn:ident, $state_fn:ident],
        setup = $setup:expr,
        argv = $argv:expr,
        code = $code:expr,
        exit = $exit:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Error-Code: {}", $code);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(
                matches, 1,
                "expected exactly one `{expected}` line in stderr:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some($exit),
                "expected exit {}, stderr:\n{}",
                $exit,
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, true, None);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, true, None);
            assert_eq!(
                after, before,
                "R-type refusal must leave repo state unchanged"
            );
        }
    };
    (
        d,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $state_sentinel_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident,
            $hint_fn:ident
        ],
        setup = $setup:expr,
        setup_sentinel = $setup_sentinel:expr,
        sentinel_ref = $sentinel_ref:expr,
        argv = $argv:expr,
        msg = $msg:expr,
        hint = $hint:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first,
                format!("error: {}", $msg),
                "unexpected first stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second,
                "Error-Code: LBR-REPO-003",
                "unexpected second stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "expected exit 128, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "D-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_sentinel_fn() {
            let (env, repo) = ($setup_sentinel)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "D-type refusal must leave sentinel ref and repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Hint: {}", $hint);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(
                matches, 1,
                "expected exactly one `{expected}` line in stderr:\n{stderr}"
            );
        }
    };
    (
        u,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $state_sentinel_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident
        ],
        setup = $setup:expr,
        setup_sentinel = $setup_sentinel:expr,
        sentinel_ref = $sentinel_ref:expr,
        argv = $argv:expr,
        msg = $msg:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first,
                format!("error: {}", $msg),
                "unexpected first stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second,
                "Error-Code: LBR-CLI-002",
                "unexpected second stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(129),
                "expected exit 129, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "U-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_sentinel_fn() {
            let (env, repo) = ($setup_sentinel)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "U-type refusal must leave sentinel ref and repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-CLI-002",
                "category": "cli",
                "exit_code": 129,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }
    };
    (
        x,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $state_sentinel_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident,
            $hint_fn:ident
        ],
        setup = $setup:expr,
        setup_sentinel = $setup_sentinel:expr,
        sentinel_ref = $sentinel_ref:expr,
        argv = $argv:expr,
        msg = $msg:expr,
        hint = $hint:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first,
                format!("error: {}", $msg),
                "unexpected first stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second,
                "Error-Code: LBR-UNSUPPORTED-001",
                "unexpected second stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "expected exit 128, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "X-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_sentinel_fn() {
            let (env, repo) = ($setup_sentinel)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "X-type refusal must leave sentinel ref and repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-UNSUPPORTED-001",
                "category": "internal",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
                "hints": [$hint],
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $hint_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Hint: {}", $hint);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(
                matches, 1,
                "expected exactly one `{expected}` line in stderr:\n{stderr}"
            );
        }
    };
    (
        s,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $state_sentinel_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident
        ],
        setup = $setup:expr,
        setup_sentinel = $setup_sentinel:expr,
        sentinel_ref = $sentinel_ref:expr,
        argv = $argv:expr,
        msg = $msg:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first,
                format!("fatal: {}", $msg),
                "unexpected first stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second,
                "Error-Code: LBR-REPO-003",
                "unexpected second stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "expected exit 128, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "S-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_sentinel_fn() {
            let (env, repo) = ($setup_sentinel)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "S-type refusal must leave sentinel ref and repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "fatal",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }
    };
    (
        a,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $state_sentinel_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident
        ],
        setup = $setup:expr,
        setup_sentinel = $setup_sentinel:expr,
        sentinel_ref = $sentinel_ref:expr,
        argv = $argv:expr,
        msg = $msg:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr
                .lines()
                .take_while(|line| !line.starts_with("Error-Code:"))
                .collect();
            let expected: Vec<&str> = $msg.lines().collect();
            assert_eq!(lines, expected, "unexpected A-type block in stderr:\n{stderr}");
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let matches = stderr
                .lines()
                .filter(|line| *line == "Error-Code: LBR-REPO-003")
                .count();
            assert_eq!(
                matches, 1,
                "expected exactly one `Error-Code: LBR-REPO-003` line in stderr:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "expected exit 128, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "A-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_sentinel_fn() {
            let (env, repo) = ($setup_sentinel)();
            let before = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, false, $sentinel_ref);
            assert_eq!(
                after, before,
                "A-type refusal must leave sentinel ref and repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": $msg,
            });
            assert_eq!(parsed, expected);
        }
    };
    (
        m,
        names = [
            $msg_fn:ident,
            $code_fn:ident,
            $exit_fn:ident,
            $stdout_fn:ident,
            $state_fn:ident,
            $json_fn:ident,
            $machine_lines_fn:ident,
            $machine_json_fn:ident
        ],
        setup = $setup:expr,
        argv = $argv:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $msg_fn() {
            let (env, repo, expected_msg) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(
                first,
                format!("error: {expected_msg}"),
                "unexpected first stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo, _expected_msg) = ($setup)();
            let out = env.run(&repo, $argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(
                second,
                "Error-Code: LBR-REPO-003",
                "unexpected second stderr line:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo, _expected_msg) = ($setup)();
            let out = env.run(&repo, $argv);
            assert_eq!(
                out.status.code(),
                Some(128),
                "expected exit 128, stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo, _expected_msg) = ($setup)();
            let out = env.run(&repo, $argv);
            assert!(
                out.stdout.is_empty(),
                "expected 0-byte stdout, got:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo, _expected_msg) = ($setup)();
            let before = pl_state_snapshot(&env, &repo, true, None);
            let _out = env.run(&repo, $argv);
            let after = pl_state_snapshot(&env, &repo, true, None);
            assert_eq!(
                after, before,
                "M-type refusal must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $json_fn() {
            let (env, repo, expected_msg) = ($setup)();
            let mut json_argv = vec!["--json"];
            json_argv.extend_from_slice($argv);
            let out = env.run(&repo, &json_argv);
            let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(
                |e| {
                    panic!(
                        "invalid --json stderr ({e}): {}",
                        String::from_utf8_lossy(&out.stderr)
                    )
                },
            );
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": expected_msg,
                "details": { "phase": "merge" },
            });
            assert_eq!(parsed, expected);
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_lines_fn() {
            let (env, repo, _expected_msg) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr.lines().count(),
                1,
                "expected single-line --machine stderr, got:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $machine_json_fn() {
            let (env, repo, expected_msg) = ($setup)();
            let mut machine_argv = vec!["--machine"];
            machine_argv.extend_from_slice($argv);
            let out = env.run(&repo, &machine_argv);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("invalid --machine json ({e}): {stderr}"));
            let expected = serde_json::json!({
                "ok": false,
                "error_code": "LBR-REPO-003",
                "category": "repo",
                "exit_code": 128,
                "severity": "error",
                "message": expected_msg,
                "details": { "phase": "merge" },
            });
            assert_eq!(parsed, expected);
        }
    };
}

// ---------------------------------------------------------------------------
// PL-01: explicit `<repository> <refspec>` rebase target
// ---------------------------------------------------------------------------

#[test]
fn pl01_rebase_dot_refspec_replays_onto_fetched_tip() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl01_rebase_dot_commit_count() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-list", "--count", "HEAD"]), "3");
}

#[test]
fn pl01_rebase_dot_no_merges() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(
        f1.env
            .ok(&f1.repo, &["rev-list", "--merges", "--count", "HEAD"]),
        "0"
    );
}

#[test]
fn pl01_short_r_dot_refspec_replays() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "-r", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl01_rebase_path_refspec_replays() {
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.d, &["reset", "--hard", &f2.m1]);
    f2.env.commit(&f2.d, "local.txt", "local\n", "L");
    f2.env.ok(&f2.d, &["pull", "--rebase", "../up", "feat"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD~1"]), f2.f1);
}

#[test]
fn pl01_rebase_configured_remote_refspec_replays() {
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.d, &["reset", "--hard", &f2.m1]);
    f2.env.commit(&f2.d, "local.txt", "local\n", "L");
    f2.env.ok(&f2.d, &["pull", "--rebase", "origin", "feat"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD~1"]), f2.f1);
}

#[test]
fn pl01_rebase_dot_json_upstream_display() {
    let f1 = PlFixtureF1::new();
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side");
    let parsed = parse_json_stdout(&out);
    assert_eq!(parsed["data"]["upstream"], "./side");
}

#[test]
fn pl01_rebase_dot_json_status_completed() {
    let f1 = PlFixtureF1::new();
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side");
    let parsed = parse_json_stdout(&out);
    assert_eq!(parsed["data"]["rebase"]["status"], "completed");
}

#[cfg(unix)]
#[test]
fn pl01_anonymous_rebase_hook_arg() {
    use std::os::unix::fs::PermissionsExt;

    let f1 = PlFixtureF1::new();
    let hook_log = f1.repo.join("pre-rebase.log");
    let hook_path = f1.repo.join(".libra/hooks/pre-rebase");
    fs::write(
        &hook_path,
        "#!/bin/sh\nset -e\nprintf '%s:%s\\n' \"$1\" \"$2\" >> \"$LIBRA_WORK_TREE/pre-rebase.log\"\n",
    )
    .expect("write pre-rebase hook");
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755))
        .expect("chmod pre-rebase hook");

    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    let log = fs::read_to_string(&hook_log).expect("read pre-rebase hook log");
    assert_eq!(log, format!("{}:\n", f1.c1));
    assert!(
        f1.env
            .ok(
                &f1.repo,
                &["for-each-ref", "--format=%(refname)", "refs/remotes"]
            )
            .trim()
            .is_empty(),
        "anonymous pull --rebase must keep FETCH_HEAD-only semantics and create no refs/remotes/*"
    );
}

#[test]
#[allow(non_snake_case)]
fn pl01_rebase_conflict__code() {
    let f1c = PlFixtureF1::new_conflict();
    let out = f1c.env.run(&f1c.repo, &["pull", "--rebase", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let matches = stderr
        .lines()
        .filter(|line| *line == "Error-Code: LBR-CONFLICT-001")
        .count();
    assert_eq!(matches, 1, "expected LBR-CONFLICT-001 in stderr:\n{stderr}");
}

#[test]
#[allow(non_snake_case)]
fn pl01_rebase_conflict__exit() {
    let f1c = PlFixtureF1::new_conflict();
    let out = f1c.env.run(&f1c.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl01_rebase_conflict__abort_restores() {
    let f1c = PlFixtureF1::new_conflict();
    let out = f1c.env.run(&f1c.repo, &["pull", "--rebase", ".", "side"]);
    assert!(!out.status.success(), "expected rebase conflict");
    f1c.env.ok(&f1c.repo, &["rebase", "--abort"]);
    assert_eq!(f1c.env.ok(&f1c.repo, &["rev-parse", "HEAD"]), f1c.c2);
}

#[test]
#[allow(non_snake_case)]
fn pl01_rebase_conflict__continue_completes() {
    let f1c = PlFixtureF1::new_conflict();
    let out = f1c.env.run(&f1c.repo, &["pull", "--rebase", ".", "side"]);
    assert!(!out.status.success(), "expected rebase conflict");
    fs::write(f1c.repo.join("shared"), "resolved\n").expect("write resolved shared");
    f1c.env.ok(&f1c.repo, &["add", "shared"]);
    f1c.env.ok(&f1c.repo, &["rebase", "--continue"]);
    assert_eq!(f1c.env.ok(&f1c.repo, &["rev-parse", "HEAD~1"]), f1c.c1);
}

// ---------------------------------------------------------------------------
// PL-02: CLI rebase and fast-forward flag precedence
// ---------------------------------------------------------------------------

#[test]
fn pl02_rebase_no_ff_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--no-ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl02_rebase_ff_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl02_rebase_ff_only_fast_forwards() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--ff-only", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl02_ff_only_rebase_fast_forwards() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--ff-only", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl02_ff_then_no_ff_merges() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--ff", "--no-ff", ".", "side"]);
    let parents = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3, "{parents}");
}

#[test]
fn pl02_no_ff_then_ff_fast_forwards() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--no-ff", "--ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl02_no_ff_then_ff_only_fast_forwards() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--no-ff", "--ff-only", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl02_ff_only_then_no_ff_merges() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--ff-only", "--no-ff", ".", "side"]);
    let parents = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3, "{parents}");
}

pull_refusal_gates!(
    r,
    names = [
        pl02_ff_only_rebase_diverged__code,
        pl02_ff_only_rebase_diverged__exit,
        pl02_ff_only_rebase_diverged__stdout,
        pl02_ff_only_rebase_diverged__state
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    argv = &["pull", "--ff-only", "--rebase", ".", "side"],
    code = "LBR-CONFLICT-002",
    exit = 128
);

pull_refusal_gates!(
    r,
    names = [
        pl02_rebase_ff_only_diverged__code,
        pl02_rebase_ff_only_diverged__exit,
        pl02_rebase_ff_only_diverged__stdout,
        pl02_rebase_ff_only_diverged__state
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    argv = &["pull", "--rebase", "--ff-only", ".", "side"],
    code = "LBR-CONFLICT-002",
    exit = 128
);

// ---------------------------------------------------------------------------
// PL-03: config and merge-only flags in mode selection
// ---------------------------------------------------------------------------

#[test]
fn pl03_cfg_rebase_beats_no_ff() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
    f1.env.ok(&f1.repo, &["pull", "--no-ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_cfg_rebase_beats_ff() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
    f1.env.ok(&f1.repo, &["pull", "--ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_branch_rebase_beats_no_ff() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["config", "branch.main.rebase", "true"]);
    f1.env.ok(&f1.repo, &["pull", "--no-ff", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_no_rebase_beats_cfg_ff_only() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.ff", "only"]);
    f1.env.ok(&f1.repo, &["pull", "--no-rebase", ".", "side"]);
    let parents = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(parents.split_whitespace().count(), 3, "{parents}");
}

#[test]
fn pl03_rebase_beats_cfg_ff_only() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.ff", "only"]);
    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_cfg_rebase_ignores_squash() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
    f1.env.ok(&f1.repo, &["pull", "--squash", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_rebase_ignores_no_commit() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--no-commit", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl03_commit_then_rebase_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["pull", "--commit", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

pull_refusal_gates!(
    r,
    names = [
        pl03_cfg_rebase_and_ff_only_diverged__code,
        pl03_cfg_rebase_and_ff_only_diverged__exit,
        pl03_cfg_rebase_and_ff_only_diverged__stdout,
        pl03_cfg_rebase_and_ff_only_diverged__state
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
        f1.env.ok(&f1.repo, &["config", "pull.ff", "only"]);
        (f1.env, f1.repo)
    },
    argv = &["pull", ".", "side"],
    code = "LBR-CONFLICT-002",
    exit = 128
);

// ---------------------------------------------------------------------------
// PL-15: pre-fetch clean check on requested rebase & fast-forward dispatch
// ---------------------------------------------------------------------------

#[test]
fn pl15_rebase_ff_possible_merge_object() {
    let f1 = PlFixtureF1::from_c0();
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side (ff)");
    let parsed = parse_json_stdout(&out);
    assert_eq!(parsed["data"]["merge"]["strategy"], "fast-forward");
}

#[test]
fn pl15_rebase_ff_possible_no_rebase_object() {
    let f1 = PlFixtureF1::from_c0();
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side (ff)");
    let parsed = parse_json_stdout(&out);
    assert!(
        parsed["data"]
            .as_object()
            .expect("data object")
            .get("rebase")
            .is_none(),
        "data must not contain rebase key: {parsed}"
    );
}

#[test]
fn pl15_rebase_up_to_date_merge_object() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["reset", "--hard", &f1.c1]);
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side (up to date)");
    let parsed = parse_json_stdout(&out);
    assert_eq!(parsed["data"]["merge"]["up_to_date"], true);
}

#[test]
fn pl15_rebase_ff_squash_keeps_head() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--squash", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c0);
}

#[test]
fn pl15_rebase_ff_squash_stages_target() {
    let f1 = PlFixtureF1::from_c0();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--squash", ".", "side"]);
    let ls = f1.env.ok(&f1.repo, &["ls-files"]);
    assert!(
        ls.lines().any(|line| line == "c1.c"),
        "expected c1.c in ls-files output:\n{ls}"
    );
}

#[test]
fn pl15_rebase_ff_autostash_dirty() {
    let f1 = PlFixtureF1::from_c0();
    fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
    f1.env
        .ok(&f1.repo, &["pull", "--rebase", "--autostash", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl15_untracked_does_not_block() {
    let f1 = PlFixtureF1::new();
    fs::write(f1.repo.join("u.txt"), "untracked\n").expect("write untracked file");
    f1.env.ok(&f1.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl15_local_ahead_status() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["reset", "--hard", &f1.c1]);
    let _local = f1.env.commit(&f1.repo, "local.txt", "ahead\n", "L");
    let out = f1
        .env
        .run(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_cli_success(&out, "json pull --rebase . side (local ahead)");
    let parsed = parse_json_stdout(&out);
    assert_eq!(parsed["data"]["rebase"]["status"], "already-up-to-date");
}

#[test]
fn pl15_local_ahead_keeps_head() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["reset", "--hard", &f1.c1]);
    let local = f1.env.commit(&f1.repo, "local.txt", "ahead\n", "L");
    f1.env
        .ok(&f1.repo, &["--json", "pull", "--rebase", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), local);
}

fn pl15_setup_f1_c0_sentinel() -> PlFixtureF1 {
    let f1 = PlFixtureF1::from_c0();
    // Seed `refs/remotes/local/side` at `c0` (not `c1`) so any premature fetch
    // would advance it and trip `__state_sentinel`.
    f1.env.ok(
        &f1.repo,
        &["fetch", ".", "refs/heads/main:refs/remotes/local/side"],
    );
    assert_eq!(
        f1.env.ok(
            &f1.repo,
            &["rev-parse", "--verify", "refs/remotes/local/side"]
        ),
        f1.c0
    );
    f1
}

pull_refusal_gates!(
    d,
    names = [
        pl15_dirty_unstaged__msg,
        pl15_dirty_unstaged__code,
        pl15_dirty_unstaged__exit,
        pl15_dirty_unstaged__stdout,
        pl15_dirty_unstaged__state,
        pl15_dirty_unstaged__state_sentinel,
        pl15_dirty_unstaged__json,
        pl15_dirty_unstaged__machine_lines,
        pl15_dirty_unstaged__machine_json,
        pl15_dirty_unstaged__hint
    ],
    setup = || {
        let f1 = PlFixtureF1::from_c0();
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    setup_sentinel = || {
        let f1 = pl15_setup_f1_c0_sentinel();
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", "--rebase", ".", "side"],
    msg = "cannot pull with rebase: You have unstaged changes.",
    hint = "Please commit or stash them."
);

pull_refusal_gates!(
    d,
    names = [
        pl15_dirty_index__msg,
        pl15_dirty_index__code,
        pl15_dirty_index__exit,
        pl15_dirty_index__stdout,
        pl15_dirty_index__state,
        pl15_dirty_index__state_sentinel,
        pl15_dirty_index__json,
        pl15_dirty_index__machine_lines,
        pl15_dirty_index__machine_json,
        pl15_dirty_index__hint
    ],
    setup = || {
        let f1 = PlFixtureF1::from_c0();
        fs::write(f1.repo.join("n.txt"), "staged\n").expect("write n.txt");
        f1.env.ok(&f1.repo, &["add", "n.txt"]);
        (f1.env, f1.repo)
    },
    setup_sentinel = || {
        let f1 = pl15_setup_f1_c0_sentinel();
        fs::write(f1.repo.join("n.txt"), "staged\n").expect("write n.txt");
        f1.env.ok(&f1.repo, &["add", "n.txt"]);
        (f1.env, f1.repo)
    },
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", "--rebase", ".", "side"],
    msg = "cannot pull with rebase: Your index contains uncommitted changes.",
    hint = "Please commit or stash them."
);

pull_refusal_gates!(
    d,
    names = [
        pl15_dirty_unstaged_ff_only__msg,
        pl15_dirty_unstaged_ff_only__code,
        pl15_dirty_unstaged_ff_only__exit,
        pl15_dirty_unstaged_ff_only__stdout,
        pl15_dirty_unstaged_ff_only__state,
        pl15_dirty_unstaged_ff_only__state_sentinel,
        pl15_dirty_unstaged_ff_only__json,
        pl15_dirty_unstaged_ff_only__machine_lines,
        pl15_dirty_unstaged_ff_only__machine_json,
        pl15_dirty_unstaged_ff_only__hint
    ],
    setup = || {
        let f1 = PlFixtureF1::from_c0();
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    setup_sentinel = || {
        let f1 = pl15_setup_f1_c0_sentinel();
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", "--rebase", "--ff-only", ".", "side"],
    msg = "cannot pull with rebase: You have unstaged changes.",
    hint = "Please commit or stash them."
);

pull_refusal_gates!(
    d,
    names = [
        pl15_dirty_cfg_rebase__msg,
        pl15_dirty_cfg_rebase__code,
        pl15_dirty_cfg_rebase__exit,
        pl15_dirty_cfg_rebase__stdout,
        pl15_dirty_cfg_rebase__state,
        pl15_dirty_cfg_rebase__state_sentinel,
        pl15_dirty_cfg_rebase__json,
        pl15_dirty_cfg_rebase__machine_lines,
        pl15_dirty_cfg_rebase__machine_json,
        pl15_dirty_cfg_rebase__hint
    ],
    setup = || {
        let f1 = PlFixtureF1::from_c0();
        f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    setup_sentinel = || {
        let f1 = pl15_setup_f1_c0_sentinel();
        f1.env.ok(&f1.repo, &["config", "pull.rebase", "true"]);
        fs::write(f1.repo.join("c0.c"), "c0\ndirty\n").expect("modify c0.c");
        (f1.env, f1.repo)
    },
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", ".", "side"],
    msg = "cannot pull with rebase: You have unstaged changes.",
    hint = "Please commit or stash them."
);

// ---------------------------------------------------------------------------
// PL-04: `--rebase[=<mode>]` / `-r[=<mode>]` value grammar
// (Interactive mode is covered by the PL-13 test suite below.)
// ---------------------------------------------------------------------------

fn pl04_setup_f1_c2_sentinel() -> (PlEnv, PathBuf) {
    let f1 = PlFixtureF1::new();
    f1.env.ok(
        &f1.repo,
        &["fetch", ".", "refs/heads/side:refs/remotes/local/side"],
    );
    f1.env.ok(
        &f1.repo,
        &["rev-parse", "--verify", "refs/remotes/local/side"],
    );
    (f1.env, f1.repo)
}

#[test]
fn pl04_rebase_true_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase=true", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl04_rebase_false_merges() {
    let f1 = PlFixtureF1::new();
    f1.env
        .ok(&f1.repo, &["pull", "--rebase=false", ".", "side"]);
    let line = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl04_rebase_empty_merges() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase=", ".", "side"]);
    let line = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl04_rebase_uppercase_yes_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase=YES", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl04_rebase_off_merges() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "--rebase=off", ".", "side"]);
    let line = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl04_last_rebase_wins() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(
        &f1.repo,
        &[
            "pull",
            "--no-rebase",
            "--rebase=false",
            "--rebase",
            ".",
            "side",
        ],
    );
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl04_last_no_rebase_wins() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(
        &f1.repo,
        &["pull", "--rebase=true", "--no-rebase", ".", "side"],
    );
    let line = f1
        .env
        .ok(&f1.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl04_short_rtrue_rebases() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["pull", "-rtrue", ".", "side"]);
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

pull_refusal_gates!(
    u,
    names = [
        pl04_invalid__msg,
        pl04_invalid__code,
        pl04_invalid__exit,
        pl04_invalid__stdout,
        pl04_invalid__state,
        pl04_invalid__state_sentinel,
        pl04_invalid__json,
        pl04_invalid__machine_lines,
        pl04_invalid__machine_json
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    setup_sentinel = pl04_setup_f1_c2_sentinel,
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", "--rebase=invalid", ".", "side"],
    msg = "invalid value for '--rebase': 'invalid'"
);

#[test]
fn pl04_merges_and_short_m_rebase_succeed() {
    for flag in ["--rebase=merges", "--rebase=m"] {
        let f1 = PlFixtureF1::new();
        let out = f1.env.run(&f1.repo, &["pull", flag, ".", "side"]);
        assert!(
            out.status.success(),
            "{flag} must succeed (DEFER-PL-05); stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
    }
}

#[test]
#[allow(non_snake_case)]
fn pl04_cfg_capital_merges__msg() {
    let f1 = PlFixtureF1::new();
    f1.env.ok(&f1.repo, &["config", "pull.rebase", "Merges"]);
    let out = f1.env.run(&f1.repo, &["pull", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: bad config value 'Merges' for 'pull.rebase' (expected a Git boolean)",
        "stderr:\n{stderr}"
    );
}

pull_refusal_gates!(
    r,
    names = [
        pl04_cfg_capital_merges__code,
        pl04_cfg_capital_merges__exit,
        pl04_cfg_capital_merges__stdout,
        pl04_cfg_capital_merges__state
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        f1.env.ok(&f1.repo, &["config", "pull.rebase", "Merges"]);
        (f1.env, f1.repo)
    },
    argv = &["pull", ".", "side"],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn pl04_preserve__msg() {
    let f1 = PlFixtureF1::new();
    let out = f1
        .env
        .run(&f1.repo, &["pull", "--rebase=preserve", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: invalid value for '--rebase': 'preserve'",
        "stderr:\n{stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn pl04_short_rv__msg() {
    let f1 = PlFixtureF1::new();
    let out = f1.env.run(&f1.repo, &["pull", "-rv", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: invalid value for '--rebase': 'v'",
        "stderr:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// PL-05: Unborn branch rebase-mode pull
// ---------------------------------------------------------------------------

fn pl05_setup_staged() -> (PlEnv, PathBuf, String) {
    let f3 = PlFixtureF3::new();
    fs::write(f3.child.join("staged-file"), "staged\n").expect("write staged-file");
    f3.env.ok(&f3.child, &["add", "staged-file"]);
    (f3.env, f3.child, f3.p1)
}

fn pl05_setup_staged_sentinel() -> (PlEnv, PathBuf) {
    let f3 = PlFixtureF3::new();
    f3.env.ok(
        &f3.child,
        &[
            "fetch",
            "../parent",
            "refs/heads/main:refs/remotes/parent/main",
        ],
    );
    f3.env.ok(
        &f3.child,
        &["rev-parse", "--verify", "refs/remotes/parent/main"],
    );
    fs::write(f3.child.join("staged-file"), "staged\n").expect("write staged-file");
    f3.env.ok(&f3.child, &["add", "staged-file"]);
    (f3.env, f3.child)
}

#[test]
fn pl05_unborn_rebase_sets_head() {
    let f3 = PlFixtureF3::new();
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    assert_eq!(f3.env.ok(&f3.child, &["rev-parse", "HEAD"]), f3.p1);
}

#[test]
fn pl05_unborn_rebase_checks_out_file() {
    let f3 = PlFixtureF3::new();
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    assert_eq!(
        fs::read_to_string(f3.child.join("file")).expect("read checked out file"),
        "one\n"
    );
}

#[test]
fn pl05_unborn_rebase_twice_keeps_head() {
    let f3 = PlFixtureF3::new();
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    assert_eq!(f3.env.ok(&f3.child, &["rev-parse", "HEAD"]), f3.p1);
}

#[test]
fn pl05_unborn_rebase_keeps_untracked() {
    let f3 = PlFixtureF3::new();
    fs::write(f3.child.join("zzz"), "local\n").expect("write untracked zzz");
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    assert_eq!(
        fs::read_to_string(f3.child.join("zzz")).expect("read zzz"),
        "local\n"
    );
}

#[test]
fn pl05_unborn_rebase_json_old_commit_null() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["--json", "pull", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse pull --json stdout");
    assert!(
        parsed["data"]["merge"]["old_commit"].is_null(),
        "expected data.merge.old_commit == null, got: {parsed}"
    );
}

#[test]
fn pl05_unborn_rebase_quiet_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-q", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl05_unborn_rebase_quiet_stderr_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-q", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl05_unborn_rebase_quiet_rerun_stderr_empty() {
    let f3 = PlFixtureF3::new();
    f3.env
        .ok(&f3.child, &["pull", "-q", "--rebase", "../parent"]);
    let out = f3
        .env
        .run(&f3.child, &["pull", "-q", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl05_fetch_witness_control() {
    let f3 = PlFixtureF3::new();
    f3.env.ok(&f3.child, &["pull", "--rebase", "../parent"]);
    let witness = f3.env.run(&f3.child, &["cat-file", "-e", &f3.p1]);
    assert!(
        witness.status.success(),
        "expected fetched parent commit {} to exist in child",
        f3.p1
    );
}

pull_refusal_gates!(
    s,
    names = [
        pl05_unborn_staged__msg,
        pl05_unborn_staged__code,
        pl05_unborn_staged__exit,
        pl05_unborn_staged__stdout,
        pl05_unborn_staged__state,
        pl05_unborn_staged__state_sentinel,
        pl05_unborn_staged__json,
        pl05_unborn_staged__machine_lines,
        pl05_unborn_staged__machine_json
    ],
    setup = || {
        let (env, child, _) = pl05_setup_staged();
        (env, child)
    },
    setup_sentinel = pl05_setup_staged_sentinel,
    sentinel_ref = Some("refs/remotes/parent/main"),
    argv = &["pull", "--rebase", "../parent"],
    msg = "Updating an unborn branch with changes added to the index."
);

#[test]
#[allow(non_snake_case)]
fn pl05_unborn_staged__no_fetch() {
    let (env, child, p1) = pl05_setup_staged();
    let _out = env.run(&child, &["pull", "--rebase", "../parent"]);
    let witness = env.run(&child, &["cat-file", "-e", &p1]);
    assert!(
        !witness.status.success(),
        "refused unborn pull --rebase must not fetch parent commit {p1}"
    );
}

pull_refusal_gates!(
    s,
    names = [
        pl05_unborn_staged_ff_only__msg,
        pl05_unborn_staged_ff_only__code,
        pl05_unborn_staged_ff_only__exit,
        pl05_unborn_staged_ff_only__stdout,
        pl05_unborn_staged_ff_only__state,
        pl05_unborn_staged_ff_only__state_sentinel,
        pl05_unborn_staged_ff_only__json,
        pl05_unborn_staged_ff_only__machine_lines,
        pl05_unborn_staged_ff_only__machine_json
    ],
    setup = || {
        let (env, child, _) = pl05_setup_staged();
        (env, child)
    },
    setup_sentinel = pl05_setup_staged_sentinel,
    sentinel_ref = Some("refs/remotes/parent/main"),
    argv = &["pull", "--rebase", "--ff-only", "../parent"],
    msg = "Updating an unborn branch with changes added to the index."
);

#[test]
#[allow(non_snake_case)]
fn pl05_unborn_staged_ff_only__no_fetch() {
    let (env, child, p1) = pl05_setup_staged();
    let _out = env.run(&child, &["pull", "--rebase", "--ff-only", "../parent"]);
    let witness = env.run(&child, &["cat-file", "-e", &p1]);
    assert!(
        !witness.status.success(),
        "refused unborn pull --rebase --ff-only must not fetch parent commit {p1}"
    );
}

// ---------------------------------------------------------------------------
// PL-06: Pull human output channels
// ---------------------------------------------------------------------------

fn is_restore_report_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("Updated ") else {
        return false;
    };
    let Some(digits) = rest.strip_suffix(" path(s) from HEAD") else {
        return false;
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn pl06_setup_f2_ff() -> (PlFixtureF2, String) {
    let f2 = PlFixtureF2::new();
    let m3 = f2.env.commit(&f2.up, "m3.txt", "m3\n", "m3");
    (f2, m3)
}

#[test]
fn pl06_ff_stderr_first_line_from() {
    let (f2, _m3) = pl06_setup_f2_ff();
    let out = f2.env.run(&f2.d, &["pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl06_ff_stderr_ref_update_line() {
    let (f2, m3) = pl06_setup_f2_ff();
    let out = f2.env.run(&f2.d, &["pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().nth(1).unwrap_or(""),
        format!(
            "   {:<17} {:<10} -> origin/main",
            format!("{}..{}", &f2.m2[..7], &m3[..7]),
            "main"
        ),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl06_ff_stdout_rendered_lines() {
    let (f2, m3) = pl06_setup_f2_ff();
    let out = f2.env.run(&f2.d, &["pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let rendered: Vec<&str> = stdout
        .lines()
        .filter(|line| !is_restore_report_line(line))
        .collect();
    assert_eq!(
        rendered,
        vec![
            format!("Updating {}..{}", &f2.m2[..7], &m3[..7]),
            "Fast-forward".to_string(),
            " 1 file changed".to_string(),
        ],
        "stdout:\n{stdout}"
    );
}

#[test]
fn pl06_rebase_stdout_empty() {
    let (f2, _m3) = pl06_setup_f2_ff();
    let _local = f2.env.commit(&f2.d, "local.txt", "local\n", "local");
    let out = f2.env.run(&f2.d, &["pull", "--rebase"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "expected empty stdout on rebase pull, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl06_rebase_stderr_summary_last_line() {
    let (f2, _m3) = pl06_setup_f2_ff();
    let local = f2.env.commit(&f2.d, "local.txt", "local\n", "local");
    let out = f2.env.run(&f2.d, &["pull", "--rebase"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _new_head = f2.env.ok(&f2.d, &["rev-parse", "HEAD"]);
    let _local = local;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().last().unwrap_or(""),
        "Successfully rebased and updated refs/heads/main.",
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl06_initial_pull_rendered_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3.env.run(&f3.child, &["pull", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let rendered: Vec<&str> = stdout
        .lines()
        .filter(|line| !is_restore_report_line(line))
        .collect();
    assert!(rendered.is_empty(), "stdout:\n{stdout}");
}

#[test]
fn pl06_initial_pull_stderr_from() {
    let f3 = PlFixtureF3::new();
    let out = f3.env.run(&f3.child, &["pull", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl06_json_ff_stderr_empty() {
    let (f2, _m3) = pl06_setup_f2_ff();
    let out = f2.env.run(&f2.d, &["--json", "pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// ---------------------------------------------------------------------------
// PL-07: `-v` / `-q` ordering semantics
// ---------------------------------------------------------------------------

#[test]
fn pl07_verbose_no_rebase_reports_on_stderr() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-v", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl07_verbose_rebase_reports_on_stderr() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-v", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl07_v_then_q_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-v", "-q", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl07_v_then_q_stderr_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-v", "-q", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl07_q_then_v_reports_on_stderr() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-q", "-v", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl07_bundle_qv_reports_on_stderr() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-qv", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.lines().next().unwrap_or("").starts_with("From "),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl07_bundle_vq_stderr_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-vq", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl07_help_lists_verbose() {
    let f3 = PlFixtureF3::new();
    let out = f3.env.run(&f3.child, &["pull", "--help"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("-v, --verbose"),
        "expected `-v, --verbose` in pull --help:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// PL-08: `--log[=<n>]` / `--no-log` and `merge.log` (Fixture F4)
// ---------------------------------------------------------------------------

struct PlFixtureF4 {
    env: PlEnv,
    repo: PathBuf,
    side_tip: String,
}

impl PlFixtureF4 {
    fn new() -> Self {
        let env = PlEnv::new();
        let repo = env.root.join("f4");
        env.init_repo(&repo);
        let _initial = env.commit(&repo, "afile", "original\n", "initial");
        env.ok(&repo, &["branch", "side"]);
        env.ok(&repo, &["switch", "side"]);
        let _s1 = env.commit(&repo, "s1.txt", "second\n", "second commit");
        let side_tip = env.commit(&repo, "s2.txt", "dollar\n", "do not clobber $Dollar signs");
        env.ok(&repo, &["tag", "t-up"]);
        env.ok(&repo, &["switch", "main"]);
        let _b = env.commit(&repo, "bfile", "b\n", "add bfile");
        Self {
            env,
            repo,
            side_tip,
        }
    }
}

fn pl_head_commit_message(env: &PlEnv, repo: &Path) -> String {
    let out = env.run(repo, &["cat-file", "-p", "HEAD"]);
    assert!(
        out.status.success(),
        "cat-file -p HEAD failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = String::from_utf8_lossy(&out.stdout);
    raw.split_once("\n\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default()
}

fn pl08_setup_f4_sentinel() -> (PlEnv, PathBuf) {
    let f4 = PlFixtureF4::new();
    f4.env.ok(
        &f4.repo,
        &["fetch", ".", "refs/heads/side:refs/remotes/local/side"],
    );
    f4.env.ok(
        &f4.repo,
        &["rev-parse", "--verify", "refs/remotes/local/side"],
    );
    (f4.env, f4.repo)
}

#[test]
fn pl08_log_full() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(
        msg.lines().any(|l| l == "  second commit"),
        "commit message:\n{msg}"
    );
}

#[test]
fn pl08_log_one_keeps_newest() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log=1", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(
        msg.lines().any(|l| l == "  do not clobber $Dollar signs"),
        "commit message:\n{msg}"
    );
}

#[test]
fn pl08_log_one_drops_older() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log=1", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(!msg.contains("second commit"), "commit message:\n{msg}");
}

#[test]
fn pl08_log_then_no_log() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(
        &f4.repo,
        &["pull", "--no-rebase", "--log", "--no-log", ".", "side"],
    );
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(!msg.contains("second commit"), "commit message:\n{msg}");
}

#[test]
fn pl08_no_log_then_log() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(
        &f4.repo,
        &["pull", "--no-rebase", "--no-log", "--log", ".", "side"],
    );
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(
        msg.lines().any(|l| l == "  second commit"),
        "commit message:\n{msg}"
    );
}

#[test]
fn pl08_cfg_merge_log() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(&f4.repo, &["config", "merge.log", "true"]);
    f4.env.ok(&f4.repo, &["pull", "--no-rebase", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(
        msg.lines().any(|l| l == "  second commit"),
        "commit message:\n{msg}"
    );
}

#[test]
fn pl08_cfg_merge_log_no_log() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(&f4.repo, &["config", "merge.log", "true"]);
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--no-log", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(!msg.contains("second commit"), "commit message:\n{msg}");
}

#[test]
fn pl08_log_zero() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log=0", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(!msg.contains("second commit"), "commit message:\n{msg}");
}

#[test]
fn pl08_log_negative() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log=-1", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(!msg.contains("second commit"), "commit message:\n{msg}");
}

#[test]
fn pl08_log_k_suffix() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--no-rebase", "--log=1k", ".", "side"]);
    let msg = pl_head_commit_message(&f4.env, &f4.repo);
    assert!(
        msg.lines().any(|l| l == "  second commit"),
        "commit message:\n{msg}"
    );
}

#[test]
fn pl08_rebase_ignores_log() {
    let f4 = PlFixtureF4::new();
    f4.env
        .ok(&f4.repo, &["pull", "--rebase", "--log", ".", "side"]);
    assert_eq!(f4.env.ok(&f4.repo, &["rev-parse", "HEAD~1"]), f4.side_tip);
}

pull_refusal_gates!(
    u,
    names = [
        pl08_log_invalid__msg,
        pl08_log_invalid__code,
        pl08_log_invalid__exit,
        pl08_log_invalid__stdout,
        pl08_log_invalid__state,
        pl08_log_invalid__state_sentinel,
        pl08_log_invalid__json,
        pl08_log_invalid__machine_lines,
        pl08_log_invalid__machine_json
    ],
    setup = || {
        let f4 = PlFixtureF4::new();
        (f4.env, f4.repo)
    },
    setup_sentinel = pl08_setup_f4_sentinel,
    sentinel_ref = Some("refs/remotes/local/side"),
    argv = &["pull", "--no-rebase", "--log=x", ".", "side"],
    msg = "option `log' expects an integer value with an optional k/m/g suffix"
);

#[test]
#[allow(non_snake_case)]
fn pl08_cfg_merge_log_invalid__msg() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(&f4.repo, &["config", "merge.log", "bogus"]);
    let out = f4.env.run(&f4.repo, &["pull", "--no-rebase", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: bad config value 'bogus' for 'merge.log' (expected a boolean or non-negative integer)",
        "stderr:\n{stderr}"
    );
}

pull_refusal_gates!(
    r,
    names = [
        pl08_cfg_merge_log_invalid__code,
        pl08_cfg_merge_log_invalid__exit,
        pl08_cfg_merge_log_invalid__stdout,
        pl08_cfg_merge_log_invalid__state
    ],
    setup = || {
        let f4 = PlFixtureF4::new();
        f4.env.ok(&f4.repo, &["config", "merge.log", "bogus"]);
        (f4.env, f4.repo)
    },
    argv = &["pull", "--no-rebase", ".", "side"],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn pl08_cfg_merge_log_invalid_with_no_log__exit() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(&f4.repo, &["config", "merge.log", "bogus"]);
    let out = f4
        .env
        .run(&f4.repo, &["pull", "--no-rebase", "--no-log", ".", "side"]);
    assert_eq!(
        out.status.code(),
        Some(129),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl08_cfg_merge_log_read_failure__code() {
    let f4 = PlFixtureF4::new();
    let out = f4.env.run_with_env(
        &f4.repo,
        &["pull", "--no-rebase", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.log")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-001")
            .count(),
        1,
        "stderr:\n{stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn pl08_cfg_merge_log_read_failure__exit() {
    let f4 = PlFixtureF4::new();
    let out = f4.env.run_with_env(
        &f4.repo,
        &["pull", "--no-rebase", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.log")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl08_cfg_merge_log_read_failure__msg() {
    let f4 = PlFixtureF4::new();
    let out = f4.env.run_with_env(
        &f4.repo,
        &["pull", "--no-rebase", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.log")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: failed to read config 'merge.log': injected failpoint",
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl08_cfg_read_failpoint_control() {
    let f4 = PlFixtureF4::new();
    let out = f4.env.run_with_env(
        &f4.repo,
        &["pull", "--no-rebase", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "unused.key")],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = f4
        .env
        .ok(&f4.repo, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl08_cfg_merge_log_invalid_rebase_ok() {
    let f4 = PlFixtureF4::new();
    f4.env.ok(&f4.repo, &["config", "merge.log", "bogus"]);
    f4.env.ok(&f4.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f4.env.ok(&f4.repo, &["rev-parse", "HEAD~1"]), f4.side_tip);
}

// ---------------------------------------------------------------------------
// PL-09: `--verify-signatures` / `--no-verify-signatures` & `merge.verifySignatures`
// (Fixture F5)
// ---------------------------------------------------------------------------

struct PlFixtureF5 {
    env: PlEnv,
    repo: PathBuf,
    c0: String,
    c1: String,
    s1: String,
    s1x: String,
}

impl PlFixtureF5 {
    fn new() -> Self {
        let env = PlEnv::new();
        let repo = env.root.join("f5");
        fs::create_dir_all(&repo).expect("create f5 repo dir");
        env.ok(&repo, &["init"]);
        env.ok(&repo, &["config", "user.name", "PL Tester"]);
        env.ok(&repo, &["config", "user.email", "pl@example.test"]);
        env.ok(&repo, &["config", "vault.signing", "true"]);

        let c0 = env.commit(&repo, "c0.c", "c0\n", "c0");
        env.ok(&repo, &["branch", "side"]);
        env.ok(&repo, &["switch", "side"]);
        fs::write(repo.join("c1.c"), "c1\n").expect("write c1.c");
        env.ok(&repo, &["add", "c1.c"]);
        env.ok(
            &repo,
            &["commit", "-m", "c1", "--no-gpg-sign", "--no-verify"],
        );
        let c1 = env.ok(&repo, &["rev-parse", "HEAD"]);
        env.ok(&repo, &["tag", "t-up"]);

        env.ok(&repo, &["switch", "main"]);
        env.ok(&repo, &["branch", "signed"]);
        env.ok(&repo, &["switch", "signed"]);
        let s1 = env.commit(&repo, "s1.c", "s1\n", "s1");

        // Build `bad` pointing to `s1x`: identical to `s1` except one character
        // changed in the commit message so the PGP signature is invalid.
        let raw_out = env.run(&repo, &["cat-file", "-p", &s1]);
        assert!(
            raw_out.status.success(),
            "cat-file -p s1 failed: {}",
            String::from_utf8_lossy(&raw_out.stderr)
        );
        let raw_s1 = String::from_utf8(raw_out.stdout).expect("utf8 commit payload");
        let (header, body) = raw_s1
            .split_once("\n\n")
            .expect("commit payload has header/body separator");
        let mutated_body = if let Some(rest) = body.strip_prefix("s1") {
            format!("s1x{rest}")
        } else {
            format!("tampered-{body}")
        };
        let mutated = format!("{header}\n\n{mutated_body}");
        let bad_payload_path = env.root.join("_bad_commit.txt");
        fs::write(&bad_payload_path, mutated.as_bytes()).expect("write bad commit payload");
        let s1x = env.ok(
            &repo,
            &[
                "hash-object",
                "-t",
                "commit",
                "-w",
                "--literally",
                bad_payload_path.to_str().expect("utf8 path"),
            ],
        );
        env.ok(&repo, &["branch", "bad", &s1x]);

        env.ok(&repo, &["switch", "main"]);
        let _c2 = env.commit(&repo, "c2.c", "c2\n", "c2");
        Self {
            env,
            repo,
            c0,
            c1,
            s1,
            s1x,
        }
    }

    fn from_c0() -> Self {
        let f5 = Self::new();
        f5.env.ok(&f5.repo, &["reset", "--hard", &f5.c0]);
        f5
    }
}

#[test]
fn pl09_signed_tip_passes() {
    let f5 = PlFixtureF5::from_c0();
    f5.env.ok(
        &f5.repo,
        &["pull", "--ff-only", "--verify-signatures", ".", "signed"],
    );
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD"]), f5.s1);
}

#[test]
fn pl09_no_verify_overrides_flag() {
    let f5 = PlFixtureF5::from_c0();
    f5.env.ok(
        &f5.repo,
        &[
            "pull",
            "--verify-signatures",
            "--no-verify-signatures",
            ".",
            "side",
        ],
    );
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD"]), f5.c1);
}

#[test]
fn pl09_no_verify_overrides_config() {
    let f5 = PlFixtureF5::from_c0();
    f5.env
        .ok(&f5.repo, &["config", "merge.verifySignatures", "true"]);
    f5.env
        .ok(&f5.repo, &["pull", "--no-verify-signatures", ".", "side"]);
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD"]), f5.c1);
}

#[test]
fn pl09_rebase_warns() {
    let f5 = PlFixtureF5::new();
    let out = f5.env.run(
        &f5.repo,
        &["pull", "--rebase", "--verify-signatures", ".", "side"],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let count = stderr
        .lines()
        .filter(|l| *l == "warning: ignoring --verify-signatures for rebase")
        .count();
    assert_eq!(count, 1, "stderr:\n{stderr}");
}

#[test]
fn pl09_rebase_still_rebases() {
    let f5 = PlFixtureF5::new();
    f5.env.ok(
        &f5.repo,
        &["pull", "--rebase", "--verify-signatures", ".", "side"],
    );
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD~1"]), f5.c1);
}

#[test]
fn pl09_rebase_no_verify_no_warning() {
    let f5 = PlFixtureF5::new();
    let out = f5.env.run(
        &f5.repo,
        &["pull", "--rebase", "--no-verify-signatures", ".", "side"],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr
            .lines()
            .any(|l| l.contains("ignoring --verify-signatures")),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl09_rebase_config_no_warning() {
    let f5 = PlFixtureF5::new();
    f5.env
        .ok(&f5.repo, &["config", "merge.verifySignatures", "true"]);
    let out = f5.env.run(&f5.repo, &["pull", "--rebase", ".", "side"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr
            .lines()
            .any(|l| l.contains("ignoring --verify-signatures")),
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl09_rebase_ff_signed_no_warning() {
    let f5 = PlFixtureF5::from_c0();
    let out = f5.env.run(
        &f5.repo,
        &["pull", "--rebase", "--verify-signatures", ".", "signed"],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !stderr
            .lines()
            .any(|l| l.contains("ignoring --verify-signatures")),
        "stderr:\n{stderr}"
    );
}

pull_refusal_gates!(
    m,
    names = [
        pl09_unsigned_flag__msg,
        pl09_unsigned_flag__code,
        pl09_unsigned_flag__exit,
        pl09_unsigned_flag__stdout,
        pl09_unsigned_flag__state,
        pl09_unsigned_flag__json,
        pl09_unsigned_flag__machine_lines,
        pl09_unsigned_flag__machine_json
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        let msg = format!("commit {} does not have a GPG signature", f5.c1);
        (f5.env, f5.repo, msg)
    },
    argv = &["pull", "--ff-only", "--verify-signatures", ".", "side"]
);

pull_refusal_gates!(
    m,
    names = [
        pl09_unsigned_config__msg,
        pl09_unsigned_config__code,
        pl09_unsigned_config__exit,
        pl09_unsigned_config__stdout,
        pl09_unsigned_config__state,
        pl09_unsigned_config__json,
        pl09_unsigned_config__machine_lines,
        pl09_unsigned_config__machine_json
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        f5.env
            .ok(&f5.repo, &["config", "merge.verifySignatures", "true"]);
        let msg = format!("commit {} does not have a GPG signature", f5.c1);
        (f5.env, f5.repo, msg)
    },
    argv = &["pull", "--ff-only", ".", "side"]
);

pull_refusal_gates!(
    m,
    names = [
        pl09_bad_signature__msg,
        pl09_bad_signature__code,
        pl09_bad_signature__exit,
        pl09_bad_signature__stdout,
        pl09_bad_signature__state,
        pl09_bad_signature__json,
        pl09_bad_signature__machine_lines,
        pl09_bad_signature__machine_json
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        let msg = format!("commit {} has a bad GPG signature", f5.s1x);
        (f5.env, f5.repo, msg)
    },
    argv = &["pull", "--ff-only", "--verify-signatures", ".", "bad"]
);

pull_refusal_gates!(
    m,
    names = [
        pl09_rebase_ff_unsigned__msg,
        pl09_rebase_ff_unsigned__code,
        pl09_rebase_ff_unsigned__exit,
        pl09_rebase_ff_unsigned__stdout,
        pl09_rebase_ff_unsigned__state,
        pl09_rebase_ff_unsigned__json,
        pl09_rebase_ff_unsigned__machine_lines,
        pl09_rebase_ff_unsigned__machine_json
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        let msg = format!("commit {} does not have a GPG signature", f5.c1);
        (f5.env, f5.repo, msg)
    },
    argv = &["pull", "--rebase", "--verify-signatures", ".", "side"]
);

pull_refusal_gates!(
    m,
    names = [
        pl09_rebase_ff_config_unsigned__msg,
        pl09_rebase_ff_config_unsigned__code,
        pl09_rebase_ff_config_unsigned__exit,
        pl09_rebase_ff_config_unsigned__stdout,
        pl09_rebase_ff_config_unsigned__state,
        pl09_rebase_ff_config_unsigned__json,
        pl09_rebase_ff_config_unsigned__machine_lines,
        pl09_rebase_ff_config_unsigned__machine_json
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        f5.env
            .ok(&f5.repo, &["config", "merge.verifySignatures", "true"]);
        let msg = format!("commit {} does not have a GPG signature", f5.c1);
        (f5.env, f5.repo, msg)
    },
    argv = &["pull", "--rebase", ".", "side"]
);

#[test]
#[allow(non_snake_case)]
fn pl09_cfg_verify_invalid__msg() {
    let f5 = PlFixtureF5::from_c0();
    f5.env
        .ok(&f5.repo, &["config", "merge.verifySignatures", "bogus"]);
    let out = f5.env.run(&f5.repo, &["pull", ".", "side"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "error: bad config value 'bogus' for 'merge.verifySignatures' (expected a Git boolean)",
        "stderr:\n{stderr}"
    );
}

pull_refusal_gates!(
    r,
    names = [
        pl09_cfg_verify_invalid__code,
        pl09_cfg_verify_invalid__exit,
        pl09_cfg_verify_invalid__stdout,
        pl09_cfg_verify_invalid__state
    ],
    setup = || {
        let f5 = PlFixtureF5::from_c0();
        f5.env
            .ok(&f5.repo, &["config", "merge.verifySignatures", "bogus"]);
        (f5.env, f5.repo)
    },
    argv = &["pull", ".", "side"],
    code = "LBR-CLI-002",
    exit = 129
);

#[test]
#[allow(non_snake_case)]
fn pl09_cfg_verify_invalid_with_override__exit() {
    let f5 = PlFixtureF5::from_c0();
    f5.env
        .ok(&f5.repo, &["config", "merge.verifySignatures", "bogus"]);
    let out = f5
        .env
        .run(&f5.repo, &["pull", "--no-verify-signatures", ".", "side"]);
    assert_eq!(
        out.status.code(),
        Some(129),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl09_cfg_verify_read_failure__code() {
    let f5 = PlFixtureF5::from_c0();
    let out = f5.env.run_with_env(
        &f5.repo,
        &["pull", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.verifySignatures")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr
            .lines()
            .filter(|l| *l == "Error-Code: LBR-IO-001")
            .count(),
        1,
        "stderr:\n{stderr}"
    );
}

#[test]
#[allow(non_snake_case)]
fn pl09_cfg_verify_read_failure__exit() {
    let f5 = PlFixtureF5::from_c0();
    let out = f5.env.run_with_env(
        &f5.repo,
        &["pull", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.verifySignatures")],
    );
    assert_eq!(
        out.status.code(),
        Some(128),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl09_cfg_verify_read_failure__msg() {
    let f5 = PlFixtureF5::from_c0();
    let out = f5.env.run_with_env(
        &f5.repo,
        &["pull", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "merge.verifySignatures")],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.lines().next().unwrap_or(""),
        "fatal: failed to read config 'merge.verifySignatures': injected failpoint",
        "stderr:\n{stderr}"
    );
}

#[test]
fn pl09_cfg_read_failpoint_control() {
    let f5 = PlFixtureF5::from_c0();
    let out = f5.env.run_with_env(
        &f5.repo,
        &["pull", ".", "side"],
        &[("LIBRA_TEST_PULL_FAIL_CONFIG_READ", "unused.key")],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD"]), f5.c1);
}

#[test]
fn pl09_cfg_verify_invalid_rebase_ok() {
    let f5 = PlFixtureF5::new();
    f5.env
        .ok(&f5.repo, &["config", "merge.verifySignatures", "bogus"]);
    f5.env.ok(&f5.repo, &["pull", "--rebase", ".", "side"]);
    assert_eq!(f5.env.ok(&f5.repo, &["rev-parse", "HEAD~1"]), f5.c1);
}

// ---------------------------------------------------------------------------
// PL-10: Anonymous repository without refspec pulls remote `HEAD`
// ---------------------------------------------------------------------------

fn pl10_setup_downstream_on_feat_m1() -> PlFixtureF2 {
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.d, &["branch", "feat", &f2.m1]);
    f2.env.ok(&f2.d, &["switch", "feat"]);
    f2
}

fn pl10_remote_tracking_lines(env: &PlEnv, repo: &Path) -> Vec<String> {
    let out = env.run(repo, &["show-ref"]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut lines: Vec<String> = stdout
        .lines()
        .filter(|line| {
            line.split_whitespace()
                .nth(1)
                .is_some_and(|refname| refname.starts_with("refs/remotes/"))
        })
        .map(str::to_string)
        .collect();
    // `show-ref` enumerates configured remotes only; also probe anonymous
    // `refs/remotes/up/*` refs directly so the guard observes both configured
    // and unconfigured remote-tracking writes.
    for anon_ref in [
        "refs/remotes/up/HEAD",
        "refs/remotes/up/main",
        "refs/remotes/up/feat",
    ] {
        let probe = env.run(repo, &["rev-parse", "--verify", anon_ref]);
        if probe.status.success() {
            let oid = String::from_utf8_lossy(&probe.stdout).trim().to_string();
            let entry = format!("{oid} {anon_ref}");
            if !lines.contains(&entry) {
                lines.push(entry);
            }
        }
    }
    lines.sort();
    lines
}

#[test]
fn pl10_default_ref_is_remote_head() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.m2);
}

#[test]
fn pl10_detached_remote_head_oid() {
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.up, &["switch", "--detach", "main"]);
    let detached_x = f2.env.commit(&f2.up, "x.txt", "x\n", "detached X");
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), detached_x);
}

#[test]
fn pl10_no_tracking_ref_written() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    let before = pl10_remote_tracking_lines(&f2.env, &f2.d);
    assert!(
        !before.is_empty(),
        "F2 downstream must already have refs/remotes/origin/*"
    );
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up"]);
    let after = pl10_remote_tracking_lines(&f2.env, &f2.d);
    assert_eq!(after, before);
}

#[test]
fn pl10_tracking_guard_detects_write() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    let before = pl10_remote_tracking_lines(&f2.env, &f2.d);
    assert!(
        !before
            .iter()
            .any(|line| line.ends_with(" refs/remotes/up/feat")),
        "unexpected pre-existing refs/remotes/up/feat: {before:?}"
    );
    f2.env.ok(
        &f2.d,
        &["fetch", "../up", "refs/heads/feat:refs/remotes/up/feat"],
    );
    let after = pl10_remote_tracking_lines(&f2.env, &f2.d);
    assert_ne!(after, before);
}

#[test]
fn pl10_json_upstream_head() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    let out = f2.env.run(&f2.d, &["--json", "pull", "--ff-only", "../up"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse pull --json stdout");
    assert_eq!(parsed["data"]["upstream"], "../up/HEAD");
}

#[test]
fn pl10_rebase_onto_remote_head() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    let _local = f2.env.commit(&f2.d, "local_f.txt", "lf\n", "local feat");
    f2.env.ok(&f2.d, &["pull", "--rebase", "../up"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD~1"]), f2.m2);
}

#[test]
fn pl10_configured_remote_unchanged() {
    let f2 = pl10_setup_downstream_on_feat_m1();
    f2.env
        .ok(&f2.d, &["branch", "--set-upstream-to=origin/feat", "feat"]);
    f2.env.ok(&f2.d, &["pull", "--ff-only", "origin"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.f1);
}

pull_refusal_gates!(
    r,
    names = [
        pl10_empty_remote__code,
        pl10_empty_remote__exit,
        pl10_empty_remote__stdout,
        pl10_empty_remote__state
    ],
    setup = || {
        let f2 = PlFixtureF2::new();
        let empty = f2.env.root.join("empty");
        f2.env.init_repo(&empty);
        (f2.env, f2.d)
    },
    argv = &["pull", "../empty"],
    code = "LBR-CLI-003",
    exit = 129
);

#[test]
fn pl10_fetch_head_refspec_writes_fetch_head_without_tracking_refs() {
    let f2 = PlFixtureF2::new();
    let before = pl10_remote_tracking_lines(&f2.env, &f2.d);
    let out = f2.env.run(&f2.d, &["fetch", "../up", "HEAD"]);
    assert!(
        out.status.success(),
        "fetch ../up HEAD must succeed after CFP-24; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("-> FETCH_HEAD"),
        "expected FETCH_HEAD report line; stderr:\n{stderr}"
    );
    assert_eq!(
        pl10_remote_tracking_lines(&f2.env, &f2.d),
        before,
        "fetch ../up HEAD must not write tracking refs"
    );
}

// ---------------------------------------------------------------------------
// PL-11: Detached HEAD pull
// ---------------------------------------------------------------------------

const PL11_DETACHED_MERGE_BLOCK: &str = concat!(
    "You are not currently on a branch.\n",
    "Please specify which branch you want to merge with.\n",
    "See git-pull(1) for details.\n\n",
    "    libra pull <remote> <branch>"
);

const PL11_DETACHED_REBASE_BLOCK: &str = concat!(
    "You are not currently on a branch.\n",
    "Please specify which branch you want to rebase against.\n",
    "See git-pull(1) for details.\n\n",
    "    libra pull <remote> <branch>"
);

fn pl11_setup_detached() -> PlFixtureF2 {
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.d, &["switch", "--detach", &f2.m1]);
    f2
}

fn pl11_setup_detached_unfetched_origin() -> (PlEnv, PathBuf) {
    let env = PlEnv::new();
    let up = env.root.join("up");
    env.init_repo(&up);
    let m1 = env.commit(&up, "m1.txt", "m1\n", "m1");
    env.ok(&up, &["branch", "feat"]);
    env.ok(&up, &["switch", "feat"]);
    let _f1 = env.commit(&up, "f1.txt", "f1\n", "f1");
    env.ok(&up, &["switch", "main"]);
    let _m2 = env.commit(&up, "m2.txt", "m2\n", "m2");

    let d = env.root.join("d");
    env.init_repo(&d);
    env.ok(&d, &["pull", "--no-rebase", "../up", "main"]);
    env.ok(&d, &["remote", "add", "origin", "../up"]);
    env.ok(&d, &["switch", "--detach", &m1]);
    (env, d)
}

#[test]
fn pl11_detached_ff_only_target() {
    let f2 = pl11_setup_detached();
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up", "feat"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.f1);
}

#[test]
fn pl11_detached_stays_detached() {
    let f2 = pl11_setup_detached();
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up", "feat"]);
    let sym = f2.env.run(&f2.d, &["symbolic-ref", "HEAD"]);
    assert!(
        !sym.status.success(),
        "HEAD must stay detached, symbolic-ref stdout: {}",
        String::from_utf8_lossy(&sym.stdout)
    );
}

#[test]
fn pl11_detached_remote_head() {
    let f2 = pl11_setup_detached();
    f2.env.ok(&f2.d, &["pull", "--ff-only", "../up"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.m2);
}

#[test]
fn pl11_detached_no_ff_merges() {
    let f2 = pl11_setup_detached();
    f2.env.ok(&f2.d, &["pull", "--no-ff", "../up", "feat"]);
    let line = f2
        .env
        .ok(&f2.d, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    assert_eq!(line.split_whitespace().count(), 3, "line={line}");
}

#[test]
fn pl11_detached_json_branch_null() {
    let f2 = pl11_setup_detached();
    let out = f2
        .env
        .run(&f2.d, &["--json", "pull", "--ff-only", "../up", "feat"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse pull --json stdout");
    assert!(
        parsed["data"]["branch"].is_null(),
        "expected data.branch == null, got: {parsed}"
    );
}

#[test]
fn pl11_detached_ff_only_beats_rebase() {
    let f2 = pl11_setup_detached();
    f2.env
        .ok(&f2.d, &["pull", "--ff-only", "--rebase", "../up", "feat"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.f1);
}

#[test]
fn pl11_branch_json_branch_name() {
    let f2 = PlFixtureF2::new();
    let out = f2.env.run(&f2.d, &["--json", "pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse pull --json stdout");
    assert_eq!(parsed["data"]["branch"], "main");
}

pull_refusal_gates!(
    a,
    names = [
        pl11_bare__msg,
        pl11_bare__code,
        pl11_bare__exit,
        pl11_bare__stdout,
        pl11_bare__state,
        pl11_bare__state_sentinel,
        pl11_bare__json,
        pl11_bare__machine_lines,
        pl11_bare__machine_json
    ],
    setup = || {
        let f2 = pl11_setup_detached();
        (f2.env, f2.d)
    },
    setup_sentinel = || {
        let f2 = pl11_setup_detached();
        fs::write(f2.d.join("pl-sentinel.txt"), "sentinel\n").expect("write sentinel");
        (f2.env, f2.d)
    },
    sentinel_ref = None,
    argv = &["pull"],
    msg = PL11_DETACHED_MERGE_BLOCK
);

pull_refusal_gates!(
    a,
    names = [
        pl11_bare_rebase__msg,
        pl11_bare_rebase__code,
        pl11_bare_rebase__exit,
        pl11_bare_rebase__stdout,
        pl11_bare_rebase__state,
        pl11_bare_rebase__state_sentinel,
        pl11_bare_rebase__json,
        pl11_bare_rebase__machine_lines,
        pl11_bare_rebase__machine_json
    ],
    setup = || {
        let f2 = pl11_setup_detached();
        (f2.env, f2.d)
    },
    setup_sentinel = || {
        let f2 = pl11_setup_detached();
        fs::write(f2.d.join("pl-sentinel.txt"), "sentinel\n").expect("write sentinel");
        (f2.env, f2.d)
    },
    sentinel_ref = None,
    argv = &["pull", "--rebase"],
    msg = PL11_DETACHED_REBASE_BLOCK
);

pull_refusal_gates!(
    a,
    names = [
        pl11_configured_remote__msg,
        pl11_configured_remote__code,
        pl11_configured_remote__exit,
        pl11_configured_remote__stdout,
        pl11_configured_remote__state,
        pl11_configured_remote__state_sentinel,
        pl11_configured_remote__json,
        pl11_configured_remote__machine_lines,
        pl11_configured_remote__machine_json
    ],
    setup = pl11_setup_detached_unfetched_origin,
    setup_sentinel = || {
        let f2 = pl11_setup_detached();
        (f2.env, f2.d)
    },
    sentinel_ref = Some("refs/remotes/origin/main"),
    argv = &["pull", "origin"],
    msg = PL11_DETACHED_MERGE_BLOCK
);

#[test]
fn pl11_detached_rebase_target_succeeds() {
    let f2 = pl11_setup_detached();
    let local = f2
        .env
        .commit(&f2.d, "detached_local.txt", "d\n", "detached local");
    let out = f2.env.run(&f2.d, &["pull", "--rebase", "../up", "feat"]);
    assert!(
        out.status.success(),
        "detached pull --rebase with explicit target must succeed (DEFER-PL-06); stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD~1"]), f2.f1);
    assert_ne!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), local);
    assert!(
        f2.env.ok(&f2.d, &["branch", "--show-current"]).is_empty(),
        "detached rebase must keep HEAD detached"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Successfully rebased and updated detached HEAD."),
        "detached rebase completion message must match Git:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// PL-12: Suppress restore report on fast-forward merge / pull
// ---------------------------------------------------------------------------

#[test]
fn pl12_ff_pull_has_no_restore_report() {
    let (f2, _m3) = pl06_setup_f2_ff();
    let out = f2.env.run(&f2.d, &["pull"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.lines().any(is_restore_report_line),
        "fast-forward pull stdout must not include restore report:\n{stdout}"
    );
}

#[test]
fn pl12_initial_pull_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3.env.run(&f3.child, &["pull", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "initial pull stdout must be empty, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl12_initial_rebase_pull_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3.env.run(&f3.child, &["pull", "--rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "initial rebase pull stdout must be empty, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl12_q_then_v_initial_pull_stdout_empty() {
    let f3 = PlFixtureF3::new();
    let out = f3
        .env
        .run(&f3.child, &["pull", "-q", "-v", "--no-rebase", "../parent"]);
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "initial pull -q -v stdout must be empty, got:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

// ---------------------------------------------------------------------------
// PL-13: `interactive` / `i` rebase mode in `pull`
// ---------------------------------------------------------------------------

fn pl13_write_editor_script(env: &PlEnv, name: &str, body: &str) -> String {
    let dir = env.root.join("_editors");
    fs::create_dir_all(&dir).expect("create editor dir outside repo");
    let path = dir.join(name);
    fs::write(&path, body).expect("write editor script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("chmod +x editor script");
    }
    path.to_str().expect("utf8 editor path").to_string()
}

fn pl13_accepting_editor(env: &PlEnv) -> String {
    #[cfg(windows)]
    {
        pl13_write_editor_script(env, "accepting_editor.cmd", "@exit /b 0\r\n")
    }
    #[cfg(not(windows))]
    {
        let _ = env;
        "true".to_string()
    }
}

fn pl13_fail_editor(env: &PlEnv) -> (String, PathBuf) {
    #[cfg(not(windows))]
    let editor = pl13_write_editor_script(
        env,
        "fail_editor.sh",
        "#!/bin/sh\nprintf 'I was here\\n' > \"$PL_MARKER\"\nexit 1\n",
    );
    #[cfg(windows)]
    let editor = pl13_write_editor_script(
        env,
        "fail_editor.cmd",
        concat!(
            "@echo off\r\n",
            "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" ",
            "-NoProfile -NonInteractive -Command ",
            "\"[IO.File]::WriteAllText($env:PL_MARKER, 'I was here' + [char]10)\"\r\n",
            "exit /b 1\r\n",
        ),
    );
    let marker = env.root.join("_pl13_marker.txt");
    (editor, marker)
}

fn pl13_drop_editor(env: &PlEnv) -> String {
    #[cfg(not(windows))]
    {
        pl13_write_editor_script(
            env,
            "drop_editor.sh",
            "#!/bin/sh\nsed -i 's/^pick /drop /' \"$1\"\nexit 0\n",
        )
    }
    #[cfg(windows)]
    {
        pl13_write_editor_script(
            env,
            "drop_editor.cmd",
            concat!(
                "@echo off\r\n",
                "set \"LIBRA_EDITOR_FILE=%~1\"\r\n",
                "\"%SystemRoot%\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" ",
                "-NoProfile -NonInteractive -Command ",
                "\"$p=$env:LIBRA_EDITOR_FILE; $t=[IO.File]::ReadAllText($p); ",
                "$lines=$t -split '\\r?\\n'; $out=[string[]]@(); ",
                "foreach($line in $lines){if($line.StartsWith('pick ')){",
                "$out+='drop '+$line.Substring(5)}else{$out+=$line}}; ",
                "[IO.File]::WriteAllText($p, ($out -join ([string][char]10)))\"\r\n",
                "exit /b 0\r\n",
            ),
        )
    }
}

fn pl13_noisy_editor(env: &PlEnv) -> String {
    #[cfg(not(windows))]
    {
        pl13_write_editor_script(
            env,
            "noisy_editor.sh",
            "#!/bin/sh\nprintf 'EDOUT\\n'\nprintf 'EDERR\\n' >&2\nexit 0\n",
        )
    }
    #[cfg(windows)]
    {
        pl13_write_editor_script(
            env,
            "noisy_editor.cmd",
            "@echo off\r\necho EDOUT\r\n>&2 echo EDERR\r\nexit /b 0\r\n",
        )
    }
}

fn pl13_noisy_fail_editor(env: &PlEnv) -> String {
    #[cfg(not(windows))]
    {
        pl13_write_editor_script(
            env,
            "noisy_fail_editor.sh",
            "#!/bin/sh\nprintf 'EDOUT\\n'\nprintf 'EDERR\\n' >&2\nexit 1\n",
        )
    }
    #[cfg(windows)]
    {
        pl13_write_editor_script(
            env,
            "noisy_fail_editor.cmd",
            "@echo off\r\necho EDOUT\r\n>&2 echo EDERR\r\nexit /b 1\r\n",
        )
    }
}

#[test]
fn pl13_accepting_editor_rebases() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD~1"]), f1.c1);
}

#[test]
fn pl13_todo_edit_drops_commit() {
    let f1 = PlFixtureF1::new();
    let drop_editor = pl13_drop_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &drop_editor)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), f1.c1);
}

#[test]
fn pl13_json_single_envelope() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout must parse as a single JSON object ({e}):\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert!(parsed.is_object(), "expected JSON object, got: {parsed}");
}

#[test]
fn pl13_json_status_completed() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse --json stdout");
    assert_eq!(parsed["data"]["rebase"]["status"], "completed");
}

#[test]
fn pl13_quiet_stdout_empty() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "-q", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stdout.is_empty(),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
fn pl13_quiet_stderr_empty() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "-q", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl13_json_stderr_empty() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl13_machine_one_line() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--machine", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().count(), 1, "stdout:\n{stdout}");
}

#[test]
fn pl13_machine_is_json() {
    let f1 = PlFixtureF1::new();
    let accepting = pl13_accepting_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--machine", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &accepting)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().next().unwrap_or("");
    let parsed: serde_json::Value =
        serde_json::from_str(line).expect("parse --machine stdout line");
    assert!(parsed.is_object(), "expected JSON object, got: {parsed}");
}

#[test]
fn pl13_noisy_editor_json_one_object() {
    let f1 = PlFixtureF1::new();
    let noisy = pl13_noisy_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &noisy)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "noisy editor must not corrupt --json stdout ({e}):\n{}",
            String::from_utf8_lossy(&out.stdout)
        )
    });
    assert!(parsed.is_object(), "expected JSON object, got: {parsed}");
}

#[test]
fn pl13_noisy_editor_json_stdout_clean() {
    let f1 = PlFixtureF1::new();
    let noisy = pl13_noisy_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &noisy)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.lines().any(|l| l == "EDOUT"),
        "noisy editor stdout leaked into --json stdout:\n{stdout}"
    );
}

#[test]
fn pl13_noisy_editor_json_stderr_empty() {
    let f1 = PlFixtureF1::new();
    let noisy = pl13_noisy_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &noisy)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.stderr.is_empty(),
        "noisy editor stderr leaked into --json stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn pl13_noisy_editor_human_inherits() {
    let f1 = PlFixtureF1::new();
    let noisy = pl13_noisy_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &noisy)],
    );
    assert!(
        out.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|l| l == "EDOUT"),
        "human mode must inherit editor stdout, got:\n{stdout}"
    );
}

macro_rules! pl13_fail_editor_gates {
    (
        names = [$code_fn:ident, $exit_fn:ident, $stdout_fn:ident, $state_fn:ident, $editor_ran_fn:ident],
        setup = $setup:expr,
        argv = $argv:expr
    ) => {
        #[test]
        #[allow(non_snake_case)]
        fn $code_fn() {
            let (env, repo) = ($setup)();
            let (editor, marker) = pl13_fail_editor(&env);
            let marker_str = marker.to_str().expect("utf8 marker");
            let out = env.run_with_env(
                &repo,
                $argv,
                &[("EDITOR", &editor), ("PL_MARKER", marker_str)],
            );
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert_eq!(
                stderr
                    .lines()
                    .filter(|l| *l == "Error-Code: LBR-REPO-003")
                    .count(),
                1,
                "stderr:\n{stderr}"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $exit_fn() {
            let (env, repo) = ($setup)();
            let (editor, marker) = pl13_fail_editor(&env);
            let marker_str = marker.to_str().expect("utf8 marker");
            let out = env.run_with_env(
                &repo,
                $argv,
                &[("EDITOR", &editor), ("PL_MARKER", marker_str)],
            );
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $stdout_fn() {
            let (env, repo) = ($setup)();
            let (editor, marker) = pl13_fail_editor(&env);
            let marker_str = marker.to_str().expect("utf8 marker");
            let out = env.run_with_env(
                &repo,
                $argv,
                &[("EDITOR", &editor), ("PL_MARKER", marker_str)],
            );
            assert!(
                out.stdout.is_empty(),
                "stdout:\n{}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $state_fn() {
            let (env, repo) = ($setup)();
            let (editor, marker) = pl13_fail_editor(&env);
            let marker_str = marker.to_str().expect("utf8 marker");
            let before = pl_state_snapshot(&env, &repo, true, None);
            let _out = env.run_with_env(
                &repo,
                $argv,
                &[("EDITOR", &editor), ("PL_MARKER", marker_str)],
            );
            let after = pl_state_snapshot(&env, &repo, true, None);
            assert_eq!(
                after, before,
                "failed interactive sequence editor must leave repo state unchanged"
            );
        }

        #[test]
        #[allow(non_snake_case)]
        fn $editor_ran_fn() {
            let (env, repo) = ($setup)();
            let (editor, marker) = pl13_fail_editor(&env);
            let marker_str = marker.to_str().expect("utf8 marker");
            let _out = env.run_with_env(
                &repo,
                $argv,
                &[("EDITOR", &editor), ("PL_MARKER", marker_str)],
            );
            assert_eq!(
                fs::read_to_string(&marker).expect("editor marker file should exist"),
                "I was here\n"
            );
        }
    };
}

pl13_fail_editor_gates!(
    names = [
        pl13_cli_interactive__code,
        pl13_cli_interactive__exit,
        pl13_cli_interactive__stdout,
        pl13_cli_interactive__state,
        pl13_cli_interactive__editor_ran
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    argv = &["pull", "--rebase=interactive", ".", "side"]
);

pl13_fail_editor_gates!(
    names = [
        pl13_cli_i__code,
        pl13_cli_i__exit,
        pl13_cli_i__stdout,
        pl13_cli_i__state,
        pl13_cli_i__editor_ran
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    argv = &["pull", "--rebase=i", ".", "side"]
);

pl13_fail_editor_gates!(
    names = [
        pl13_cfg_interactive__code,
        pl13_cfg_interactive__exit,
        pl13_cfg_interactive__stdout,
        pl13_cfg_interactive__state,
        pl13_cfg_interactive__editor_ran
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        f1.env
            .ok(&f1.repo, &["config", "pull.rebase", "interactive"]);
        (f1.env, f1.repo)
    },
    argv = &["pull", ".", "side"]
);

pl13_fail_editor_gates!(
    names = [
        pl13_branch_cfg_i__code,
        pl13_branch_cfg_i__exit,
        pl13_branch_cfg_i__stdout,
        pl13_branch_cfg_i__state,
        pl13_branch_cfg_i__editor_ran
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        f1.env.ok(&f1.repo, &["config", "branch.main.rebase", "i"]);
        (f1.env, f1.repo)
    },
    argv = &["pull", ".", "side"]
);

pl13_fail_editor_gates!(
    names = [
        pl13_short_ri__code,
        pl13_short_ri__exit,
        pl13_short_ri__stdout,
        pl13_short_ri__state,
        pl13_short_ri__editor_ran
    ],
    setup = || {
        let f1 = PlFixtureF1::new();
        (f1.env, f1.repo)
    },
    argv = &["pull", "-ri", ".", "side"]
);

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__exit() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    assert_eq!(out.status.code(), Some(128));
}

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__json_stdout() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    assert!(
        out.stdout.is_empty(),
        "stdout:\n{}",
        String::from_utf8_lossy(&out.stdout)
    );
}

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__json_one_object() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    let parsed: serde_json::Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "stderr must parse as a single JSON object ({e}):\n{}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    assert!(parsed.is_object(), "expected JSON object, got: {parsed}");
}

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__json_code() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--json", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stderr).expect("parse --json stderr");
    assert_eq!(parsed["error_code"], "LBR-REPO-003");
}

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__machine_lines() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--machine", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stderr.lines().count(), 1, "stderr:\n{stderr}");
}

#[test]
#[allow(non_snake_case)]
fn pl13_noisy_fail_editor__machine_json() {
    let f1 = PlFixtureF1::new();
    let editor = pl13_noisy_fail_editor(&f1.env);
    let out = f1.env.run_with_env(
        &f1.repo,
        &["--machine", "pull", "--rebase=interactive", ".", "side"],
        &[("EDITOR", &editor)],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let line = stderr.lines().next().unwrap_or("");
    let parsed: serde_json::Value =
        serde_json::from_str(line).expect("parse --machine stderr line");
    assert!(parsed.is_object(), "expected JSON object, got: {parsed}");
}

/// MP2-10 (#1002): `advice.diverging=false` suppresses the diverging-branches
/// guidance block on `pull --ff-only` and `pull.ff=only` refusals while keeping
/// `fatal: Not possible to fast-forward, aborting.` and exit code 128.
#[test]
fn pull_ff_only_advice_diverging_suppression() {
    let f1 = PlFixtureF1::new();
    let head_before = f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]);

    // Default (unset): both fatal line and diverging advice block appear.
    for args in [
        &["pull", "--ff-only", ".", "side"][..],
        &["-c", "pull.ff=only", "pull", ".", "side"][..],
        &[
            "-c",
            "advice.diverging=true",
            "pull",
            "--ff-only",
            ".",
            "side",
        ][..],
    ] {
        let out = f1.env.run(&f1.repo, args);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            stderr.contains("Diverging branches can't be fast-forwarded"),
            "args={args:?}: {stderr}"
        );
        assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), head_before);
    }

    // `-c advice.diverging=false`: keeps fatal line, omits diverging advice block.
    for args in [
        &[
            "-c",
            "advice.diverging=false",
            "pull",
            "--ff-only",
            ".",
            "side",
        ][..],
        &[
            "-c",
            "advice.diverging=false",
            "-c",
            "pull.ff=only",
            "pull",
            ".",
            "side",
        ][..],
    ] {
        let out = f1.env.run(&f1.repo, args);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Diverging branches can't be fast-forwarded"),
            "advice.diverging=false must omit diverging block for {args:?}: {stderr}"
        );
        assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), head_before);
    }

    // Persistent repo config `advice.diverging=false` + `pull.ff=only`.
    f1.env
        .ok(&f1.repo, &["config", "advice.diverging", "false"]);
    f1.env.ok(&f1.repo, &["config", "pull.ff", "only"]);
    for args in [
        &["pull", "--ff-only", ".", "side"][..],
        &["pull", ".", "side"][..],
    ] {
        let out = f1.env.run(&f1.repo, args);
        assert_eq!(out.status.code(), Some(128), "args={args:?}: {out:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "args={args:?}: {stderr}"
        );
        assert!(
            !stderr.contains("Diverging branches can't be fast-forwarded"),
            "repo advice.diverging=false must omit diverging block for {args:?}: {stderr}"
        );
        assert_eq!(f1.env.ok(&f1.repo, &["rev-parse", "HEAD"]), head_before);
    }
}

/// MP2-12 (#1004 / t5573): `pull --verify-signatures` distinguishes untrusted
/// valid GPG signatures (`has an untrusted GPG signature, allegedly by`) from
/// cryptographically bad signatures (`has a bad GPG signature`), unsigned tips,
/// and trusted good signatures, honoring `gpg.minTrustLevel`.
#[cfg(unix)]
#[test]
fn pull_verify_signatures_distinguishes_untrusted_from_bad() {
    use std::os::unix::fs::PermissionsExt;

    let env = PlEnv::new();
    let repo = env.root.join("mp212-pull");
    fs::create_dir_all(&repo).expect("create repo dir");
    env.ok(&repo, &["init"]);
    env.ok(&repo, &["config", "user.name", "PL Tester"]);
    env.ok(&repo, &["config", "user.email", "pl@example.test"]);

    // Deterministic fake `gpg.program` that signs commits and emits explicit
    // GNUPG status-fd lines controlled by `FAKE_GPG_MODE` so we test all trust
    // levels (TRUST_ULTIMATE, TRUST_MARGINAL, TRUST_UNDEFINED, TRUST_NEVER)
    // and BADSIG quickly and hermetically.
    let fake_gpg = env.root.join("fake-gpg.sh");
    fs::write(
        &fake_gpg,
        r#"#!/bin/sh
case "$*" in
  *--verify*)
    mode="${FAKE_GPG_MODE:-ultimate}"
    case "$mode" in
      ultimate)
        echo "[GNUPG:] GOODSIG 1111222233334444 Trusted Ultimate <u@example.test>"
        echo "[GNUPG:] TRUST_ULTIMATE 0 pgp"
        exit 0
        ;;
      marginal)
        echo "[GNUPG:] GOODSIG 1111222233334444 Marginal Signer <m@example.test>"
        echo "[GNUPG:] TRUST_MARGINAL 0 pgp"
        exit 0
        ;;
      undefined)
        echo "[GNUPG:] GOODSIG 1111222233334444 Untrusted Signer <e@example.test>"
        echo "[GNUPG:] TRUST_UNDEFINED 0 pgp"
        exit 0
        ;;
      never)
        echo "[GNUPG:] GOODSIG 1111222233334444 Never Signer <n@example.test>"
        echo "[GNUPG:] TRUST_NEVER 0 pgp"
        exit 0
        ;;
      bad)
        echo "[GNUPG:] BADSIG 1111222233334444 Bad Signer <b@example.test>"
        exit 1
        ;;
    esac
    ;;
  *)
    echo "[GNUPG:] SIG_CREATED D 1 8 00 1700000000 1111222233334444" >&2
    printf -- "-----BEGIN PGP SIGNATURE-----\nfake-sig\n-----END PGP SIGNATURE-----\n"
    exit 0
    ;;
esac
"#,
    )
    .expect("write fake-gpg.sh");
    fs::set_permissions(&fake_gpg, fs::Permissions::from_mode(0o755)).expect("chmod fake-gpg");
    env.ok(
        &repo,
        &[
            "config",
            "gpg.program",
            fake_gpg.to_str().expect("utf8 path"),
        ],
    );

    let c0 = env.commit(&repo, "base.txt", "base\n", "base");
    env.ok(&repo, &["branch", "unsigned"]);
    env.ok(&repo, &["switch", "unsigned"]);
    env.commit(&repo, "unsigned.txt", "u\n", "unsigned");

    env.ok(&repo, &["switch", "main"]);
    env.ok(&repo, &["branch", "signed"]);
    env.ok(&repo, &["switch", "signed"]);
    fs::write(repo.join("signed.txt"), "s\n").expect("write signed.txt");
    env.ok(&repo, &["add", "signed.txt"]);
    env.ok(&repo, &["commit", "-S", "-m", "signed", "--no-verify"]);
    let s1 = env.ok(&repo, &["rev-parse", "HEAD"]);

    env.ok(&repo, &["switch", "main"]);
    assert_eq!(env.ok(&repo, &["rev-parse", "HEAD"]), c0);

    let run_with_mode = |args: &[&str], mode: &str| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_libra"));
        cmd.args(args)
            .current_dir(&repo)
            .env("HOME", &env.home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &env.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &env.system_db)
            .env("LIBRA_ERROR_JSON", "1")
            .env("FAKE_GPG_MODE", mode);
        cmd.output().expect("run libra pull")
    };

    // 1. Unsigned commit -> UnsignedMergeCommit.
    let out_unsigned = run_with_mode(
        &["pull", "--ff-only", "--verify-signatures", ".", "unsigned"],
        "ultimate",
    );
    assert_eq!(out_unsigned.status.code(), Some(128));
    let (stderr_u, report_u) = parse_cli_error_stderr(&out_unsigned.stderr);
    assert_eq!(report_u.error_code, "LBR-REPO-003");
    assert!(
        stderr_u.contains("does not have a GPG signature"),
        "{stderr_u}"
    );

    // 2. TRUST_UNDEFINED -> UntrustedMergeSignature (`has an untrusted GPG signature, allegedly by`).
    let out_undef = run_with_mode(
        &["pull", "--ff-only", "--verify-signatures", ".", "signed"],
        "undefined",
    );
    assert_eq!(out_undef.status.code(), Some(128));
    let (stderr_undef, report_undef) = parse_cli_error_stderr(&out_undef.stderr);
    assert_eq!(report_undef.error_code, "LBR-REPO-003");
    assert!(
        stderr_undef.contains(
            "has an untrusted GPG signature, allegedly by \"Untrusted Signer <e@example.test>\""
        ),
        "{stderr_undef}"
    );
    assert!(
        !stderr_undef.contains("has a bad GPG signature"),
        "{stderr_undef}"
    );
    assert_eq!(env.ok(&repo, &["rev-parse", "HEAD"]), c0);

    // 3. TRUST_NEVER -> UntrustedMergeSignature.
    let out_never = run_with_mode(
        &["pull", "--ff-only", "--verify-signatures", ".", "signed"],
        "never",
    );
    assert_eq!(out_never.status.code(), Some(128));
    let (stderr_never, report_never) = parse_cli_error_stderr(&out_never.stderr);
    assert_eq!(report_never.error_code, "LBR-REPO-003");
    assert!(
        stderr_never.contains("has an untrusted GPG signature, allegedly by"),
        "{stderr_never}"
    );
    assert_eq!(env.ok(&repo, &["rev-parse", "HEAD"]), c0);

    // 4. TRUST_MARGINAL with gpg.minTrustLevel=fully -> UntrustedMergeSignature.
    let out_marg_fully = run_with_mode(
        &[
            "-c",
            "gpg.minTrustLevel=fully",
            "pull",
            "--ff-only",
            "--verify-signatures",
            ".",
            "signed",
        ],
        "marginal",
    );
    assert_eq!(out_marg_fully.status.code(), Some(128));
    let (stderr_mf, report_mf) = parse_cli_error_stderr(&out_marg_fully.stderr);
    assert_eq!(report_mf.error_code, "LBR-REPO-003");
    assert!(
        stderr_mf.contains("has an untrusted GPG signature, allegedly by"),
        "{stderr_mf}"
    );

    // 5. BADSIG -> BadMergeSignature (`has a bad GPG signature`).
    let out_bad = run_with_mode(
        &["pull", "--ff-only", "--verify-signatures", ".", "signed"],
        "bad",
    );
    assert_eq!(out_bad.status.code(), Some(128));
    let (stderr_bad, report_bad) = parse_cli_error_stderr(&out_bad.stderr);
    assert_eq!(report_bad.error_code, "LBR-REPO-003");
    assert!(
        stderr_bad.contains("has a bad GPG signature"),
        "{stderr_bad}"
    );
    assert!(
        !stderr_bad.contains("has an untrusted GPG signature"),
        "{stderr_bad}"
    );
    assert_eq!(env.ok(&repo, &["rev-parse", "HEAD"]), c0);

    // 6. TRUST_ULTIMATE -> succeeds and announces good GPG signature.
    let out_ok = run_with_mode(
        &["pull", "--ff-only", "--verify-signatures", ".", "signed"],
        "ultimate",
    );
    assert!(
        out_ok.status.success(),
        "trusted pull failed:\n{}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out_ok.stdout).contains("has a good GPG signature by"),
        "stdout:\n{}",
        String::from_utf8_lossy(&out_ok.stdout)
    );
    assert_eq!(env.ok(&repo, &["rev-parse", "HEAD"]), s1);
}

/// CFP-24 (`#999`, `t/t7601-merge-pull-config.sh#1-#17` / TC-1849 `#8`):
/// `pull . c1`, `pull --ff . c1`, `pull . refs/tags/c1`, annotated tag pull,
/// named remote `pull origin v1`, and `merge.ff=false` inheritance on `pull`.
#[test]
fn pull_tag_and_merge_ff_matrix_t7601_cfp24() {
    let env = PlEnv::new();

    // Helper: create a repo with c0 (main), c1 (descendant tag), c1_annot (annotated tag),
    // and c2 (diverged from c0).
    let setup = |name: &str| {
        let repo = env.root.join(name);
        env.init_repo(&repo);
        let c0 = env.commit(&repo, "f.txt", "c0\n", "c0");
        env.ok(&repo, &["tag", "c0"]);
        env.ok(&repo, &["switch", "--detach", "HEAD"]);
        let c1 = env.commit(&repo, "c1.txt", "c1\n", "c1");
        env.ok(&repo, &["tag", "c1"]);
        env.ok(&repo, &["tag", "-a", "c1_annot", "-m", "annotated c1"]);
        env.ok(&repo, &["switch", "main"]);
        (repo, c0, c1)
    };

    // 1. Default `pull . c1` fast-forwards to c1 and writes FETCH_HEAD.
    let (r1, _c0, c1) = setup("r1");
    env.ok(&r1, &["pull", ".", "c1"]);
    assert_eq!(env.ok(&r1, &["rev-parse", "HEAD"]), c1);
    assert_eq!(
        env.ok(&r1, &["log", "-1", "--format=%P"])
            .split_whitespace()
            .count(),
        1
    );
    let fh1 = fs::read_to_string(r1.join(".libra/FETCH_HEAD")).expect("read FETCH_HEAD");
    assert_eq!(fh1, format!("{c1}\t\ttag 'c1' of .\n"));

    // 2. TC-1849 (`t7601#8`): `merge.ff=false` makes `pull . c1` create a 2-parent merge commit,
    //    while explicit `pull --ff . c1` overrides `merge.ff=false` and fast-forwards.
    let (r2, c0, c1) = setup("r2");
    env.ok(&r2, &["config", "merge.ff", "false"]);
    env.ok(&r2, &["pull", ".", "c1"]);
    let parents: Vec<String> = env
        .ok(&r2, &["log", "-1", "--format=%P"])
        .split_whitespace()
        .map(str::to_string)
        .collect();
    assert_eq!(
        parents,
        vec![c0.clone(), c1.clone()],
        "merge.ff=false must create 2-parent merge"
    );

    env.ok(&r2, &["reset", "--hard", "c0"]);
    env.ok(&r2, &["pull", "--ff", ".", "c1"]);
    assert_eq!(env.ok(&r2, &["rev-parse", "HEAD"]), c1);

    // 3. Explicit `pull . refs/tags/c1` and annotated tag `pull . c1_annot`.
    let (r3, _c0, c1) = setup("r3");
    env.ok(&r3, &["pull", ".", "refs/tags/c1"]);
    assert_eq!(env.ok(&r3, &["rev-parse", "HEAD"]), c1);

    let (r4, _c0, c1) = setup("r4");
    env.ok(&r4, &["pull", ".", "c1_annot"]);
    assert_eq!(env.ok(&r4, &["rev-parse", "HEAD"]), c1);

    // 4. Named remote `pull origin v1` fetches annotated tag without needing local branch `v1`.
    let up = env.root.join("up_tag");
    env.init_repo(&up);
    let _u0 = env.commit(&up, "base.txt", "base\n", "base");
    let down = env.root.join("down_tag");
    env.ok(
        &env.root,
        &["clone", up.to_str().unwrap(), down.to_str().unwrap()],
    );
    env.ok(&down, &["config", "user.name", "Pull Test"]);
    env.ok(&down, &["config", "user.email", "pull@example.com"]);
    let u1 = env.commit(&up, "v1.txt", "v1\n", "release v1");
    env.ok(&up, &["tag", "-a", "v1", "-m", "tag v1"]);
    env.ok(&down, &["pull", "origin", "v1"]);
    assert_eq!(env.ok(&down, &["rev-parse", "HEAD"]), u1);
    assert_eq!(fs::read_to_string(down.join("v1.txt")).unwrap(), "v1\n");
}

/// MP2-08 (`#994`, `t/t7601-merge-pull-config.sh` TC-1853/1854/1857/2110..2114/2119/2120):
/// Pull with `pull.rebase=true`, `pull.ff=only`, `--rebase --no-ff`, `--rebase --ff`,
/// `--ff-only --rebase` against lightweight & annotated tags, plus Git-compatible
/// rebase conflict diagnostics on stderr and recovery via `--continue`/`--abort`/`--skip`.
#[test]
fn pull_rebase_tag_and_ff_config_matrix_t7601_mp208() {
    let env = PlEnv::new();

    // Helper: create a repo with c0 -> c1 (tag `c1` + annotated `c1_annot`) and
    // optionally diverged local commit c2 on `main` (either non-conflicting or conflicting).
    let make_repo = |name: &str, diverge: Option<(&str, &str)>| {
        let repo = env.root.join(name);
        env.init_repo(&repo);
        let c0 = env.commit(&repo, "shared.txt", "base\n", "c0");
        env.ok(&repo, &["tag", "c0"]);
        env.ok(&repo, &["switch", "--detach", "HEAD"]);
        let c1 = env.commit(&repo, "shared.txt", "from-c1\n", "c1 commit");
        env.ok(&repo, &["tag", "c1"]);
        env.ok(&repo, &["tag", "-a", "c1_annot", "-m", "annotated c1"]);
        env.ok(&repo, &["switch", "main"]);
        if let Some((file, content)) = diverge {
            env.commit(&repo, file, content, "local c2 commit");
        }
        (repo, c0, c1)
    };

    // 1. TC-1853 / TC-2110 (`t7601#6`): `-c pull.rebase=true pull . c1` on diverged history rebases linearly onto c1.
    let (r1, _c0, c1) = make_repo("mp208_r1", Some(("local.txt", "local\n")));
    env.ok(&r1, &["-c", "pull.rebase=true", "pull", ".", "c1"]);
    assert_eq!(env.ok(&r1, &["rev-parse", "HEAD~1"]), c1);
    assert_eq!(
        env.ok(&r1, &["log", "-1", "--format=%P"])
            .split_whitespace()
            .count(),
        1
    );
    assert_eq!(
        fs::read_to_string(r1.join("shared.txt")).unwrap(),
        "from-c1\n"
    );
    assert_eq!(fs::read_to_string(r1.join("local.txt")).unwrap(), "local\n");

    // 2. Annotated tag rebase (`-c pull.rebase=true pull . c1_annot`).
    let (r2, _c0, c1) = make_repo("mp208_r2", Some(("local.txt", "local\n")));
    env.ok(&r2, &["-c", "pull.rebase=true", "pull", ".", "c1_annot"]);
    assert_eq!(env.ok(&r2, &["rev-parse", "HEAD~1"]), c1);

    // 3. TC-2111..2114 / TC-2119 / TC-2120:
    //    `merge.ff=only` + `pull.rebase=true`, `--rebase --no-ff`, `--rebase --ff`,
    //    and `-c pull.rebase=true pull --no-ff . c1` rebase diverged history cleanly onto tag `c1`.
    for (label, args) in [
        (
            "merge_ff_only_and_rebase",
            vec![
                "-c",
                "merge.ff=only",
                "-c",
                "pull.rebase=true",
                "pull",
                ".",
                "c1",
            ],
        ),
        (
            "rebase_no_ff",
            vec!["pull", "--rebase", "--no-ff", ".", "c1"],
        ),
        ("rebase_ff", vec!["pull", "--rebase", "--ff", ".", "c1"]),
        (
            "config_rebase_cli_no_ff",
            vec!["-c", "pull.rebase=true", "pull", "--no-ff", ".", "c1"],
        ),
    ] {
        let (r, _c0, c1) = make_repo(&format!("mp208_{label}"), Some(("local.txt", "local\n")));
        env.ok(&r, &args);
        assert_eq!(
            env.ok(&r, &["rev-parse", "HEAD~1"]),
            c1,
            "{label}: expected HEAD~1 == c1"
        );
        assert_eq!(
            env.ok(&r, &["log", "-1", "--format=%P"])
                .split_whitespace()
                .count(),
            1,
            "{label}: expected linear rebased commit"
        );
    }

    // 3b. Git parity (`t7601` / TC-2114/2119/2120): `pull.ff=only` and `--ff-only` override
    //     `pull.rebase=true` / `--rebase` — refusing diverged history with exit 128
    //     ("Not possible to fast-forward, aborting.") and fast-forwarding non-diverged history.
    for (label, args) in [
        (
            "pull_ff_only_and_rebase",
            vec![
                "-c",
                "pull.ff=only",
                "-c",
                "pull.rebase=true",
                "pull",
                ".",
                "c1",
            ],
        ),
        (
            "ff_only_rebase",
            vec!["pull", "--ff-only", "--rebase", ".", "c1"],
        ),
    ] {
        let (r_div, _c0, _c1) = make_repo(
            &format!("mp208_div_{label}"),
            Some(("local.txt", "local\n")),
        );
        let before = env.ok(&r_div, &["rev-parse", "HEAD"]);
        let fail = env.run(&r_div, &args);
        assert_eq!(
            fail.status.code(),
            Some(128),
            "{label} diverged must exit 128"
        );
        let stderr = String::from_utf8_lossy(&fail.stderr);
        assert!(
            stderr.contains("Not possible to fast-forward, aborting."),
            "{label} diverged stderr:\n{stderr}"
        );
        assert_eq!(env.ok(&r_div, &["rev-parse", "HEAD"]), before);

        let (r_ff, _c0, c1) = make_repo(&format!("mp208_ff_{label}"), None);
        env.ok(&r_ff, &args);
        assert_eq!(
            env.ok(&r_ff, &["rev-parse", "HEAD"]),
            c1,
            "{label} fast-forwardable must advance to c1"
        );
    }

    // 4. TC-1854 / TC-1857: `pull --rebase . c1` replay conflict emits Git-compatible stderr
    //    diagnostics (`Auto-merging`, `CONFLICT (content)`, `error: could not apply`, `hint:`)
    //    and preserves `--continue` / `--abort` / `--skip` and `--json`.
    let (rc, _c0, c1) = make_repo("mp208_conflict", Some(("shared.txt", "from-local\n")));
    let out = env.run(&rc, &["pull", "--rebase", ".", "c1"]);
    assert!(!out.status.success(), "conflicting pull --rebase must fail");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Auto-merging shared.txt"),
        "missing Auto-merging:\n{stderr}"
    );
    assert!(
        stderr.contains("CONFLICT (content): Merge conflict in shared.txt"),
        "missing CONFLICT (content):\n{stderr}"
    );
    assert!(
        stderr.contains("error: could not apply "),
        "missing 'error: could not apply':\n{stderr}"
    );
    assert!(
        stderr.contains("local c2 commit"),
        "missing commit subject:\n{stderr}"
    );
    assert!(stderr.contains("hint:"), "missing hint lines:\n{stderr}");

    // Resolve and `--continue` succeeds cleanly.
    fs::write(rc.join("shared.txt"), "resolved\n").expect("write resolved");
    env.ok(&rc, &["add", "shared.txt"]);
    env.ok(&rc, &["rebase", "--continue"]);
    assert_eq!(env.ok(&rc, &["rev-parse", "HEAD~1"]), c1);
    assert_eq!(
        fs::read_to_string(rc.join("shared.txt")).unwrap(),
        "resolved\n"
    );

    // `--abort` restores original HEAD; `--skip` finishes at c1; `--json` stays pure JSON.
    let (ra, _c0, _c1) = make_repo("mp208_abort", Some(("shared.txt", "from-local\n")));
    let before_abort = env.ok(&ra, &["rev-parse", "HEAD"]);
    let json_conflict = env.run(&ra, &["--json", "pull", "--rebase", ".", "c1"]);
    assert!(!json_conflict.status.success());
    let json_stderr = String::from_utf8_lossy(&json_conflict.stderr);
    assert!(
        !json_stderr.contains("Auto-merging"),
        "--json mode must not leak human rebase lines to stderr:\n{json_stderr}"
    );
    env.ok(&ra, &["rebase", "--abort"]);
    assert_eq!(env.ok(&ra, &["rev-parse", "HEAD"]), before_abort);

    let (rs, _c0, c1) = make_repo("mp208_skip", Some(("shared.txt", "from-local\n")));
    assert!(
        !env.run(&rs, &["pull", "--rebase", ".", "c1"])
            .status
            .success()
    );
    env.ok(&rs, &["rebase", "--skip"]);
    assert_eq!(env.ok(&rs, &["rev-parse", "HEAD"]), c1);
}

// ---------------------------------------------------------------------------
// MP2-01 (#532): Remaining pull parity gaps (`pull.verifySignatures`,
// `DEFER-PL-02..12`, and PL-14 verification)
// ---------------------------------------------------------------------------

#[test]
fn mp201_ac1_pull_verify_signatures_config_and_cli_override() {
    let f2 = PlFixtureF2::new();
    let m3 = f2
        .env
        .commit(&f2.up, "unsigned.txt", "u\n", "unsigned commit");

    // `pull.verifySignatures=true` enforces signature verification on pull (TC-2138).
    let blocked = f2.env.run(
        &f2.d,
        &["-c", "pull.verifySignatures=true", "pull", "--ff-only"],
    );
    assert!(
        !blocked.status.success(),
        "pull.verifySignatures=true must refuse unsigned tip"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("does not have a") && stderr.contains("signature"),
        "expected unsigned signature diagnostic:\n{stderr}"
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), f2.m2);

    // `pull.verifySignatures=false` overrides `merge.verifySignatures=true`.
    let pull_false = f2.env.run(
        &f2.d,
        &[
            "-c",
            "merge.verifySignatures=true",
            "-c",
            "pull.verifySignatures=false",
            "pull",
            "--ff-only",
        ],
    );
    assert!(
        pull_false.status.success(),
        "pull.verifySignatures=false must override merge.verifySignatures=true; stderr:\n{}",
        String::from_utf8_lossy(&pull_false.stderr)
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), m3);

    // CLI `--no-verify-signatures` overrides both `pull.verifySignatures=true` and `merge.verifySignatures=true`.
    let m4 = f2.env.commit(&f2.up, "unsigned2.txt", "u2\n", "unsigned 2");
    let cli_override = f2.env.run(
        &f2.d,
        &[
            "-c",
            "merge.verifySignatures=true",
            "-c",
            "pull.verifySignatures=true",
            "pull",
            "--no-verify-signatures",
            "--ff-only",
        ],
    );
    assert!(
        cli_override.status.success(),
        "--no-verify-signatures must override both configs; stderr:\n{}",
        String::from_utf8_lossy(&cli_override.stderr)
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), m4);
}

#[test]
fn mp201_ac2_depth_with_rebase_accepted_and_executes() {
    let f2 = PlFixtureF2::new();
    let _local = f2
        .env
        .commit(&f2.d, "local_depth.txt", "l\n", "local depth");
    let m3 = f2.env.commit(&f2.up, "up_depth.txt", "u\n", "up depth");
    // `--depth` + `--rebase` must not fail with clap exit 129 (`DEFER-PL-04`).
    // Against a local Git remote, shallow fetch + rebase succeeds end-to-end.
    let git_up = f2.env.root.join("git_up.git");
    let git_work = f2.env.root.join("git_work");
    let run_git = |cwd: &Path, args: &[&str]| {
        let out = std::process::Command::new("/usr/bin/git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .expect("spawn git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(
        &f2.env.root,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            git_up.to_str().unwrap(),
        ],
    );
    run_git(
        &f2.env.root,
        &[
            "clone",
            "-q",
            git_up.to_str().unwrap(),
            git_work.to_str().unwrap(),
        ],
    );
    run_git(&git_work, &["config", "user.name", "Git"]);
    run_git(&git_work, &["config", "user.email", "git@example.com"]);
    fs::write(git_work.join("g1.txt"), "g1\n").unwrap();
    run_git(&git_work, &["add", "g1.txt"]);
    run_git(&git_work, &["commit", "-q", "-m", "g1"]);
    fs::write(git_work.join("g2.txt"), "g2\n").unwrap();
    run_git(&git_work, &["add", "g2.txt"]);
    run_git(&git_work, &["commit", "-q", "-m", "g2"]);
    run_git(&git_work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

    let shallow_clone = f2.env.root.join("shallow_clone");
    f2.env.ok(
        &f2.env.root,
        &[
            "clone",
            "--depth",
            "1",
            git_up.to_str().unwrap(),
            shallow_clone.to_str().unwrap(),
        ],
    );
    f2.env
        .ok(&shallow_clone, &["config", "user.name", "Tester"]);
    f2.env.ok(
        &shallow_clone,
        &["config", "user.email", "tester@example.com"],
    );
    let _loc = f2
        .env
        .commit(&shallow_clone, "loc.txt", "loc\n", "local on shallow");
    fs::write(git_work.join("g3.txt"), "g3\n").unwrap();
    run_git(&git_work, &["add", "g3.txt"]);
    run_git(&git_work, &["commit", "-q", "-m", "g3"]);
    run_git(&git_work, &["push", "-q", "origin", "HEAD:refs/heads/main"]);

    let out = f2.env.run(
        &shallow_clone,
        &["pull", "--depth", "2", "--rebase", "origin", "main"],
    );
    assert_ne!(
        out.status.code(),
        Some(129),
        "--depth --rebase must not be rejected as CLI conflict; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "--depth --rebase against Git remote should succeed; stderr:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(shallow_clone.join("g3.txt").exists());
    assert!(shallow_clone.join("loc.txt").exists());
    let _ = m3;
}

#[test]
fn mp201_ac3_pull_and_rebase_autostash_config_and_no_autostash_override() {
    // 1. `rebase.autostash=true` allows dirty `pull --rebase` and restores edits.
    let f2 = PlFixtureF2::new();
    let _m3 = f2.env.commit(&f2.up, "up3.txt", "up3\n", "up3");
    let _loc = f2.env.commit(&f2.d, "loc.txt", "loc\n", "loc");
    fs::write(f2.d.join("m1.txt"), "dirty-tracked\n").unwrap();

    // `--no-autostash` overrides `rebase.autostash=true` and refuses dirty tree before fetch.
    let refused = f2.env.run(
        &f2.d,
        &[
            "-c",
            "rebase.autostash=true",
            "pull",
            "--rebase",
            "--no-autostash",
        ],
    );
    assert!(
        !refused.status.success(),
        "--no-autostash must override rebase.autostash=true"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("unstaged changes"),
        "stderr:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // With `rebase.autostash=true` (no `--no-autostash`), dirty pull --rebase succeeds & preserves edit.
    let ok = f2
        .env
        .run(&f2.d, &["-c", "rebase.autostash=true", "pull", "--rebase"]);
    assert!(
        ok.status.success(),
        "rebase.autostash=true must stash and restore on pull --rebase; stderr:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(f2.d.join("up3.txt").exists());
    assert!(f2.d.join("loc.txt").exists());
    assert_eq!(
        fs::read_to_string(f2.d.join("m1.txt")).unwrap(),
        "dirty-tracked\n"
    );

    // 2. `pull.autostash=true` overrides `rebase.autostash=false`.
    let _m4 = f2.env.commit(&f2.up, "up4.txt", "up4\n", "up4");
    let _loc2 = f2.env.commit(&f2.d, "loc2.txt", "loc2\n", "loc2");
    fs::write(f2.d.join("m1.txt"), "dirty-pull-autostash\n").unwrap();
    let ok2 = f2.env.run(
        &f2.d,
        &[
            "-c",
            "rebase.autostash=false",
            "-c",
            "pull.autostash=true",
            "pull",
            "--rebase",
        ],
    );
    assert!(
        ok2.status.success(),
        "pull.autostash=true must override rebase.autostash=false; stderr:\n{}",
        String::from_utf8_lossy(&ok2.stderr)
    );
    assert!(f2.d.join("up4.txt").exists());
    assert_eq!(
        fs::read_to_string(f2.d.join("m1.txt")).unwrap(),
        "dirty-pull-autostash\n"
    );
}

#[test]
fn mp201_ac4_rebase_merges_preserves_merge_topology_and_detached_abort() {
    // 1. `pull --rebase=merges` and `pull.rebase=merges` preserve local merge commit (2 parents).
    for use_config in [false, true] {
        let f2 = PlFixtureF2::new();
        let m3 = f2.env.commit(&f2.up, "up_m3.txt", "u3\n", "up m3");

        // Create a local side branch + merge commit on `main` in downstream.
        f2.env.ok(&f2.d, &["switch", "-c", "local-side"]);
        let _s1 = f2.env.commit(&f2.d, "side_a.txt", "sa\n", "side a");
        f2.env.ok(&f2.d, &["switch", "main"]);
        let _m_loc = f2.env.commit(&f2.d, "main_a.txt", "ma\n", "main a");
        f2.env.ok(
            &f2.d,
            &["merge", "--no-ff", "-m", "merge local-side", "local-side"],
        );

        let out = if use_config {
            f2.env.run(&f2.d, &["-c", "pull.rebase=merges", "pull"])
        } else {
            f2.env.run(&f2.d, &["pull", "--rebase=merges"])
        };
        assert!(
            out.status.success(),
            "use_config={use_config} pull rebase=merges failed; stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parents = f2.env.ok(&f2.d, &["log", "-1", "--format=%P"]);
        assert_eq!(
            parents.split_whitespace().count(),
            2,
            "use_config={use_config}: rebased merge commit must keep 2 parents, got: {parents}"
        );
        assert!(f2.d.join("up_m3.txt").exists());
        assert!(f2.d.join("side_a.txt").exists());
        assert!(f2.d.join("main_a.txt").exists());
        let ancestors = f2.env.ok(&f2.d, &["log", "--format=%H"]);
        assert!(
            ancestors.contains(&m3),
            "rebased history must include upstream commit {m3}"
        );
    }

    // 2. Detached HEAD `pull --rebase` conflict -> `rebase --abort` restores detached HEAD cleanly.
    let f2 = PlFixtureF2::new();
    let _up_conflict = f2
        .env
        .commit(&f2.up, "shared.txt", "upstream-side\n", "up shared");
    f2.env.ok(&f2.d, &["switch", "--detach", "HEAD"]);
    let orig_detached = f2
        .env
        .commit(&f2.d, "shared.txt", "detached-side\n", "detached shared");
    let conflict = f2.env.run(&f2.d, &["pull", "--rebase", "../up", "main"]);
    assert!(
        !conflict.status.success(),
        "conflicting detached pull --rebase must stop on conflict"
    );
    f2.env.ok(&f2.d, &["rebase", "--abort"]);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), orig_detached);
    assert!(
        f2.env.ok(&f2.d, &["branch", "--show-current"]).is_empty(),
        "rebase --abort must restore detached HEAD state"
    );
}

#[test]
fn mp201_ac5_configured_remote_without_refspec_resolution_and_guidance() {
    let f2 = PlFixtureF2::new();
    let m3 = f2.env.commit(&f2.up, "remote_m3.txt", "m3\n", "m3");

    // Create local branch `topic` with NO tracking remote.
    f2.env.ok(&f2.d, &["switch", "-c", "topic"]);
    let head_before = f2.env.ok(&f2.d, &["rev-parse", "HEAD"]);

    // `libra pull origin` on untracked branch fetches `origin` refs AND emits Git guidance.
    let out = f2.env.run(&f2.d, &["pull", "origin"]);
    assert!(
        !out.status.success(),
        "pull <remote> on branch not tracking <remote> must refuse after fetch"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("You asked to pull from the remote 'origin', but did not specify"),
        "expected Git non-default-remote guidance:\n{stderr}"
    );
    assert!(
        stderr.contains("Because this is not the default configured remote"),
        "stderr:\n{stderr}"
    );
    assert_eq!(
        f2.env.ok(&f2.d, &["rev-parse", "HEAD"]),
        head_before,
        "HEAD must not move when branch does not track remote"
    );
    assert_eq!(
        f2.env.ok(&f2.d, &["rev-parse", "refs/remotes/origin/main"]),
        m3,
        "remote.<name>.fetch must still have fetched origin/main"
    );

    // Now configure `topic` to track `origin/main` (different remote branch name!) and pull `origin`.
    f2.env
        .ok(&f2.d, &["branch", "--set-upstream-to=origin/main", "topic"]);
    let ok = f2.env.run(&f2.d, &["pull", "--ff-only", "origin"]);
    assert!(
        ok.status.success(),
        "pull origin must integrate branch.topic.merge (origin/main); stderr:\n{}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), m3);
}

#[test]
fn mp201_ac6_unborn_merge_preserves_staged_entries_while_rebase_refuses() {
    let f3 = PlFixtureF3::new();
    // Stage a non-overlapping file in the unborn child repo.
    fs::write(f3.child.join("staged_local.txt"), "staged\n").unwrap();
    f3.env.ok(&f3.child, &["add", "staged_local.txt"]);

    // `pull --rebase` on unborn branch with staged entries MUST keep refusing before fetch.
    let rebase_refused = f3
        .env
        .run(&f3.child, &["pull", "--rebase", "../parent", "main"]);
    assert!(!rebase_refused.status.success());
    assert!(
        String::from_utf8_lossy(&rebase_refused.stderr)
            .contains("Updating an unborn branch with changes added to the index."),
        "stderr:\n{}",
        String::from_utf8_lossy(&rebase_refused.stderr)
    );

    // `pull --no-rebase` on unborn branch with non-overlapping staged entries succeeds & preserves them.
    let merge_ok = f3
        .env
        .run(&f3.child, &["pull", "--no-rebase", "../parent", "main"]);
    assert!(
        merge_ok.status.success(),
        "unborn pull --no-rebase with non-overlapping staged file must succeed (DEFER-PL-09); stderr:\n{}",
        String::from_utf8_lossy(&merge_ok.stderr)
    );
    assert_eq!(f3.env.ok(&f3.child, &["rev-parse", "HEAD"]), f3.p1);
    assert_eq!(
        fs::read_to_string(f3.child.join("staged_local.txt")).unwrap(),
        "staged\n"
    );
    let status_out = f3.env.ok(&f3.child, &["status", "--porcelain"]);
    assert!(
        status_out.contains("A  staged_local.txt"),
        "staged_local.txt must stay staged in index after unborn pull:\n{status_out}"
    );
}

#[test]
fn mp201_ac7_unmerged_index_reflog_verbose_and_fetch_head_format() {
    let f2 = PlFixtureF2::new();
    let m3 = f2.env.commit(&f2.up, "v1.txt", "v1\n", "v1");

    // 1. Fast-forward pull records Git-compatible `pull:` reflog entry (TC-2123).
    f2.env.ok(&f2.d, &["pull"]);
    let reflog = f2.env.ok(&f2.d, &["reflog", "-n", "1"]);
    assert!(
        reflog.contains("pull: fast-forward"),
        "expected pull reflog entry (TC-2123), got:\n{reflog}"
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), m3);

    // 2. `pull -v` when already up to date prints `From ...` and `= [up to date]` (`DEFER-PL-10`).
    let verbose_up_to_date = f2.env.run(&f2.d, &["pull", "-v"]);
    assert!(
        verbose_up_to_date.status.success(),
        "stderr:\n{}",
        String::from_utf8_lossy(&verbose_up_to_date.stderr)
    );
    let v_stderr = String::from_utf8_lossy(&verbose_up_to_date.stderr);
    assert!(
        v_stderr.contains("From ")
            && v_stderr.contains(" = [up to date]")
            && v_stderr.contains("-> origin/main"),
        "pull -v must emit `= [up to date]` for unchanged tracked ref:\n{v_stderr}"
    );

    // 3. Anonymous pull prints ` * branch            HEAD       -> FETCH_HEAD` (`DEFER-PL-08`).
    let anon = f2.env.run(&f2.d, &["pull", "../up"]);
    assert!(anon.status.success());
    let anon_stderr = String::from_utf8_lossy(&anon.stderr);
    assert!(
        anon_stderr.contains("From ../up") && anon_stderr.contains("-> FETCH_HEAD"),
        "anonymous pull must emit FETCH_HEAD line:\n{anon_stderr}"
    );

    // 4. Unmerged index refuses with `Pulling is not possible because you have unmerged files.` (TC-2124).
    let _up_c = f2.env.commit(&f2.up, "conf.txt", "up-conf\n", "up conf");
    let _loc_c = f2.env.commit(&f2.d, "conf.txt", "loc-conf\n", "loc conf");
    let sq = f2.env.run(&f2.d, &["pull", "--no-rebase", "--squash"]);
    assert!(
        !sq.status.success(),
        "squash conflict must leave unmerged index"
    );
    let unmerged = f2.env.run(&f2.d, &["pull"]);
    assert!(!unmerged.status.success());
    let u_stderr = String::from_utf8_lossy(&unmerged.stderr);
    assert!(
        u_stderr.contains("Pulling is not possible because you have unmerged files."),
        "expected TC-2124 unmerged-files message:\n{u_stderr}"
    );
}

#[test]
fn mp201_ac8_divergent_branches_without_config_refuses_with_guidance() {
    let f2 = PlFixtureF2::new();
    let _up = f2.env.commit(&f2.up, "div_up.txt", "up\n", "div up");
    let loc = f2.env.commit(&f2.d, "div_loc.txt", "loc\n", "div loc");

    // Unconfigured divergent pull refuses with exit 128 and Git's guidance (`DEFER-PL-02`).
    let refused = f2.env.run(&f2.d, &["pull"]);
    assert_eq!(
        refused.status.code(),
        Some(128),
        "divergent unconfigured pull must exit 128; stderr:\n{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("Need to specify how to reconcile divergent branches."),
        "missing divergent reconciliation error:\n{stderr}"
    );
    assert!(
        stderr.contains("pull.rebase") && stderr.contains("pull.ff"),
        "missing reconciliation hints:\n{stderr}"
    );
    assert_eq!(
        f2.env.ok(&f2.d, &["rev-parse", "HEAD"]),
        loc,
        "HEAD must stay untouched on divergent refusal"
    );

    // Passing `--no-rebase` or configuring `pull.rebase=false` reconciles via merge.
    let merged = f2.env.run(&f2.d, &["pull", "--no-rebase"]);
    assert!(
        merged.status.success(),
        "pull --no-rebase must reconcile divergent branches; stderr:\n{}",
        String::from_utf8_lossy(&merged.stderr)
    );
    let parents = f2.env.ok(&f2.d, &["log", "-1", "--format=%P"]);
    assert_eq!(parents.split_whitespace().count(), 2);
}

#[test]
fn pull_explicit_branch_src_dst_refspec_merges() {
    // 1. Configured remote with explicit full `refs/heads/<src>:refs/heads/<dst>`.
    let f2 = PlFixtureF2::new();
    f2.env.commit(&f2.d, "local-div.txt", "local\n", "local");
    let out = f2.env.run(
        &f2.d,
        &[
            "pull",
            "--no-rebase",
            "origin",
            "refs/heads/feat:refs/heads/fetched-feat",
        ],
    );
    assert_cli_success(
        &out,
        "pull --no-rebase origin refs/heads/feat:refs/heads/fetched-feat",
    );
    assert_eq!(
        f2.env
            .ok(&f2.d, &["rev-parse", "--verify", "refs/heads/fetched-feat"]),
        f2.f1
    );
    let head_parents = f2.env.ok(&f2.d, &["log", "-1", "--format=%P"]);
    assert_eq!(
        head_parents.split_whitespace().count(),
        2,
        "explicit branch src:dst merge must produce a 2-parent merge commit: {head_parents:?}"
    );
    assert!(f2.d.join("f1.txt").exists(), "merged feat content missing");
    let remote_refs = f2.env.ok(
        &f2.d,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    assert!(
        !remote_refs.contains(':'),
        "explicit branch src:dst pull must never synthesize colon tracking refs: {remote_refs}"
    );

    // 2. Anonymous path with forced short `+feat:fetched-anon`.
    let f2_anon = PlFixtureF2::new();
    f2_anon
        .env
        .commit(&f2_anon.d, "local-anon.txt", "local\n", "local anon");
    let anon_out = f2_anon.env.run(
        &f2_anon.d,
        &["pull", "--no-rebase", "../up", "+feat:fetched-anon"],
    );
    assert_cli_success(&anon_out, "pull --no-rebase ../up +feat:fetched-anon");
    assert_eq!(
        f2_anon.env.ok(
            &f2_anon.d,
            &["rev-parse", "--verify", "refs/heads/fetched-anon"]
        ),
        f2_anon.f1
    );
    let anon_parents = f2_anon.env.ok(&f2_anon.d, &["log", "-1", "--format=%P"]);
    assert_eq!(
        anon_parents.split_whitespace().count(),
        2,
        "anonymous explicit branch +src:dst merge must integrate into HEAD: {anon_parents:?}"
    );
    assert!(
        f2_anon.d.join("f1.txt").exists(),
        "anonymous merged feat content missing"
    );
    let anon_remote_refs = f2_anon.env.ok(
        &f2_anon.d,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    assert!(
        !anon_remote_refs.contains("refs/remotes/up") && !anon_remote_refs.contains(':'),
        "anonymous explicit src:dst must only write explicit destination ref: {anon_remote_refs}"
    );
}

#[test]
fn pull_explicit_branch_src_dst_refspec_rebases() {
    // 1. Configured remote with explicit `refs/heads/feat:refs/heads/rebased-feat`.
    let f2 = PlFixtureF2::new();
    f2.env.commit(&f2.d, "local-rb.txt", "local\n", "local rb");
    let out = f2.env.run(
        &f2.d,
        &[
            "pull",
            "--rebase",
            "origin",
            "refs/heads/feat:refs/heads/rebased-feat",
        ],
    );
    assert_cli_success(
        &out,
        "pull --rebase origin refs/heads/feat:refs/heads/rebased-feat",
    );
    assert_eq!(
        f2.env
            .ok(&f2.d, &["rev-parse", "--verify", "refs/heads/rebased-feat"]),
        f2.f1
    );
    assert_eq!(
        f2.env.ok(&f2.d, &["rev-parse", "HEAD~2"]),
        f2.f1,
        "configured explicit branch src:dst rebase must replay onto fetched target"
    );
    assert_eq!(
        f2.env
            .ok(&f2.d, &["rev-list", "--merges", "--count", "HEAD"]),
        "0"
    );
    assert!(
        f2.d.join("f1.txt").exists()
            && f2.d.join("m2.txt").exists()
            && f2.d.join("local-rb.txt").exists(),
        "rebased worktree should preserve both upstream and replayed files"
    );
    let remote_refs = f2.env.ok(
        &f2.d,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    assert!(
        !remote_refs.contains(':'),
        "explicit branch src:dst rebase must never synthesize colon tracking refs: {remote_refs}"
    );

    // 2. Anonymous path with explicit `feat:rebased-anon`.
    let f2_anon = PlFixtureF2::new();
    f2_anon
        .env
        .commit(&f2_anon.d, "local-anon-rb.txt", "local\n", "local anon rb");
    let anon_out = f2_anon.env.run(
        &f2_anon.d,
        &["pull", "--rebase", "../up", "feat:rebased-anon"],
    );
    assert_cli_success(&anon_out, "pull --rebase ../up feat:rebased-anon");
    assert_eq!(
        f2_anon.env.ok(
            &f2_anon.d,
            &["rev-parse", "--verify", "refs/heads/rebased-anon"]
        ),
        f2_anon.f1
    );
    assert_eq!(
        f2_anon.env.ok(&f2_anon.d, &["rev-parse", "HEAD~2"]),
        f2_anon.f1,
        "anonymous explicit branch src:dst rebase must replay onto fetched target"
    );
    assert_eq!(
        f2_anon
            .env
            .ok(&f2_anon.d, &["rev-list", "--merges", "--count", "HEAD"]),
        "0"
    );
    assert!(
        f2_anon.d.join("f1.txt").exists()
            && f2_anon.d.join("m2.txt").exists()
            && f2_anon.d.join("local-anon-rb.txt").exists(),
        "anonymous rebased worktree should preserve both upstream and replayed files"
    );
    let anon_remote_refs = f2_anon.env.ok(
        &f2_anon.d,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    assert!(
        !anon_remote_refs.contains("refs/remotes/up") && !anon_remote_refs.contains(':'),
        "anonymous explicit src:dst rebase must only write explicit destination ref: {anon_remote_refs}"
    );
}

#[test]
fn pull_explicit_checked_out_branch_dst_fast_forwards_configured_and_anonymous() {
    // 1. Configured remote `origin main:main` while `main` is checked out (merge/ff).
    let f2 = PlFixtureF2::new();
    f2.env.ok(&f2.d, &["reset", "--hard", &f2.m1]);
    let new_up = f2
        .env
        .commit(&f2.up, "ff-checked-out.txt", "up-ff\n", "up ff");
    let out = f2
        .env
        .run(&f2.d, &["pull", "--no-rebase", "origin", "main:main"]);
    assert_cli_success(&out, "pull --no-rebase origin main:main");
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), new_up);
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "refs/heads/main"]), new_up);
    assert_eq!(
        fs::read_to_string(f2.d.join("ff-checked-out.txt")).unwrap(),
        "up-ff\n"
    );
    assert_eq!(f2.env.ok(&f2.d, &["status", "--porcelain"]), "");

    // 2. Configured remote `origin main:main` with `--rebase` (fast-forwards cleanly).
    let new_up2 = f2
        .env
        .commit(&f2.up, "rb-checked-out.txt", "up-rb\n", "up rb");
    let rb_out = f2
        .env
        .run(&f2.d, &["pull", "--rebase", "origin", "main:main"]);
    assert_cli_success(&rb_out, "pull --rebase origin main:main");
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), new_up2);
    assert_eq!(
        fs::read_to_string(f2.d.join("rb-checked-out.txt")).unwrap(),
        "up-rb\n"
    );
    assert_eq!(f2.env.ok(&f2.d, &["status", "--porcelain"]), "");

    // 3. Anonymous repository `../up main:main` while `main` is checked out.
    let f2_anon = PlFixtureF2::new();
    f2_anon
        .env
        .ok(&f2_anon.d, &["reset", "--hard", &f2_anon.m1]);
    let anon_up = f2_anon
        .env
        .commit(&f2_anon.up, "anon-ff.txt", "anon-up\n", "anon up");
    let anon_out = f2_anon
        .env
        .run(&f2_anon.d, &["pull", "--no-rebase", "../up", "main:main"]);
    assert_cli_success(&anon_out, "pull --no-rebase ../up main:main");
    assert_eq!(f2_anon.env.ok(&f2_anon.d, &["rev-parse", "HEAD"]), anon_up);
    assert_eq!(
        f2_anon
            .env
            .ok(&f2_anon.d, &["rev-parse", "refs/heads/main"]),
        anon_up
    );
    assert_eq!(
        fs::read_to_string(f2_anon.d.join("anon-ff.txt")).unwrap(),
        "anon-up\n"
    );
    assert_eq!(f2_anon.env.ok(&f2_anon.d, &["status", "--porcelain"]), "");
    let anon_remote_refs = f2_anon.env.ok(
        &f2_anon.d,
        &["for-each-ref", "--format=%(refname)", "refs/remotes"],
    );
    assert!(
        !anon_remote_refs.contains("refs/remotes/up"),
        "anonymous checked-out main:main pull must not create refs/remotes/up/*: {anon_remote_refs}"
    );
}

#[test]
fn pull_explicit_checked_out_branch_dst_rejects_non_ff_dirty_and_integrates_forced() {
    // 1. Diverged checked-out `main` without `+` must reject non-fast-forward `main:main`.
    let f2 = PlFixtureF2::new();
    let up_tip = f2.env.commit(&f2.up, "up-div.txt", "up-div\n", "up div");
    let loc_tip = f2.env.commit(&f2.d, "loc-div.txt", "loc-div\n", "loc div");
    let non_ff = f2
        .env
        .run(&f2.d, &["pull", "--no-rebase", "origin", "main:main"]);
    assert!(
        !non_ff.status.success(),
        "non-fast-forward checked-out main:main without '+' must fail"
    );
    let (_human, report) = parse_cli_error_stderr(&non_ff.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        report.message.contains("non-fast-forward")
            && report.message.contains("requires '+' in the refspec")
            && !report.message.contains("--force"),
        "expected pull-specific non-fast-forward '+' message without '--force', got: {}",
        report.message
    );
    assert_eq!(f2.env.ok(&f2.d, &["rev-parse", "HEAD"]), loc_tip);
    assert!(!f2.d.join("up-div.txt").exists());

    // 2. Diverged checked-out `main` with `+main:main` + `--no-rebase` merges cleanly.
    let forced_merge = f2
        .env
        .run(&f2.d, &["pull", "--no-rebase", "origin", "+main:main"]);
    assert_cli_success(&forced_merge, "pull --no-rebase origin +main:main");
    let parents = f2.env.ok(&f2.d, &["log", "-1", "--format=%P"]);
    assert_eq!(
        parents.split_whitespace().count(),
        2,
        "forced checked-out +main:main merge must create a 2-parent merge commit: {parents:?}"
    );
    assert_eq!(
        fs::read_to_string(f2.d.join("up-div.txt")).unwrap(),
        "up-div\n"
    );
    assert_eq!(
        fs::read_to_string(f2.d.join("loc-div.txt")).unwrap(),
        "loc-div\n"
    );

    // 3. Diverged checked-out `main` with `+main:main` + `--rebase` replays local commit onto upstream.
    let f2_rb = PlFixtureF2::new();
    let up_rb = f2_rb.env.commit(&f2_rb.up, "up-rb.txt", "up-rb\n", "up rb");
    let _loc_rb = f2_rb
        .env
        .commit(&f2_rb.d, "loc-rb.txt", "loc-rb\n", "loc rb");
    let forced_rb = f2_rb
        .env
        .run(&f2_rb.d, &["pull", "--rebase", "origin", "+main:main"]);
    assert_cli_success(&forced_rb, "pull --rebase origin +main:main");
    assert_eq!(f2_rb.env.ok(&f2_rb.d, &["rev-parse", "HEAD~1"]), up_rb);
    assert_eq!(
        f2_rb
            .env
            .ok(&f2_rb.d, &["rev-list", "--merges", "--count", "HEAD"]),
        "0"
    );
    assert!(f2_rb.d.join("up-rb.txt").exists() && f2_rb.d.join("loc-rb.txt").exists());

    // 4. Fast-forwardable checked-out `main` with dirty overlapping file fails before moving HEAD.
    let f2_dirty = PlFixtureF2::new();
    f2_dirty
        .env
        .ok(&f2_dirty.d, &["reset", "--hard", &f2_dirty.m1]);
    let base_head = f2_dirty.env.ok(&f2_dirty.d, &["rev-parse", "HEAD"]);
    f2_dirty
        .env
        .commit(&f2_dirty.up, "m2.txt", "up-overlap\n", "up overlap");
    fs::write(f2_dirty.d.join("m2.txt"), "dirty local\n").unwrap();
    let dirty_out = f2_dirty
        .env
        .run(&f2_dirty.d, &["pull", "--no-rebase", "origin", "main:main"]);
    assert!(
        !dirty_out.status.success(),
        "dirty overlapping file must stop checked-out main:main fast-forward"
    );
    assert_eq!(
        f2_dirty.env.ok(&f2_dirty.d, &["rev-parse", "HEAD"]),
        base_head
    );
    assert_eq!(
        fs::read_to_string(f2_dirty.d.join("m2.txt")).unwrap(),
        "dirty local\n"
    );
    assert!(!up_tip.is_empty());

    // 5. Diverged non-checked-out destination `main:other` without `+` rewrites fetch's
    //    `--force` suffix so pull never recommends an unavailable `pull --force` flag.
    let f2_other = PlFixtureF2::new();
    f2_other.env.ok(&f2_other.d, &["switch", "-c", "other"]);
    let other_tip = f2_other
        .env
        .commit(&f2_other.d, "other-only.txt", "other\n", "other only");
    f2_other.env.ok(&f2_other.d, &["switch", "main"]);
    f2_other
        .env
        .commit(&f2_other.up, "up-other.txt", "up-other\n", "up other");
    let non_ff_other = f2_other.env.run(
        &f2_other.d,
        &["pull", "--no-rebase", "origin", "main:other"],
    );
    assert!(
        !non_ff_other.status.success(),
        "non-fast-forward explicit pull into non-checked-out 'other' without '+' must fail"
    );
    let (_human_other, report_other) = parse_cli_error_stderr(&non_ff_other.stderr);
    assert_eq!(report_other.error_code, "LBR-CONFLICT-002");
    assert!(
        report_other
            .message
            .contains("requires '+' in the refspec (or run 'libra fetch --force' first)")
            && !report_other.message.contains("or --force"),
        "expected pull-aware RefUpdateRejected wording without 'or --force', got: {}",
        report_other.message
    );
    assert_eq!(
        f2_other
            .env
            .ok(&f2_other.d, &["rev-parse", "refs/heads/other"]),
        other_tip
    );
}

#[test]
fn pull_explicit_checked_out_branch_dst_still_rejects_other_worktree() {
    let f2 = PlFixtureF2::new();
    f2.env.commit(&f2.up, "up-wt.txt", "up-wt\n", "up wt");
    let wt_path = f2.d.parent().unwrap().join("wt-other");
    let wt_add = f2.env.run(
        &f2.d,
        &[
            "worktree",
            "add",
            "other-wt",
            "--path",
            wt_path.to_str().unwrap(),
        ],
    );
    assert_cli_success(&wt_add, "worktree add");
    let sw = f2.env.run(&wt_path, &["switch", "-c", "other"]);
    assert_cli_success(&sw, "switch -c other in linked worktree");

    let out = f2
        .env
        .run(&f2.d, &["pull", "--no-rebase", "origin", "main:other"]);
    assert!(
        !out.status.success(),
        "explicit pull into branch checked out in another worktree must fail"
    );
    let (_human, report) = parse_cli_error_stderr(&out.stderr);
    assert_eq!(report.error_code, "LBR-CONFLICT-002");
    assert!(
        report
            .message
            .contains("refusing to fetch into checked-out branch 'refs/heads/other'"),
        "expected linked-worktree checked-out refusal, got: {}",
        report.message
    );
}

#[test]
fn pull_explicit_full_tag_refspec_reports_parsed_upstream_and_checked_out_dst() {
    let (_root, dest, peeled) = pull_tag_fixture();
    let json_out = run_libra_command(
        &["--json", "pull", "origin", "refs/tags/v1:refs/heads/tmp"],
        &dest,
    );
    assert_cli_success(&json_out, "--json pull tag refspec");
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid pull --json output");
    assert_eq!(parsed["data"]["upstream"], "origin/v1");
    let head_tmp =
        String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dest).stdout)
            .trim()
            .to_string();
    assert_eq!(head_tmp, peeled);

    // Also pull the tag directly into the checked-out `main` branch on a fresh fixture.
    let (_root2, dest2, peeled2) = pull_tag_fixture();
    let checked_out =
        run_libra_command(&["pull", "origin", "refs/tags/v1:refs/heads/main"], &dest2);
    assert_cli_success(&checked_out, "pull tag into checked-out main");
    let head2 = String::from_utf8_lossy(&run_libra_command(&["rev-parse", "HEAD"], &dest2).stdout)
        .trim()
        .to_string();
    assert_eq!(head2, peeled2);
    assert_eq!(
        fs::read_to_string(dest2.join("f.txt")).unwrap(),
        "advanced\n"
    );
}

fn negative_pull_tracking_refs(env: &PlEnv, repo: &Path) -> String {
    String::from_utf8_lossy(
        &env.run(
            repo,
            &["for-each-ref", "--format=%(refname)", "refs/remotes/origin"],
        )
        .stdout,
    )
    .lines()
    .filter(|line| !line.ends_with("/HEAD"))
    .collect::<Vec<_>>()
    .join("\n")
}

#[test]
#[serial(env)]
fn pull_negative_refspecs_filter_configured_and_explicit_fetches() {
    let env = PlEnv::new();
    let upstream = env.root.join("negative-upstream");
    env.init_repo(&upstream);
    let base = env.commit(&upstream, "base.txt", "base\n", "base");

    let configured = env.root.join("negative-configured");
    let explicit = env.root.join("negative-explicit");
    for repo in [&configured, &explicit] {
        env.init_repo(repo);
        env.ok(
            repo,
            &["pull", "--no-rebase", "../negative-upstream", "main"],
        );
        assert_eq!(env.ok(repo, &["rev-parse", "HEAD"]), base);
    }
    env.ok(
        &configured,
        &["remote", "add", "origin", "../negative-upstream"],
    );
    env.ok(&configured, &["config", "branch.main.remote", "origin"]);
    env.ok(
        &configured,
        &["config", "branch.main.merge", "refs/heads/main"],
    );
    env.ok(
        &configured,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    env.ok(
        &configured,
        &[
            "config",
            "--add",
            "remote.origin.fetch",
            "^refs/heads/alternate",
        ],
    );
    env.ok(
        &explicit,
        &["remote", "add", "origin", "../negative-upstream"],
    );

    let main = env.commit(&upstream, "main.txt", "main\n", "main update");
    env.ok(&upstream, &["switch", "-c", "alternate"]);
    let alternate = env.commit(
        &upstream,
        "alternate.txt",
        "alternate\n",
        "alternate update",
    );
    env.ok(&upstream, &["switch", "main"]);
    env.ok(&upstream, &["switch", "-c", "alternate-two"]);
    let alternate_two = env.commit(
        &upstream,
        "alternate-two.txt",
        "alternate two\n",
        "alternate two update",
    );
    env.ok(&upstream, &["switch", "main"]);

    env.ok(&configured, &["pull", "--no-rebase"]);
    assert_eq!(env.ok(&configured, &["rev-parse", "HEAD"]), main);
    assert_eq!(
        negative_pull_tracking_refs(&env, &configured),
        "refs/remotes/origin/alternate-two\nrefs/remotes/origin/main"
    );
    assert_eq!(
        env.ok(&configured, &["rev-parse", "refs/remotes/origin/main"]),
        main
    );
    assert_eq!(
        env.ok(
            &configured,
            &["rev-parse", "refs/remotes/origin/alternate-two"],
        ),
        alternate_two
    );
    env.ok(&configured, &["cat-file", "-e", &alternate_two]);
    assert!(
        !env.run(&configured, &["cat-file", "-e", &alternate])
            .status
            .success(),
        "configured pull fetched the excluded alternate tip"
    );
    let fetch_head = fs::read_to_string(configured.join(".libra/FETCH_HEAD"))
        .expect("configured pull FETCH_HEAD");
    assert!(fetch_head.contains(&main));
    assert!(fetch_head.contains(&alternate_two));
    assert!(!fetch_head.contains(&alternate));

    // Explicit pull accepts one integration refspec plus any number of negative
    // filters, independently of their order (Git 2.52.0 probe).
    for refspecs in [
        vec!["main", "^refs/heads/alternate", "^refs/heads/alternate-two"],
        vec!["^refs/heads/alternate*", "main"],
    ] {
        let mut args = vec!["pull", "--no-rebase", "origin"];
        args.extend(refspecs);
        env.ok(&explicit, &args);
        assert_eq!(env.ok(&explicit, &["rev-parse", "HEAD"]), main);
    }
    assert_eq!(
        negative_pull_tracking_refs(&env, &explicit),
        "refs/remotes/origin/main"
    );
    assert!(
        !env.run(&explicit, &["cat-file", "-e", &alternate_two])
            .status
            .success()
    );
    assert!(
        !env.run(&explicit, &["cat-file", "-e", &alternate])
            .status
            .success()
    );

    // Negative-only pulls (including repeated filters) are successful empty
    // fetches followed by Git's no-candidates integration error. An explicitly
    // excluded positive target takes the same path instead of merging stale
    // origin/main or the advertised remote HEAD.
    let head_before = env.ok(&explicit, &["rev-parse", "HEAD"]);
    let refs_before = env.run(&explicit, &["show-ref"]).stdout;
    for refspecs in [
        vec!["^refs/heads/alternate", "^refs/heads/alternate-two"],
        vec!["main", "^refs/heads/main"],
    ] {
        let mut args = vec!["pull", "--no-rebase", "origin"];
        args.extend(refspecs);
        let no_candidates = env.run(&explicit, &args);
        assert_eq!(no_candidates.status.code(), Some(1), "{args:?}");
        assert!(
            String::from_utf8_lossy(&no_candidates.stderr).contains(
                "There are no candidates for merging among the refs that you just fetched."
            ),
            "{args:?}: {}",
            String::from_utf8_lossy(&no_candidates.stderr)
        );
        assert_eq!(env.ok(&explicit, &["rev-parse", "HEAD"]), head_before);
        assert_eq!(env.run(&explicit, &["show-ref"]).stdout, refs_before);
        assert_eq!(
            fs::read_to_string(explicit.join(".libra/FETCH_HEAD"))
                .expect("empty explicit pull FETCH_HEAD"),
            ""
        );
    }

    // Unsupported arity is rejected before transport or FETCH_HEAD/ref writes.
    // Point origin at a missing repository so any accidental discovery fails
    // differently and cannot be mistaken for the intended usage error.
    env.ok(
        &explicit,
        &["remote", "set-url", "origin", "../definitely-missing"],
    );
    let fetch_head_path = explicit.join(".libra/FETCH_HEAD");
    fs::write(&fetch_head_path, format!("{head_before}\n")).expect("seed pull FETCH_HEAD");
    let before = pl_state_snapshot(&env, &explicit, false, None);
    let fetch_head_before = fs::read(&fetch_head_path).expect("read pull FETCH_HEAD");
    for refspecs in [
        vec!["main", "alternate"],
        vec!["main", "alternate-two", "^refs/heads/alternate"],
        vec![
            "^refs/heads/alternate",
            "main",
            "^refs/heads/alternate-two",
            "alternate-two",
        ],
    ] {
        let mut args = vec!["pull", "--no-rebase", "origin"];
        args.extend(refspecs);
        let out = env.run(&explicit, &args);
        assert_eq!(out.status.code(), Some(129), "unsupported {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("LBR-CLI-002"), "{args:?}: {stderr}");
        assert!(
            stderr.contains("unsupported pull refspec combination"),
            "{args:?}: {stderr}"
        );
        assert_eq!(pl_state_snapshot(&env, &explicit, false, None), before);
        assert_eq!(
            fs::read(&fetch_head_path).expect("read unchanged FETCH_HEAD"),
            fetch_head_before
        );
    }

    // A configured negative can exclude the branch named by branch.main.merge.
    // Other configured sources still fetch, but the absent integration mapping
    // must produce Git's "no such ref was fetched" error rather than merging
    // the previous origin/main value.
    env.ok(
        &explicit,
        &["remote", "set-url", "origin", "../negative-upstream"],
    );
    env.ok(&explicit, &["config", "branch.main.remote", "origin"]);
    env.ok(
        &explicit,
        &["config", "branch.main.merge", "refs/heads/main"],
    );
    env.ok(
        &explicit,
        &[
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ],
    );
    env.ok(
        &explicit,
        &["config", "--add", "remote.origin.fetch", "^refs/heads/main"],
    );
    let excluded_main = env.commit(
        &upstream,
        "configured-exclusion.txt",
        "configured exclusion\n",
        "configured exclusion update",
    );
    let tracking_before = env.ok(&explicit, &["rev-parse", "refs/remotes/origin/main"]);
    let configured_exclusion = env.run(&explicit, &["pull", "--no-rebase"]);
    assert_eq!(configured_exclusion.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&configured_exclusion.stderr);
    assert!(
        stderr.contains("no such ref was fetched"),
        "configured exclusion: {stderr}"
    );
    assert_eq!(env.ok(&explicit, &["rev-parse", "HEAD"]), head_before);
    assert_eq!(
        env.ok(&explicit, &["rev-parse", "refs/remotes/origin/main"]),
        tracking_before
    );
    assert!(
        !env.run(&explicit, &["cat-file", "-e", &excluded_main])
            .status
            .success()
    );
    let configured_fetch_head =
        fs::read_to_string(&fetch_head_path).expect("configured exclusion FETCH_HEAD");
    assert!(!configured_fetch_head.contains(&excluded_main));
    assert!(configured_fetch_head.contains("not-for-merge"));
}
