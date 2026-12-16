//! Regression coverage for Windows index-key normalization across the commands
//! that cross the native-worktree / canonical-index-key boundary.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use serde_json::Value;
use tempfile::{TempDir, tempdir};

struct TestRepo {
    _temp: TempDir,
    repo: PathBuf,
    home: PathBuf,
    config_home: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
    tmp: PathBuf,
    main_branch: String,
}

impl TestRepo {
    fn new() -> Self {
        let temp = tempdir().expect("create test tempdir");
        let root = temp.path().to_path_buf();
        let repo = root.join("repo");
        let home = root.join("home");
        let config_home = home.join(".config");
        let global_db = home.join(".libra").join("config.db");
        let system_db = home.join(".libra").join("system-config.db");
        let tmp = root.join("tmp");
        fs::create_dir_all(&repo).expect("create repo directory");
        fs::create_dir_all(&config_home).expect("create isolated config home");
        fs::create_dir_all(home.join(".libra")).expect("create isolated libra home");
        fs::create_dir_all(&tmp).expect("create isolated temp directory");

        let fixture = Self {
            _temp: temp,
            repo,
            home,
            config_home,
            global_db,
            system_db,
            tmp,
            main_branch: String::new(),
        };
        fixture.success(&fixture.repo, &["init", "--vault", "false"]);
        fixture.success(
            &fixture.repo,
            &["config", "user.name", "Windows Index Test"],
        );
        fixture.success(
            &fixture.repo,
            &["config", "user.email", "windows-index@example.invalid"],
        );
        let branch = fixture.success(&fixture.repo, &["symbolic-ref", "--short", "HEAD"]);
        let main_branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
        assert!(!main_branch.is_empty(), "init must establish a branch");
        Self {
            main_branch,
            ..fixture
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("TMPDIR", &self.tmp)
            .env("TEMP", &self.tmp)
            .env("TMP", &self.tmp)
            .env("LIBRA_TEST", "1")
            .env("LIBRA_NO_AUTO_MAINTENANCE", "1")
            .env("LANG", "C")
            .env("LC_ALL", "C");
        #[cfg(windows)]
        {
            if let Some(system_root) = std::env::var_os("SystemRoot") {
                command.env("SystemRoot", system_root);
            }
            if let Some(windir) = std::env::var_os("WINDIR") {
                command.env("WINDIR", windir);
            }
        }
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args)
            .output()
            .expect("execute libra integration binary")
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            output.status.success(),
            "libra {args:?} failed: status={:?}\nstdout={}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    #[cfg(windows)]
    fn failure(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert!(
            !output.status.success(),
            "libra {args:?} unexpectedly succeeded:\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn write(&self, rel: &str, content: &str) {
        let path = self.repo.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent directory");
        }
        fs::write(path, content).expect("write worktree fixture");
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.repo.join(rel)).expect("read worktree fixture")
    }

    fn stage_all(&self) {
        self.success(&self.repo, &["add", "."]);
    }

    fn commit(&self, message: &str) {
        self.success(&self.repo, &["commit", "-m", message, "--no-verify"]);
    }

    fn commit_all(&self, message: &str) {
        self.stage_all();
        self.commit(message);
    }

    fn ls_files(&self) -> Vec<String> {
        let output = self.success(&self.repo, &["ls-files"]);
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::to_string)
            .filter(|line| !line.is_empty())
            .collect()
    }
}

#[cfg(windows)]
fn directory_entry_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .expect("read directory entries")
        .map(|entry| {
            entry
                .expect("read directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

#[test]
fn clean_preserves_tracked_subdir_file_and_removes_untracked_file() {
    let repo = TestRepo::new();
    repo.write("src/main.rs", "fn main() {}\n");
    repo.commit_all("base");
    repo.write("src/untracked.txt", "temporary\n");

    repo.success(&repo.repo, &["clean", "-fd"]);

    assert_eq!(repo.read("src/main.rs"), "fn main() {}\n");
    assert!(!repo.repo.join("src/untracked.txt").exists());
}

#[test]
fn stash_roundtrip_preserves_subdirectory_and_root_edits() {
    let repo = TestRepo::new();
    repo.write("sub/a.txt", "base subdir\n");
    repo.write("root.txt", "base root\n");
    repo.commit_all("base");

    repo.write("sub/a.txt", "edited subdir\n");
    repo.write("root.txt", "edited root\n");
    repo.success(&repo.repo, &["stash", "push"]);
    assert_eq!(repo.read("sub/a.txt"), "base subdir\n");
    assert_eq!(repo.read("root.txt"), "base root\n");

    repo.success(&repo.repo, &["stash", "pop"]);
    assert_eq!(repo.read("sub/a.txt"), "edited subdir\n");
    assert_eq!(repo.read("root.txt"), "edited root\n");
}

#[test]
fn switch_and_force_switch_succeed_across_subdirectory_changes() {
    let repo = TestRepo::new();
    let main_branch = repo.main_branch.clone();
    repo.write("src/app.txt", "main base\n");
    repo.commit_all("main base");

    repo.success(&repo.repo, &["switch", "-c", "feat"]);
    repo.write("src/app.txt", "feat branch\n");
    repo.commit_all("feat app");

    repo.success(&repo.repo, &["switch", &main_branch]);
    repo.write("src/app.txt", "main update\n");
    repo.commit_all("main update");

    repo.success(&repo.repo, &["switch", "feat"]);
    assert_eq!(repo.read("src/app.txt"), "feat branch\n");

    repo.success(&repo.repo, &["switch", &main_branch]);
    repo.write("src/app.txt", "dirty local edit\n");
    repo.success(&repo.repo, &["switch", "-f", "feat"]);
    assert_eq!(repo.read("src/app.txt"), "feat branch\n");
}

#[test]
fn rm_removes_clean_tracked_subdirectory_file() {
    let repo = TestRepo::new();
    repo.write("src/main.rs", "fn main() {}\n");
    repo.commit_all("base");

    repo.success(&repo.repo, &["rm", "src/main.rs"]);

    assert!(!repo.repo.join("src/main.rs").exists());
    assert!(repo.ls_files().iter().all(|path| path != "src/main.rs"));
}

#[test]
fn mv_rekeys_subdirectory_and_root_files_with_forward_slashes() {
    let repo = TestRepo::new();
    repo.write("sub/a.txt", "sub content\n");
    repo.write("root.txt", "root content\n");
    repo.commit_all("base");

    repo.success(&repo.repo, &["mv", "sub/a.txt", "sub/b.txt"]);
    assert!(!repo.repo.join("sub/a.txt").exists());
    assert_eq!(repo.read("sub/b.txt"), "sub content\n");
    let listed = repo.ls_files();
    assert!(listed.iter().any(|path| path == "sub/b.txt"), "{listed:?}");
    assert!(listed.iter().all(|path| path != "sub/a.txt"), "{listed:?}");

    repo.success(&repo.repo, &["mv", "root.txt", "sub/root.txt"]);
    assert!(!repo.repo.join("root.txt").exists());
    assert_eq!(repo.read("sub/root.txt"), "root content\n");
    let listed = repo.ls_files();
    assert!(
        listed.iter().any(|path| path == "sub/root.txt"),
        "{listed:?}"
    );
    assert!(listed.iter().all(|path| !path.contains('\\')), "{listed:?}");
}

#[cfg(windows)]
#[test]
fn windows_case_only_mv_rekeys_index_and_ntfs_directory_entries() {
    let repo = TestRepo::new();
    repo.write("PartA.txt", "root case content\n");
    repo.write("Sub/PartB.txt", "subdir case content\n");
    repo.commit_all("base");

    repo.success(&repo.repo, &["mv", "PartA.txt", "parta.txt"]);
    assert_eq!(repo.read("parta.txt"), "root case content\n");
    let root_names = directory_entry_names(&repo.repo);
    assert!(
        root_names.iter().any(|name| name == "parta.txt"),
        "{root_names:?}"
    );
    assert!(
        !root_names.iter().any(|name| name == "PartA.txt"),
        "{root_names:?}"
    );

    repo.success(&repo.repo, &["mv", "Sub/PartB.txt", "Sub/partb.txt"]);
    assert_eq!(repo.read("Sub/partb.txt"), "subdir case content\n");
    let sub_names = directory_entry_names(&repo.repo.join("Sub"));
    assert!(
        sub_names.iter().any(|name| name == "partb.txt"),
        "{sub_names:?}"
    );
    assert!(
        !sub_names.iter().any(|name| name == "PartB.txt"),
        "{sub_names:?}"
    );

    let listed = repo.ls_files();
    assert!(listed.iter().any(|path| path == "parta.txt"), "{listed:?}");
    assert!(
        listed.iter().any(|path| path == "Sub/partb.txt"),
        "{listed:?}"
    );
    assert!(listed.iter().all(|path| !path.contains('\\')), "{listed:?}");

    repo.success(&repo.repo, &["mv", "Sub", "sub"]);
    let root_names = directory_entry_names(&repo.repo);
    assert!(
        root_names.iter().any(|name| name == "sub"),
        "{root_names:?}"
    );
    assert!(
        !root_names.iter().any(|name| name == "Sub"),
        "{root_names:?}"
    );
    let sub_names = directory_entry_names(&repo.repo.join("sub"));
    assert!(
        sub_names.iter().any(|name| name == "partb.txt"),
        "{sub_names:?}"
    );
    let listed = repo.ls_files();
    assert!(
        listed.iter().any(|path| path == "sub/partb.txt"),
        "{listed:?}"
    );
    assert!(listed.iter().all(|path| !path.contains('\\')), "{listed:?}");
}

#[cfg(windows)]
#[test]
fn windows_switch_refuses_casefold_untracked_overwrite() {
    let repo = TestRepo::new();
    let main_branch = repo.main_branch.clone();
    repo.write("base.txt", "base\n");
    repo.commit_all("base");

    repo.success(&repo.repo, &["switch", "-c", "feat"]);
    repo.write("readme.md", "tracked feat readme\n");
    repo.commit_all("feat adds readme");
    repo.success(&repo.repo, &["switch", &main_branch]);

    repo.write("Readme.md", "untracked keep me\n");
    let plain = repo.failure(&repo.repo, &["switch", "feat"]);
    let plain_err = String::from_utf8_lossy(&plain.stderr).to_ascii_lowercase();
    assert!(
        plain_err.contains("untracked working tree file would be overwritten by switch"),
        "unexpected switch refusal: {plain_err}"
    );
    let names = directory_entry_names(&repo.repo);
    assert!(names.iter().any(|name| name == "Readme.md"), "{names:?}");
    assert!(!names.iter().any(|name| name == "readme.md"), "{names:?}");
    assert_eq!(repo.read("Readme.md"), "untracked keep me\n");

    let forced = repo.failure(&repo.repo, &["switch", "-f", "feat"]);
    let forced_err = String::from_utf8_lossy(&forced.stderr).to_ascii_lowercase();
    assert!(
        forced_err.contains("untracked working tree file would be overwritten by switch"),
        "unexpected forced-switch refusal: {forced_err}"
    );
    let names = directory_entry_names(&repo.repo);
    assert!(names.iter().any(|name| name == "Readme.md"), "{names:?}");
    assert!(!names.iter().any(|name| name == "readme.md"), "{names:?}");
    assert_eq!(repo.read("Readme.md"), "untracked keep me\n");
}

#[cfg(windows)]
#[test]
fn windows_merge_refuses_casefold_untracked_overwrite() {
    let repo = TestRepo::new();
    let main_branch = repo.main_branch.clone();
    repo.write("base.txt", "base\n");
    repo.commit_all("base");

    repo.success(&repo.repo, &["switch", "-c", "feat"]);
    repo.write("readme.md", "tracked feat readme\n");
    repo.commit_all("feat adds readme");
    repo.success(&repo.repo, &["switch", &main_branch]);

    repo.write("Readme.md", "untracked keep me\n");
    let merge = repo.failure(&repo.repo, &["merge", "--no-edit", "feat"]);
    let err = String::from_utf8_lossy(&merge.stderr).to_ascii_lowercase();
    assert!(
        err.contains("untracked") && err.contains("overwritten"),
        "unexpected merge refusal: {err}"
    );
    let names = directory_entry_names(&repo.repo);
    assert!(names.iter().any(|name| name == "Readme.md"), "{names:?}");
    assert!(!names.iter().any(|name| name == "readme.md"), "{names:?}");
    assert_eq!(repo.read("Readme.md"), "untracked keep me\n");
}

#[cfg(windows)]
#[test]
fn windows_add_with_backslash_path_stages_subdirectory_deletion() {
    let repo = TestRepo::new();
    repo.write("sub/deleted.txt", "delete me\n");
    repo.commit_all("base");
    fs::remove_file(repo.repo.join("sub/deleted.txt")).expect("delete worktree file");

    repo.success(&repo.repo, &["add", r"sub\deleted.txt"]);

    assert!(repo.ls_files().iter().all(|path| path != "sub/deleted.txt"));
    let status = repo.success(&repo.repo, &["status", "--porcelain"]);
    let status = String::from_utf8_lossy(&status.stdout);
    assert!(status.contains("D  sub/deleted.txt"), "{status:?}");
}

#[test]
fn restore_staged_and_worktree_restores_subdirectory_file() {
    let repo = TestRepo::new();
    repo.write("src/a.txt", "committed\n");
    repo.commit_all("base");
    repo.write("src/a.txt", "staged edit\n");
    repo.success(&repo.repo, &["add", "src/a.txt"]);
    repo.write("src/a.txt", "worktree edit\n");

    repo.success(
        &repo.repo,
        &["restore", "--staged", "--worktree", "src/a.txt"],
    );

    assert_eq!(repo.read("src/a.txt"), "committed\n");
    let status = repo.success(&repo.repo, &["status", "--porcelain"]);
    assert!(
        String::from_utf8_lossy(&status.stdout).trim().is_empty(),
        "restore must leave the path clean: {}",
        String::from_utf8_lossy(&status.stdout)
    );
}

#[test]
fn status_formats_emit_forward_slash_subdirectory_paths() {
    let repo = TestRepo::new();
    repo.write("sub/dir/a.txt", "base\n");
    repo.commit_all("base");
    repo.write("sub/dir/a.txt", "changed\n");

    let plain = repo.success(&repo.repo, &["status"]);
    let plain = String::from_utf8_lossy(&plain.stdout);
    assert!(plain.contains("sub/dir/a.txt"), "{plain:?}");
    assert!(!plain.contains(r"sub\dir\a.txt"), "{plain:?}");

    let short = repo.success(&repo.repo, &["status", "--short"]);
    let short = String::from_utf8_lossy(&short.stdout);
    assert!(short.contains("sub/dir/a.txt"), "{short:?}");
    assert!(!short.contains(r"sub\dir\a.txt"), "{short:?}");

    let porcelain = repo.success(&repo.repo, &["status", "--porcelain"]);
    let porcelain = String::from_utf8_lossy(&porcelain.stdout);
    assert!(porcelain.contains("sub/dir/a.txt"), "{porcelain:?}");
    assert!(!porcelain.contains(r"sub\dir\a.txt"), "{porcelain:?}");

    let raw = repo.success(&repo.repo, &["status", "-z"]);
    let raw = String::from_utf8_lossy(&raw.stdout);
    assert!(raw.contains("sub/dir/a.txt"), "{raw:?}");
    assert!(!raw.contains(r"sub\dir\a.txt"), "{raw:?}");

    let json = repo.success(&repo.repo, &["--json", "status"]);
    let json: Value = serde_json::from_slice(&json.stdout).expect("parse --json status");
    let modified = json["data"]["unstaged"]["modified"]
        .as_array()
        .expect("unstaged.modified array");
    assert!(
        modified
            .iter()
            .any(|path| path.as_str() == Some("sub/dir/a.txt")),
        "unexpected JSON: {json}"
    );
    let json_text = json.to_string();
    assert!(!json_text.contains(r"sub\dir\a.txt"), "{json_text}");
}
