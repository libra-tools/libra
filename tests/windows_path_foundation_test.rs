//! Windows path foundation regressions for PR-1A.
//!
//! **Layer:** L1 deterministic (tempdirs + isolated HOME/USERPROFILE; no network).
//! These tests exercise the compiled `libra` binary across Windows path,
//! managed-worktree, clone-destination, and ignore semantics.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use libra::{command::commit::LIBRA_NO_AUTO_MAINTENANCE_ENV, utils::pager::LIBRA_TEST_ENV};
use tempfile::tempdir;

const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

struct TestEnv {
    root: tempfile::TempDir,
    home: PathBuf,
}

impl TestEnv {
    fn new() -> Self {
        let root = tempdir().expect("create integration fixture root");
        let home = root.path().join("home");
        fs::create_dir_all(home.join(".config")).expect("create isolated HOME");
        Self { root, home }
    }

    fn path(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.root.path().join(relative)
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let config_home = self.home.join(".config");
        let global_db = self.home.join(".libra").join("config.db");
        let system_db = self.home.join(".libra").join("system-config.db");
        fs::create_dir_all(&config_home).expect("create isolated config directory");

        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &system_db)
            .env("LANG", "C")
            .env("LC_ALL", "C")
            .env(LIBRA_TEST_ENV, "1")
            .env(LIBRA_NO_AUTO_MAINTENANCE_ENV, "1")
            .env_remove("LIBRA_HOME")
            .stdin(Stdio::null());
        command.output().expect("run libra binary")
    }
}

fn stdout_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_text(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn output_details(output: &Output) -> String {
    format!(
        "status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        stdout_text(output),
        stderr_text(output)
    )
}

fn assert_success(output: &Output, context: &str) {
    assert!(
        output.status.success(),
        "{context} failed\n{}",
        output_details(output)
    );
}

fn init_repo(env: &TestEnv, repo: &Path) {
    fs::create_dir_all(repo).expect("create repository directory");
    assert_success(&env.run(repo, &["init", "--vault", "false"]), "libra init");
    assert_success(
        &env.run(repo, &["config", "user.name", "Path Foundation Test"]),
        "configure user.name",
    );
    assert_success(
        &env.run(
            repo,
            &["config", "user.email", "path-foundation@example.com"],
        ),
        "configure user.email",
    );
}

fn add_and_commit(env: &TestEnv, repo: &Path, message: &str, paths: &[&str]) {
    for path in paths {
        assert_success(&env.run(repo, &["add", path]), &format!("add {path}"));
    }
    assert_success(
        &env.run(repo, &["commit", "-m", message, "--no-verify"]),
        &format!("commit {message:?}"),
    );
}

#[test]
fn init_hides_metadata_dir_without_verbatim_path_leaks() {
    let env = TestEnv::new();
    let repo = env.path("init-repo");
    fs::create_dir_all(&repo).expect("create repo directory");

    let output = env.run(&repo, &["init", "--vault", "false"]);
    let stdout = stdout_text(&output);
    let stderr = stderr_text(&output);
    assert_success(&output, "libra init");

    // Two backslashes, question mark, backslash: the Windows verbatim prefix.
    const VERBATIM_PREFIX: &str = "\\\\?\\";
    assert!(
        !stdout.contains("File not found") && !stdout.contains(VERBATIM_PREFIX),
        "init stdout must not leak attrib/verbatim-path diagnostics: {stdout}"
    );
    assert!(
        !stderr.contains("File not found") && !stderr.contains(VERBATIM_PREFIX),
        "init stderr must not leak attrib/verbatim-path diagnostics: {stderr}"
    );
    assert!(
        repo.join(".libra").is_dir(),
        "init must create the .libra metadata directory"
    );

    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        let attributes = fs::metadata(repo.join(".libra"))
            .expect("stat .libra")
            .file_attributes();
        assert_ne!(
            attributes & FILE_ATTRIBUTE_HIDDEN,
            0,
            "init must mark .libra hidden with native Win32 attributes"
        );
    }
}

#[test]
fn managed_worktree_status_clean_scope_and_self_remove() {
    let env = TestEnv::new();
    let main = env.path("worktree-main");
    init_repo(&env, &main);
    fs::write(main.join("a.txt"), "tracked\n").expect("write a.txt");
    add_and_commit(&env, &main, "base", &["a.txt"]);

    assert_success(
        &env.run(&main, &["worktree", "add", "feat"]),
        "worktree add feat",
    );
    let linked = main
        .join(".libra")
        .join("worktree")
        .join("linked")
        .join("feat");
    assert!(
        linked.join("a.txt").is_file(),
        "managed worktree should materialize the committed file at {}",
        linked.display()
    );

    let status = env.run(&linked, &["status", "a.txt"]);
    assert_success(&status, "status a.txt inside managed worktree");

    let subdir = linked.join("subdir");
    fs::create_dir_all(&subdir).expect("create worktree subdirectory");
    fs::write(subdir.join("inside-untracked.txt"), "inside\n").expect("write inside file");
    fs::write(linked.join("root-untracked.txt"), "root\n").expect("write root file");

    let clean = env.run(&subdir, &["clean", "-fdn"]);
    assert_success(&clean, "clean -fdn inside managed-worktree subdirectory");
    let clean_stdout = stdout_text(&clean);
    assert!(
        clean_stdout.contains("inside-untracked.txt"),
        "clean in a subdirectory should list its own candidate: {clean_stdout}"
    );
    assert!(
        !clean_stdout.contains("root-untracked.txt"),
        "clean in a subdirectory must not escape to the worktree root: {clean_stdout}"
    );
    assert!(subdir.join("inside-untracked.txt").is_file());
    assert!(linked.join("root-untracked.txt").is_file());

    fs::remove_file(subdir.join("inside-untracked.txt")).expect("remove inside file");
    fs::remove_file(linked.join("root-untracked.txt")).expect("remove root file");
    fs::remove_dir(&subdir).expect("remove empty subdirectory");

    let remove = env.run(&linked, &["worktree", "remove", "feat", "--delete-dir"]);
    assert_success(
        &remove,
        "worktree remove feat --delete-dir from inside feat",
    );
    assert!(
        !linked.exists(),
        "removing the worktree from inside itself must delete {}",
        linked.display()
    );
}

#[cfg(windows)]
#[test]
fn clone_windows_backslash_source_infers_basename_destination() {
    let env = TestEnv::new();
    let source = env.path("source-repo");
    init_repo(&env, &source);
    fs::write(source.join("a.txt"), "tracked\n").expect("write a.txt");
    add_and_commit(&env, &source, "base", &["a.txt"]);

    let clone_cwd = env.path("clone-parent");
    fs::create_dir_all(&clone_cwd).expect("create clone parent");
    let source_arg = source.to_string_lossy().replace('/', "\\");
    assert!(
        source_arg.contains('\\'),
        "fixture should pass a Windows-backslash source path: {source_arg}"
    );

    let clone = env.run(&clone_cwd, &["clone", &source_arg]);
    assert_success(&clone, "clone Windows-backslash path without destination");

    let destination = clone_cwd.join("source-repo");
    assert!(
        destination.join("a.txt").is_file(),
        "clone should infer ./source-repo from the Windows path basename; cwd entries: {:?}",
        fs::read_dir(&clone_cwd)
            .map(|entries| entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>())
            .unwrap_or_default()
    );
    assert!(
        destination.join(".libra").exists(),
        "clone destination should contain Libra metadata"
    );
}

#[test]
fn libraignore_bom_and_parent_negation_agree_between_status_and_check_ignore() {
    let env = TestEnv::new();
    let repo = env.path("ignore-negation-repo");
    init_repo(&env, &repo);

    let mut ignore = UTF8_BOM.to_vec();
    ignore.extend_from_slice(b"build/\n!build/keep.txt\n");
    fs::write(repo.join(".libraignore"), ignore).expect("write BOM .libraignore");
    add_and_commit(&env, &repo, "ignore rules", &[".libraignore"]);

    fs::create_dir_all(repo.join("build")).expect("create build dir");
    fs::write(repo.join("build/out.bin"), "ignored\n").expect("write build/out.bin");
    fs::write(repo.join("build/keep.txt"), "ignored\n").expect("write build/keep.txt");
    fs::write(repo.join("visible.txt"), "visible\n").expect("write visible.txt");

    let status = env.run(&repo, &["status", "--porcelain", "--untracked-files=all"]);
    assert_success(&status, "status with BOM .libraignore");
    let status_stdout = stdout_text(&status);
    assert!(
        status_stdout.contains("visible.txt"),
        "non-ignored file must remain in status: {status_stdout}"
    );
    assert!(
        !status_stdout.contains("out.bin") && !status_stdout.contains("keep.txt"),
        "ignored files under build/ must not appear in status: {status_stdout}"
    );
    assert!(
        !status_stdout
            .lines()
            .any(|line| line.starts_with("??") && line.to_ascii_lowercase().contains("build")),
        "an ignored build tree must not appear as an untracked directory: {status_stdout}"
    );

    let verbose = env.run(&repo, &["check-ignore", "-v", "build/out.bin"]);
    assert_eq!(
        verbose.status.code(),
        Some(0),
        "check-ignore -v build/out.bin must report ignored\n{}",
        output_details(&verbose)
    );
    let verbose_stdout = stdout_text(&verbose);
    assert!(
        verbose_stdout.contains(".libraignore:1:build/"),
        "the BOM must be stripped so line 1 attributes build/: {verbose_stdout}"
    );

    for path in ["build/out.bin", "build/keep.txt"] {
        let check = env.run(&repo, &["check-ignore", path]);
        assert_eq!(
            check.status.code(),
            Some(0),
            "check-ignore {path} must agree with status that the path is ignored\n{}",
            output_details(&check)
        );
        assert_eq!(
            stdout_text(&check).trim(),
            path,
            "check-ignore should echo the requested path"
        );
    }

    let visible = env.run(&repo, &["check-ignore", "visible.txt"]);
    assert_eq!(
        visible.status.code(),
        Some(1),
        "visible.txt must not be reported as ignored\n{}",
        output_details(&visible)
    );
}

#[cfg(windows)]
#[test]
fn libraignore_matches_case_variant_directory_on_ntfs() {
    let env = TestEnv::new();
    let repo = env.path("ignore-case-repo");
    init_repo(&env, &repo);

    let mut ignore = UTF8_BOM.to_vec();
    ignore.extend_from_slice(b"build/\n");
    fs::write(repo.join(".libraignore"), ignore).expect("write BOM .libraignore");
    fs::create_dir_all(repo.join("BUILD")).expect("create BUILD dir");
    fs::write(repo.join("BUILD/out.bin"), "ignored\n").expect("write BUILD/out.bin");

    let status = env.run(&repo, &["status", "--porcelain", "--untracked-files=all"]);
    assert_success(&status, "status with case-variant ignored directory");
    let status_stdout = stdout_text(&status);
    assert!(
        !status_stdout.to_ascii_lowercase().contains("build"),
        "build/ must match BUILD/out.bin case-insensitively and keep it out of status: {status_stdout}"
    );

    let check = env.run(&repo, &["check-ignore", "BUILD/out.bin"]);
    assert_eq!(
        check.status.code(),
        Some(0),
        "check-ignore must match BUILD/out.bin against build/\n{}",
        output_details(&check)
    );
    assert_eq!(stdout_text(&check).trim(), "BUILD/out.bin");
}

#[test]
fn force_added_tracked_subdir_file_is_not_ignored() {
    let env = TestEnv::new();
    let repo = env.path("ignore-tracked-repo");
    init_repo(&env, &repo);

    let mut ignore = UTF8_BOM.to_vec();
    ignore.extend_from_slice(b"build/\n");
    fs::write(repo.join(".libraignore"), ignore).expect("write BOM .libraignore");
    fs::create_dir_all(repo.join("build")).expect("create build dir");
    fs::write(repo.join("build/tracked.txt"), "v1\n").expect("write tracked file");

    assert_success(
        &env.run(&repo, &["add", ".libraignore"]),
        "add .libraignore",
    );
    assert_success(
        &env.run(&repo, &["add", "-f", "build/tracked.txt"]),
        "force-add ignored subdirectory file",
    );
    assert_success(
        &env.run(
            &repo,
            &["commit", "-m", "track ignored file", "--no-verify"],
        ),
        "commit force-added file",
    );

    fs::write(repo.join("build/tracked.txt"), "v2\n").expect("modify tracked file");
    let status = env.run(&repo, &["status", "--porcelain", "--untracked-files=all"]);
    assert_success(&status, "status with modified tracked file in ignored dir");
    let status_stdout = stdout_text(&status);
    assert!(
        status_stdout
            .lines()
            .any(|line| line.contains("tracked.txt") && line.contains('M')),
        "the force-added tracked subdirectory file must remain visible as modified: {status_stdout}"
    );

    let tracked = env.run(&repo, &["check-ignore", "build/tracked.txt"]);
    assert_eq!(
        tracked.status.code(),
        Some(1),
        "a tracked subdirectory file must not be reported as ignored by default\n{}",
        output_details(&tracked)
    );
    let raw = env.run(&repo, &["check-ignore", "--no-index", "build/tracked.txt"]);
    assert_eq!(
        raw.status.code(),
        Some(0),
        "--no-index should still report the raw build/ pattern match\n{}",
        output_details(&raw)
    );
}
