//! `init --shared` safety and config persistence contracts for plan-20260708 P0-10.

#[path = "../helpers/gc14.rs"]
mod gc14;

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::{TempDir, tempdir};

struct CliFixture {
    _temp: TempDir,
    root: PathBuf,
    env: gc14::Gc14TestEnv,
    repo: PathBuf,
}

impl CliFixture {
    fn new() -> Self {
        let temp = tempdir().expect("create tempdir");
        let root = temp.path().to_path_buf();
        let repo = root.join("repo");
        Self {
            _temp: temp,
            root,
            env: gc14::Gc14TestEnv::new().expect("create isolated CLI identity"),
            repo,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        self.env.command(cwd, args)
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args).output().expect("spawn libra")
    }

    fn success(&self, cwd: &Path, args: &[&str]) -> Output {
        let output = self.run(cwd, args);
        assert_success(args, &output);
        output
    }

    fn init_with_shared(&self, mode: &str) {
        let shared = format!("--shared={mode}");
        self.success(
            &self.root,
            &["init", &shared, self.repo.to_str().expect("utf8 repo")],
        );
    }

    fn shared_repository_config(&self) -> String {
        stdout_trim(&self.success(&self.repo, &["config", "get", "core.sharedRepository"]))
    }
}

fn assert_success(args: &[&str], output: &Output) {
    assert!(
        output.status.success(),
        "{} failed\nstdout:\n{}\nstderr:\n{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn stdout_trim(output: &Output) -> String {
    String::from_utf8(output.stdout.clone())
        .expect("stdout is utf8")
        .trim()
        .to_string()
}

#[test]
fn init_accepts_numeric_shared_mode_without_traversal_bits() {
    let fixture = CliFixture::new();
    fs::create_dir_all(&fixture.repo).expect("create target dir");

    // Git masks --shared=<octal> with 0666 and only requires owner rw
    // (0600); it does not require traverse bits. Libra matches Git here.
    fixture.success(
        &fixture.root,
        &[
            "init",
            "--shared=0660",
            fixture.repo.to_str().expect("utf8 repo"),
        ],
    );
    assert_eq!(fixture.shared_repository_config(), "0660");
    assert!(fixture.repo.join(".libra").exists());
}

#[test]
fn init_persists_directory_safe_numeric_shared_mode() {
    let fixture = CliFixture::new();
    fixture.init_with_shared("0770");

    assert_eq!(fixture.shared_repository_config(), "0660");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mode = fs::metadata(fixture.repo.join(".libra"))
            .expect("stat .libra")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o770, "numeric shared mode should apply to .libra");
    }
}

#[test]
fn init_persists_group_and_all_shared_modes() {
    let group = CliFixture::new();
    group.init_with_shared("group");
    assert_eq!(group.shared_repository_config(), "1");

    let all = CliFixture::new();
    all.init_with_shared("all");
    assert_eq!(all.shared_repository_config(), "2");
}

#[test]
fn reinit_updates_shared_repository_config() {
    let fixture = CliFixture::new();
    fixture.success(
        &fixture.root,
        &["init", fixture.repo.to_str().expect("utf8 repo")],
    );

    fixture.success(
        &fixture.root,
        &[
            "init",
            "--shared=group",
            fixture.repo.to_str().expect("utf8 repo"),
        ],
    );

    assert_eq!(fixture.shared_repository_config(), "1");
}
