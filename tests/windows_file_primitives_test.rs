//! Windows regression coverage for file primitives, SQLite handle teardown,
//! pack durability, and maintenance state isolation.
//!
//! **Layer:** L1 — deterministic, no external dependencies.
#![cfg(windows)]

use std::{
    fs,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use libra::command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV;
use serde_json::Value;
use tempfile::{TempDir, tempdir};
use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

struct IsolatedEnv {
    _root: TempDir,
    home: PathBuf,
    config_home: PathBuf,
    local_app_data: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl IsolatedEnv {
    fn new() -> Self {
        let root = tempdir().expect("create isolated test root");
        let home = root.path().join("home");
        let config_home = home.join(".config");
        let local_app_data = root.path().join("local-app-data");
        let global_db = home.join(".libra").join("config.db");
        let system_db = home.join(".libra").join("system-config.db");
        for dir in [&home, &config_home, &local_app_data] {
            fs::create_dir_all(dir).expect("create isolated user directory");
        }
        Self {
            _root: root,
            home,
            config_home,
            local_app_data,
            global_db,
            system_db,
        }
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.run_with_env(cwd, args, &[], &[])
    }

    fn run_without_home(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("LIBRA_MAINTENANCE_AGENT_DIR")
            .env_remove("LIBRA_SYNC_DATA")
            .env_remove("LIBRA_HOME")
            .env_remove("LIBRA_STORAGE_TYPE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("HOME")
            .env("USERPROFILE", &self.home)
            .env("LOCALAPPDATA", &self.local_app_data)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
            .env(LIBRA_NO_AUTO_MAINTENANCE_ENV, "1");
        command.output().expect("execute libra binary")
    }

    fn run_with_env(
        &self,
        cwd: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
        removed_env: &[&str],
    ) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_remove("LIBRA_MAINTENANCE_AGENT_DIR")
            .env_remove("LIBRA_SYNC_DATA")
            .env_remove("LIBRA_HOME")
            .env_remove("LIBRA_STORAGE_TYPE")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("LOCALAPPDATA", &self.local_app_data)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env(libra::utils::pager::LIBRA_TEST_ENV, "1")
            .env(LIBRA_NO_AUTO_MAINTENANCE_ENV, "1");
        for (key, value) in extra_env {
            command.env(key, value);
        }
        for key in removed_env {
            command.env_remove(key);
        }
        command
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home);
        command.output().expect("execute libra binary")
    }
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(env: &IsolatedEnv, repo: &Path) {
    fs::create_dir_all(repo).expect("create repository directory");
    let output = env.run(repo, &["init", "--vault", "false"]);
    assert_success(&output, "libra init --vault false");
    for args in [
        ["config", "user.name", "Windows Test"],
        ["config", "user.email", "windows-test@example.com"],
    ] {
        let output = env.run(repo, &args);
        assert_success(&output, &format!("libra {}", args.join(" ")));
    }
}

fn commit_files(env: &IsolatedEnv, repo: &Path, files: &[(&str, &str)], message: &str) {
    for (path, content) in files {
        fs::write(repo.join(path), content).expect("write fixture file");
    }
    let add = env.run(repo, &["add", "--all"]);
    assert_success(&add, "libra add --all");
    let commit = env.run(repo, &["commit", "-m", message, "--no-verify"]);
    assert_success(&commit, "libra commit");
}

fn create_branch(env: &IsolatedEnv, repo: &Path, branch: &str) {
    let output = env.run(repo, &["switch", "-c", branch]);
    assert_success(&output, &format!("libra switch -c {branch}"));
}

fn switch_branch(env: &IsolatedEnv, repo: &Path, branch: &str) {
    let output = env.run(repo, &["switch", branch]);
    assert_success(&output, &format!("libra switch {branch}"));
}

fn set_readonly(path: &Path, readonly: bool) {
    let metadata = fs::symlink_metadata(path).expect("stat read-only fixture");
    let mut permissions = metadata.permissions();
    permissions.set_readonly(readonly);
    fs::set_permissions(path, permissions).expect("set read-only fixture permission");
}

fn current_branch(env: &IsolatedEnv, repo: &Path) -> String {
    let output = env.run(repo, &["branch", "--show-current"]);
    assert_success(&output, "libra branch --show-current");
    stdout_text(&output)
}

fn loose_objects(repo: &Path) -> Vec<PathBuf> {
    let objects = repo.join(".libra").join("objects");
    let mut loose = Vec::new();
    let Ok(entries) = fs::read_dir(objects) else {
        return loose;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() != 2 || !name.chars().all(|ch| ch.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(files) = fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            loose.push(file.path());
        }
    }
    loose
}

fn pack_files(repo: &Path) -> Vec<PathBuf> {
    let pack_dir = repo.join(".libra").join("objects").join("pack");
    let Ok(entries) = fs::read_dir(pack_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .collect()
}

#[test]
fn reset_hard_restores_dirty_and_deleted_tracked_files() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("reset-repo");
    init_repo(&env, &repo);
    commit_files(
        &env,
        &repo,
        &[
            ("tracked.txt", "original tracked\n"),
            ("deleted.txt", "original deleted\n"),
        ],
        "base",
    );

    fs::write(repo.join("tracked.txt"), "dirty tracked\n").expect("dirty tracked file");
    fs::remove_file(repo.join("deleted.txt")).expect("delete tracked file");

    let output = env.run(&repo, &["reset", "--hard"]);
    assert_success(&output, "libra reset --hard");
    assert_eq!(
        fs::read_to_string(repo.join("tracked.txt")).expect("read tracked file"),
        "original tracked\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("deleted.txt")).expect("read restored deleted file"),
        "original deleted\n"
    );
}

#[test]
fn switch_replaces_read_only_file() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("switch-readonly-repo");
    init_repo(&env, &repo);
    commit_files(&env, &repo, &[("target.txt", "main\n")], "main");
    let main_branch = current_branch(&env, &repo);

    create_branch(&env, &repo, "readonly-target");
    commit_files(&env, &repo, &[("target.txt", "target\n")], "target");
    switch_branch(&env, &repo, &main_branch);

    let target = repo.join("target.txt");
    set_readonly(&target, true);
    let output = env.run(&repo, &["switch", "readonly-target"]);
    assert_success(&output, "libra switch over read-only worktree file");
    assert_eq!(
        fs::read_to_string(&target).expect("read switched file"),
        "target\n"
    );
}

#[test]
fn switch_rolls_back_head_index_and_worktree_when_target_is_locked() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("switch-locked-repo");
    init_repo(&env, &repo);
    commit_files(
        &env,
        &repo,
        &[
            ("a-changed.txt", "main a\n"),
            ("removed-in-target.txt", "main removed\n"),
            ("z-locked.txt", "main locked\n"),
        ],
        "main",
    );
    let main_branch = current_branch(&env, &repo);

    create_branch(&env, &repo, "locked-target");
    fs::write(repo.join("a-changed.txt"), "target a\n").expect("write target a");
    fs::write(repo.join("z-locked.txt"), "target locked\n").expect("write target locked");
    fs::write(repo.join("new-in-target.txt"), "target new\n").expect("write target new");
    fs::remove_file(repo.join("removed-in-target.txt")).expect("remove target file");
    let add = env.run(&repo, &["add", "--all"]);
    assert_success(&add, "add target changes");
    let commit = env.run(&repo, &["commit", "-m", "target", "--no-verify"]);
    assert_success(&commit, "commit target changes");
    switch_branch(&env, &repo, &main_branch);

    let head_before = env.run(&repo, &["symbolic-ref", "HEAD"]);
    assert_success(&head_before, "read HEAD before locked switch");
    let index_path = repo.join(".libra").join("index");
    let index_before = fs::read(&index_path).expect("snapshot index before switch");

    let locked_path = repo.join("z-locked.txt");
    let locked_handle = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(FILE_SHARE_READ)
        .open(&locked_path)
        .expect("open a readable but non-writable, non-deletable lock handle");

    let output = env.run(&repo, &["switch", "locked-target"]);
    drop(locked_handle);
    assert!(
        !output.status.success(),
        "switch must fail while the target file is locked\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    let head_after = env.run(&repo, &["symbolic-ref", "HEAD"]);
    assert_success(&head_after, "read HEAD after failed switch");
    assert_eq!(head_after.stdout, head_before.stdout, "HEAD must roll back");
    assert_eq!(
        fs::read(&index_path).expect("read index after failed switch"),
        index_before,
        "index bytes must roll back exactly"
    );
    assert_eq!(
        fs::read_to_string(repo.join("a-changed.txt")).expect("read rolled-back a file"),
        "main a\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("removed-in-target.txt"))
            .expect("removed target file must be restored"),
        "main removed\n"
    );
    assert_eq!(
        fs::read_to_string(repo.join("z-locked.txt")).expect("read locked original"),
        "main locked\n"
    );
    assert!(
        !repo.join("new-in-target.txt").exists(),
        "new target file must be removed by rollback"
    );
    assert_eq!(current_branch(&env, &repo), main_branch);
}

#[test]
fn read_only_loose_object_allows_identical_add() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("readonly-object-repo");
    init_repo(&env, &repo);
    fs::write(repo.join("identical.txt"), "immutable object payload\n").expect("write blob source");

    let oid_out = env.run(&repo, &["hash-object", "identical.txt"]);
    assert_success(&oid_out, "hash-object");
    let oid = stdout_text(&oid_out);
    let object_path = repo
        .join(".libra")
        .join("objects")
        .join(&oid[..2])
        .join(&oid[2..]);

    let write = env.run(&repo, &["hash-object", "-w", "identical.txt"]);
    assert_success(&write, "hash-object -w to create identical object");
    assert!(
        object_path.is_file(),
        "loose object must exist after hash-object -w"
    );
    set_readonly(&object_path, true);

    let write_again = env.run(&repo, &["hash-object", "-w", "identical.txt"]);
    assert_success(
        &write_again,
        "hash-object -w must not overwrite a read-only identical loose object",
    );
    let add = env.run(&repo, &["add", "identical.txt"]);
    assert_success(
        &add,
        "libra add of identical content must tolerate a read-only loose object",
    );
    let cat = env.run(&repo, &["cat-file", "-p", &oid]);
    assert_success(&cat, "cat-file immutable loose object");
    assert_eq!(stdout_text(&cat), "immutable object payload");
    assert!(
        fs::metadata(&object_path)
            .expect("stat immutable loose object")
            .permissions()
            .readonly(),
        "identical existing object must remain untouched and read-only"
    );
    set_readonly(&object_path, false);
}

#[test]
fn rm_clean_and_restore_handle_read_only_worktree_files() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("readonly-worktree-repo");
    init_repo(&env, &repo);
    commit_files(
        &env,
        &repo,
        &[
            ("remove-me.txt", "remove me\n"),
            ("restore-me.txt", "restore me\n"),
        ],
        "readonly fixtures",
    );

    fs::write(repo.join("restore-me.txt"), "dirty replacement\n").expect("dirty restore file");
    fs::write(repo.join("clean-me.tmp"), "untracked readonly\n").expect("write clean fixture");
    for name in ["remove-me.txt", "restore-me.txt", "clean-me.tmp"] {
        set_readonly(&repo.join(name), true);
    }

    let rm = env.run(&repo, &["rm", "remove-me.txt"]);
    assert_success(&rm, "libra rm read-only file");
    assert!(!repo.join("remove-me.txt").exists());

    let clean = env.run(&repo, &["clean", "-fd"]);
    assert_success(&clean, "libra clean -fd read-only file");
    assert!(!repo.join("clean-me.tmp").exists());

    let restore = env.run(&repo, &["restore", "--worktree", "restore-me.txt"]);
    assert_success(&restore, "libra restore over read-only file");
    assert_eq!(
        fs::read_to_string(repo.join("restore-me.txt")).expect("read restored file"),
        "restore me\n"
    );
}

#[test]
fn repack_and_gc_publish_durably_on_windows() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("packing-repo");
    init_repo(&env, &repo);
    commit_files(&env, &repo, &[("one.txt", "first\n")], "first");
    commit_files(&env, &repo, &[("two.txt", "second\n")], "second");
    assert!(
        !loose_objects(&repo).is_empty(),
        "fixture must contain loose objects before repack"
    );

    let repack = env.run(&repo, &["--json", "repack", "-a", "-d", "-b"]);
    assert_success(
        &repack,
        "libra repack -a -d -b must succeed only when publication is durable",
    );
    let repack_json: Value =
        serde_json::from_slice(&repack.stdout).expect("repack --json emits valid JSON");
    let data = &repack_json["data"];
    assert!(
        data["loose_removed"].as_u64().unwrap_or(0) > 0,
        "durable repack must remove packed loose objects: {}",
        String::from_utf8_lossy(&repack.stdout)
    );
    assert!(
        data["bitmap"].as_str().is_some_and(|name| !name.is_empty()),
        "repack -b must report a bitmap sidecar: {}",
        String::from_utf8_lossy(&repack.stdout)
    );
    assert!(loose_objects(&repo).is_empty());
    assert!(!pack_files(&repo).is_empty());

    commit_files(&env, &repo, &[("three.txt", "third\n")], "third");
    let gc = env.run(&repo, &["--json", "gc", "--aggressive"]);
    assert_success(&gc, "libra gc --aggressive");
    let gc_json: Value =
        serde_json::from_slice(&gc.stdout).expect("gc --json emits valid JSON envelope");
    assert_eq!(gc_json["command"], "gc");
    assert!(!pack_files(&repo).is_empty(), "gc must publish a pack");
    assert!(
        loose_objects(&repo).is_empty(),
        "gc must remove loose copies after durable pack publication"
    );
}

#[test]
fn sync_data_switch_orphan_succeeds_on_windows() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("sync-orphan-repo");
    init_repo(&env, &repo);
    commit_files(&env, &repo, &[("tracked.txt", "tracked\n")], "base");

    let output = env.run(&repo, &["--sync-data", "switch", "--orphan", "gh-pages"]);
    assert_success(&output, "libra --sync-data switch --orphan gh-pages");
    assert_eq!(current_branch(&env, &repo), "gh-pages");
    assert!(
        !repo.join("tracked.txt").exists(),
        "switch --orphan must remove tracked worktree files"
    );
}

#[test]
fn clone_separate_git_dir_succeeds_without_database_sharing_violation() {
    let env = IsolatedEnv::new();
    let root = env._root.path();
    let source = root.join("clone-source");
    init_repo(&env, &source);
    commit_files(&env, &source, &[("tracked.txt", "clone payload\n")], "base");

    let git_dir = root.join("separate-metadata");
    let destination = root.join("separate-worktree");
    let git_dir_arg = git_dir.to_str().expect("git dir path is UTF-8");
    let source_arg = source.to_str().expect("source path is UTF-8");
    let destination_arg = destination.to_str().expect("destination path is UTF-8");
    let output = env.run(
        root,
        &[
            "clone",
            "--separate-git-dir",
            git_dir_arg,
            source_arg,
            destination_arg,
        ],
    );
    let rendered = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_success(&output, "libra clone --separate-git-dir");
    assert!(
        !rendered.contains("os error 32")
            && !rendered.to_ascii_lowercase().contains("sharing violation"),
        "clone must not leave SQLite handles open during relocation:\n{rendered}"
    );
    let pointer = fs::read_to_string(destination.join(".libra")).expect("read gitdir pointer");
    assert!(pointer.trim_start().starts_with("gitdir:"), "{pointer}");
    assert!(
        git_dir.join("libra.db").is_file() || git_dir.join("redb").is_dir(),
        "relocated metadata must contain its repository database"
    );
    assert!(
        git_dir.join("vault.db").is_file(),
        "deferred vault initialization must create vault.db in the relocated metadata"
    );
    assert_eq!(
        fs::read_to_string(destination.join("tracked.txt")).expect("read clone worktree"),
        "clone payload\n"
    );
    let status = env.run(&destination, &["status", "--porcelain"]);
    assert_success(&status, "libra status in separate-git-dir clone");
}

#[test]
fn maintenance_start_without_home_never_writes_config_into_worktree() {
    let env = IsolatedEnv::new();
    let repo = env._root.path().join("maintenance-repo");
    init_repo(&env, &repo);

    let output = env.run_without_home(&repo, &["maintenance", "start"]);
    assert_success(&output, "libra maintenance start without HOME");

    assert!(
        !repo.join(".config").exists(),
        "maintenance start must never create a relative .config directory in the worktree"
    );
    let scheduler_dir = env.home.join(".config").join("libra").join("scheduler");
    let entries = fs::read_dir(&scheduler_dir)
        .expect("scheduler entry must be written under the isolated USERPROFILE")
        .flatten()
        .collect::<Vec<_>>();
    assert!(
        entries
            .iter()
            .any(|entry| entry.path().extension().is_some_and(|ext| ext == "cron")),
        "expected a scheduler entry under {}, found {entries:?}",
        scheduler_dir.display()
    );
    let status = env.run(&repo, &["status", "--porcelain"]);
    assert_success(&status, "libra status after maintenance start");
    let status_text = String::from_utf8_lossy(&status.stdout);
    assert!(
        !status_text.lines().any(|line| line.contains(".config/")),
        "worktree status must not report scheduler config pollution: {status_text}"
    );
}
