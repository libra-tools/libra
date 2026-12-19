//! Regression tests for removed `init` separate-directory flags.
//!
//! **Layer:** L1 — deterministic, no external dependencies.

use std::fs;

use tempfile::tempdir;

use super::{assert_cli_success, init_repo_via_cli, run_libra_command, run_libra_command_with_env};

#[test]
fn init_rejects_separate_libra_dir_flag() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let storage = temp_root.path().join("storage");

    let output = run_libra_command(
        &["init", "--separate-libra-dir", storage.to_str().unwrap()],
        &repo,
    );
    assert_eq!(output.status.code(), Some(129));

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("not implemented"),
        "expected intentional-difference error, got: {stderr}"
    );
    assert!(
        stderr.contains("from-git-repository"),
        "expected migration hint, got: {stderr}"
    );
    assert!(
        !repo.join(".libra").exists(),
        "init should not create .libra when parse fails"
    );
}

#[test]
fn init_separate_git_dir_creates_pointer_and_core_worktree() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    let storage = temp_root.path().join("storage");

    let output = run_libra_command(
        &[
            "init",
            "--separate-git-dir",
            storage.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert_cli_success(&output, "init --separate-git-dir");
    assert!(
        repo.join(".libra").is_file(),
        "worktree .libra must be a gitdir pointer file"
    );
    assert!(
        storage.join("objects").is_dir(),
        "separate storage must hold objects/"
    );

    let pointer = fs::read_to_string(repo.join(".libra")).unwrap();
    let canonical_storage =
        libra::utils::util::normalize_canonical_path(fs::canonicalize(&storage).unwrap());
    assert_eq!(
        pointer.trim(),
        format!("gitdir: {}", canonical_storage.display()),
        "pointer must point to canonical separate git dir"
    );

    // Status and config read from the separate storage dir confirm core.worktree was persisted.
    assert_cli_success(&run_libra_command(&["status"], &repo), "status in worktree");
    let wt_out = run_libra_command(&["config", "--get", "core.worktree"], &storage);
    assert_cli_success(&wt_out, "read core.worktree from separate git dir");
    let canonical_repo =
        libra::utils::util::normalize_canonical_path(fs::canonicalize(&repo).unwrap());
    assert_eq!(
        String::from_utf8_lossy(&wt_out.stdout).trim(),
        canonical_repo.to_string_lossy()
    );

    // Re-running `init --separate-git-dir <new_storage> <repo>` relocates storage and updates pointer.
    let storage2 = temp_root.path().join("storage2");
    let relocate = run_libra_command(
        &[
            "init",
            "--separate-git-dir",
            storage2.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert_cli_success(&relocate, "reinit --separate-git-dir relocates storage");
    let canonical_storage2 =
        libra::utils::util::normalize_canonical_path(fs::canonicalize(&storage2).unwrap());
    assert_eq!(
        fs::read_to_string(repo.join(".libra")).unwrap().trim(),
        format!("gitdir: {}", canonical_storage2.display())
    );
    assert_cli_success(
        &run_libra_command(&["status"], &repo),
        "status after relocation",
    );
}

#[test]
fn legacy_separate_layout_repo_is_no_longer_detected() {
    let temp_root = tempdir().unwrap();
    let storage_holder = temp_root.path().join("storage-holder");
    init_repo_via_cli(&storage_holder);

    let workdir = temp_root.path().join("legacy-worktree");
    fs::create_dir_all(&workdir).unwrap();

    let storage_dir = libra::utils::util::normalize_canonical_path(
        storage_holder.join(".libra").canonicalize().unwrap(),
    );
    fs::write(
        workdir.join(".libra"),
        format!("gitdir: {}\n", storage_dir.display()),
    )
    .unwrap();

    let status = run_libra_command(&["status"], &workdir);
    assert_ne!(status.status.code(), Some(0));
    let status_stderr = String::from_utf8_lossy(&status.stderr);
    assert!(
        status_stderr.contains("not a libra repository"),
        "legacy layout should no longer be recognized: {status_stderr}"
    );

    let config = run_libra_command(&["config", "list"], &workdir);
    assert_ne!(config.status.code(), Some(0));
    let config_stderr = String::from_utf8_lossy(&config.stderr);
    assert!(
        config_stderr.contains("not a libra repository"),
        "legacy layout should fail for config commands as well: {config_stderr}"
    );

    let sanity = run_libra_command(&["status"], &storage_holder);
    assert_cli_success(&sanity, "storage-holder repo should remain healthy");
}

#[test]
fn test_init_bare_and_separate_git_dir_rejected() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    let storage = temp_root.path().join("storage");

    // TC-1701 (t0001#35): explicit `--bare` + `--separate-git-dir` fails with
    // Git's exact diagnostic without creating `<path>` or `<dir>`.
    let output = run_libra_command(
        &[
            "init",
            "--bare",
            "--separate-git-dir",
            storage.to_str().unwrap(),
            repo.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("options '--separate-git-dir' and '--bare' cannot be used together"),
        "expected Git mutually-exclusive diagnostic, got: {stderr}"
    );
    assert!(!repo.exists(), "must not create target dir on failure");
    assert!(
        !storage.exists(),
        "must not create separate git dir on failure"
    );
}

#[test]
fn test_init_implicit_bare_and_separate_git_dir_incompatible() {
    let temp_root = tempdir().unwrap();
    let bare = temp_root.path().join("bare.git");
    assert_cli_success(
        &run_libra_command(
            &["init", "--bare", bare.to_str().unwrap()],
            temp_root.path(),
        ),
        "init bare.git",
    );

    // TC-1701 (t0001#37): `GIT_DIR=. libra -C bare.git init --separate-git-dir ...`
    let sep1 = temp_root.path().join("sep1");
    let out1 = run_libra_command_with_env(
        &[
            "-C",
            bare.to_str().unwrap(),
            "init",
            "--separate-git-dir",
            sep1.to_str().unwrap(),
        ],
        temp_root.path(),
        &[("GIT_DIR", ".")],
    );
    assert!(!out1.status.success());
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        stderr1.contains("incompatible"),
        "expected incompatible wording for GIT_DIR=., got: {stderr1}"
    );
    assert!(!sep1.exists());

    // TC-1701 (t0001#39): bare-inside-worktree target (`.libra` metadata dir)
    let wt = temp_root.path().join("wt");
    init_repo_via_cli(&wt);
    let sep2 = temp_root.path().join("sep2");
    let out2 = run_libra_command(
        &["init", "--separate-git-dir", sep2.to_str().unwrap()],
        &wt.join(".libra"),
    );
    assert!(!out2.status.success());
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        stderr2.contains("incompatible"),
        "expected incompatible wording for bare-inside-worktree, got: {stderr2}"
    );
    assert!(!sep2.exists());
}

#[test]
fn cfp07_clone_separate_git_dir_persists_core_worktree_and_resolves_paths() {
    let src = super::create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let git_dir = root.path().join("sep-meta");
    let work = root.path().join("sep-work");

    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--separate-git-dir",
                git_dir.to_str().unwrap(),
                &format!("file://{}", src.path().display()),
                work.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --separate-git-dir",
    );

    // TC-2194: `core.worktree` is persisted in the relocated config store on both
    // SQLite and pure-Redb and resolves cleanly via `util::resolve_configured_worktree`.
    let wt_out = run_libra_command(&["config", "--get", "core.worktree"], &git_dir);
    assert_cli_success(&wt_out, "config --get core.worktree");
    let expected_work =
        libra::utils::util::normalize_canonical_path(fs::canonicalize(&work).unwrap());
    assert_eq!(
        String::from_utf8_lossy(&wt_out.stdout).trim(),
        expected_work.to_string_lossy()
    );
    assert_eq!(
        libra::utils::util::resolve_configured_worktree(&git_dir),
        Some(expected_work.clone())
    );
    assert_eq!(
        libra::utils::util::resolve_repo_gitdir(&work),
        Some(libra::utils::util::normalize_canonical_path(
            fs::canonicalize(&git_dir).unwrap(),
        ))
    );
}

/// TC-2194 (`t/t5516-fetch-push.sh#118`): full read/write commands (`config`, `add`,
/// `commit`, `push`) work inside a `--separate-git-dir` pointer-layout repository,
/// including `receive.denyCurrentBranch` checks on pushes into the pointer-layout repo.
/// Requires the coordinator `src/cli.rs` join-pass removing `pointer_layout_permits`.
#[test]
fn cfp07_cli_pointer_layout_write_commands_and_push_t5516_118() {
    let src = super::create_committed_repo_via_cli();
    let root = tempdir().unwrap();
    let git_dir = root.path().join("sep-meta");
    let work = root.path().join("sep-work");

    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                "--separate-git-dir",
                git_dir.to_str().unwrap(),
                &format!("file://{}", src.path().display()),
                work.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone --separate-git-dir",
    );

    // 1. Write commands directly inside the pointer-layout worktree (`config`, `add`, `commit`).
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Pointer Tester"], &work),
        "config user.name in pointer worktree",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "pointer@example.com"], &work),
        "config user.email in pointer worktree",
    );
    fs::write(work.join("pointer-file.txt"), "hello pointer\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "pointer-file.txt"], &work),
        "add in pointer worktree",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "commit in pointer worktree"], &work),
        "commit in pointer worktree",
    );

    // 2. Push from a second clone into the pointer-layout repo with `receive.denyCurrentBranch=refuse`
    // and then push to a non-checked-out branch.
    assert_cli_success(
        &run_libra_command(&["config", "receive.denyCurrentBranch", "refuse"], &work),
        "set receive.denyCurrentBranch=refuse",
    );
    let pusher = root.path().join("pusher");
    assert_cli_success(
        &run_libra_command(
            &[
                "clone",
                &format!("file://{}", work.display()),
                pusher.to_str().unwrap(),
            ],
            root.path(),
        ),
        "clone from pointer worktree",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.name", "Pusher"], &pusher),
        "pusher user.name",
    );
    assert_cli_success(
        &run_libra_command(&["config", "user.email", "pusher@example.com"], &pusher),
        "pusher user.email",
    );
    fs::write(pusher.join("pushed.txt"), "from pusher\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "pushed.txt"], &pusher),
        "pusher add",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "pusher commit"], &pusher),
        "pusher commit",
    );

    // Pushing into checked-out `main` is refused by `denyCurrentBranch=refuse`.
    let refused = run_libra_command(&["push", "origin", "HEAD:refs/heads/main"], &pusher);
    assert!(
        !refused.status.success(),
        "push to checked-out branch with denyCurrentBranch=refuse must fail"
    );

    // Pushing to a non-checked-out branch succeeds.
    assert_cli_success(
        &run_libra_command(
            &["push", "origin", "HEAD:refs/heads/pushed-branch"],
            &pusher,
        ),
        "push to non-checked-out branch in pointer repo",
    );
    let rev = run_libra_command(&["rev-parse", "refs/heads/pushed-branch"], &work);
    assert_cli_success(&rev, "rev-parse pushed branch in pointer worktree");
}

#[test]
fn test_init_ref_format_files_accepted() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init", "--ref-format=files"], &repo);
    assert_cli_success(&output, "init --ref-format=files");
    assert!(repo.join(".libra").exists());
    let ver = run_libra_command(&["config", "get", "core.repositoryformatversion"], &repo);
    assert_cli_success(&ver, "config get core.repositoryformatversion");
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "1");
    let storage = run_libra_command(&["config", "get", "extensions.refstorage"], &repo);
    assert_cli_success(&storage, "config get extensions.refstorage");
    assert_eq!(String::from_utf8_lossy(&storage.stdout).trim(), "files");
}

#[test]
fn test_init_ref_format_reftable_accepted() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init", "--ref-format=reftable"], &repo);
    assert_cli_success(&output, "init --ref-format=reftable");
    assert!(repo.join(".libra").exists());
    let ver = run_libra_command(&["config", "get", "core.repositoryformatversion"], &repo);
    assert_cli_success(&ver, "config get core.repositoryformatversion");
    assert_eq!(String::from_utf8_lossy(&ver.stdout).trim(), "1");
    let storage = run_libra_command(&["config", "get", "extensions.refstorage"], &repo);
    assert_cli_success(&storage, "config get extensions.refstorage");
    assert_eq!(String::from_utf8_lossy(&storage.stdout).trim(), "reftable");
}

#[test]
fn test_init_recurse_submodules_rejected() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init", "--recurse-submodules"], &repo);
    assert_eq!(output.status.code(), Some(129));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("submodule"), "{stderr}");
    assert!(!repo.join(".libra").exists());
}

#[test]
fn test_init_unknown_flag_still_unexpected_argument() {
    let temp_root = tempdir().unwrap();
    let repo = temp_root.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let output = run_libra_command(&["init", "--not-a-real-init-flag"], &repo);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("unexpected argument"), "{stderr}");
}

#[test]
fn init_separate_git_dir_rejects_nested_target_before_recursive_copy() {
    let temp_root = tempdir().unwrap();

    // 1. Fresh `init --separate-git-dir <work>/.libra/nested <work>` must fail cleanly
    // without creating `<work>/.libra/nested`.
    let fresh_work = temp_root.path().join("fresh-work");
    let fresh_nested = fresh_work.join(".libra").join("nested");
    let fresh_out = run_libra_command(
        &[
            "init",
            "--separate-git-dir",
            fresh_nested.to_str().unwrap(),
            fresh_work.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert!(
        !fresh_out.status.success(),
        "fresh init with nested --separate-git-dir must fail"
    );
    assert!(
        !fresh_nested.exists(),
        "nested target must not be created on rejected fresh init"
    );

    // 2. Reinit relocation of an existing repo into `<work>/.libra/nested` must
    // fail cleanly before any recursive copy and preserve the original `.libra`.
    let existing_work = temp_root.path().join("existing-work");
    init_repo_via_cli(&existing_work);
    let nested_in_existing = existing_work.join(".libra").join("nested");
    let reinit_out = run_libra_command(
        &[
            "init",
            "--separate-git-dir",
            nested_in_existing.to_str().unwrap(),
            existing_work.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert!(
        !reinit_out.status.success(),
        "reinit with nested --separate-git-dir <work>/.libra/nested must fail"
    );
    let stderr = String::from_utf8_lossy(&reinit_out.stderr);
    assert!(
        stderr.contains("nested inside") || stderr.contains("separate-git-dir"),
        "expected nested separate-git-dir diagnostic, got: {stderr}"
    );
    assert!(
        !nested_in_existing.exists(),
        "nested dir must not be created inside .libra"
    );
    assert!(
        existing_work.join(".libra").is_dir(),
        "existing .libra directory must remain intact after rejected relocation"
    );

    // 3. Reinit relocation through a symlink pointing into `.libra` must also be rejected.
    #[cfg(unix)]
    {
        let symlink_alias = temp_root.path().join("libra-alias");
        std::os::unix::fs::symlink(existing_work.join(".libra"), &symlink_alias).unwrap();
        let via_alias = symlink_alias.join("nested-via-symlink");
        let alias_out = run_libra_command(
            &[
                "init",
                "--separate-git-dir",
                via_alias.to_str().unwrap(),
                existing_work.to_str().unwrap(),
            ],
            temp_root.path(),
        );
        assert!(
            !alias_out.status.success(),
            "reinit with symlink-nested --separate-git-dir must fail"
        );
        assert!(!existing_work.join(".libra/nested-via-symlink").exists());
    }

    // 4. Reinit relocation of an existing separate-git-dir repo into `<sep>/nested` must fail.
    let sep_work = temp_root.path().join("sep-work");
    let sep_meta = temp_root.path().join("sep-meta");
    assert_cli_success(
        &run_libra_command(
            &[
                "init",
                "--separate-git-dir",
                sep_meta.to_str().unwrap(),
                sep_work.to_str().unwrap(),
            ],
            temp_root.path(),
        ),
        "init with initial separate-git-dir",
    );
    let nested_in_sep = sep_meta.join("nested");
    let sep_reinit_out = run_libra_command(
        &[
            "init",
            "--separate-git-dir",
            nested_in_sep.to_str().unwrap(),
            sep_work.to_str().unwrap(),
        ],
        temp_root.path(),
    );
    assert!(
        !sep_reinit_out.status.success(),
        "reinit relocating <sep> into <sep>/nested must fail"
    );
    assert!(
        !nested_in_sep.exists(),
        "<sep>/nested must not be created on rejected relocation"
    );
}
