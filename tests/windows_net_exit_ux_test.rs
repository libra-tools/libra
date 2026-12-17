//! Windows networking, exit-code parity, and terminal UX regressions
//! (issues #1147, #1154, #1155).
//!
//! Every case drives the real CLI in an isolated home/config directory and
//! uses only local filesystem or refused loopback connections.

use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Output},
};

use tempfile::TempDir;

const TEST_CA_PEM: &str = concat!(
    "-----BEGIN CERTIFICATE-----\n",
    "MIIBtjCCAVugAwIBAgITBmyf1XSXNmY/Owua2eiedgPySjAKBggqhkjOPQQDAjA5\n",
    "MQswCQYDVQQGEwJVUzEPMA0GA1UEChMGQW1hem9uMRkwFwYDVQQDExBBbWF6b24g\n",
    "Um9vdCBDQSAzMB4XDTE1MDUyNjAwMDAwMFoXDTQwMDUyNjAwMDAwMFowOTELMAkG\n",
    "A1UEBhMCVVMxDzANBgNVBAoTBkFtYXpvbjEZMBcGA1UEAxMQQW1hem9uIFJvb3Qg\n",
    "Q0EgMzBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABCmXp8ZBf8ANm+gBG1bG8lKl\n",
    "ui2yEujSLtf6ycXYqm0fc4E7O5hrOXwzpcVOho6AF2hiRVd9RFgdszflZwjrZt6j\n",
    "QjBAMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgGGMB0GA1UdDgQWBBSr\n",
    "ttvXBp43rDCGB5Fwx5zEGbF4wDAKBggqhkjOPQQDAgNJADBGAiEA4IWSoxe3jfkr\n",
    "BqWTrBqYaGFy+uGh0PsceGCmQ5nFuMQCIQCcAu/xlJyzlvnrxir4tiz+OpAUFteM\n",
    "YyRIHN8wfdVoOw==\n",
    "-----END CERTIFICATE-----\n",
);

struct CliEnv {
    _root: TempDir,
    root: PathBuf,
    home: PathBuf,
    xdg_config_home: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl CliEnv {
    fn new() -> Self {
        let root_dir = tempfile::tempdir().expect("create CLI test root");
        let root = root_dir.path().to_path_buf();
        let home = root.join("home");
        let xdg_config_home = root.join("xdg");
        let global_db = root.join("global").join("config.db");
        let system_db = root.join("system").join("config.db");
        let directories = [
            home.as_path(),
            xdg_config_home.as_path(),
            global_db.parent().expect("global DB parent"),
            system_db.parent().expect("system DB parent"),
        ];
        for dir in directories {
            fs::create_dir_all(dir).expect("create isolated CLI environment directory");
        }
        Self {
            _root: root_dir,
            root,
            home,
            xdg_config_home,
            global_db,
            system_db,
        }
    }

    fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
        command
            .args(args)
            .current_dir(cwd)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config_home)
            .env("LIBRA_CONFIG_GLOBAL_DB", &self.global_db)
            .env("LIBRA_CONFIG_SYSTEM_DB", &self.system_db)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("LIBRA_TEST", "1")
            .env_remove("RUST_LOG")
            .env_remove("LIBRA_LOG")
            .env_remove("LIBRA_FINE_EXIT_CODES")
            .env_remove("GIT_SSH_COMMAND")
            .env_remove("GIT_SSH")
            .env_remove("LIBRA_PAGER")
            .env_remove("GIT_PAGER")
            .env_remove("PAGER");
        command
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        self.command(cwd, args)
            .output()
            .expect("run libra integration command")
    }

    fn repo_dir(&self, name: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(&path).expect("create repository directory");
        path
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

fn init_repo(env: &CliEnv, repo: &Path) {
    let output = env.run(repo, &["init", "--vault", "false"]);
    assert_success(&output, "libra init --vault false");
    for args in [
        ["config", "set", "user.name", "Batch Four"],
        ["config", "set", "user.email", "batch4@example.com"],
    ] {
        let output = env.run(repo, &args);
        assert_success(&output, "configure test identity");
    }
}

fn commit_file(env: &CliEnv, repo: &Path, name: &str, contents: &str, message: &str) {
    fs::write(repo.join(name), contents).expect("write commit fixture");
    let output = env.run(repo, &["add", name]);
    assert_success(&output, "stage commit fixture");
    let output = env.run(repo, &["commit", "--no-verify", "-m", message]);
    assert_success(&output, "commit fixture");
}

#[test]
fn clean_commit_returns_git_parity_exit_one() {
    let env = CliEnv::new();
    let repo = env.repo_dir("clean-commit");
    init_repo(&env, &repo);
    commit_file(&env, &repo, "tracked.txt", "base\n", "base");

    let output = env.run(&repo, &["commit", "--no-verify", "-m", "empty"]);
    assert_eq!(
        output.status.code(),
        Some(1),
        "clean commit must exit 1 like Git\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("nothing to commit"),
        "clean commit must report nothing to commit"
    );
}

#[test]
fn single_ref_non_fast_forward_push_returns_git_parity_exit_one() {
    let env = CliEnv::new();
    let repo = env.repo_dir("push-source");
    init_repo(&env, &repo);
    commit_file(&env, &repo, "file.txt", "base\n", "base");

    let branch = env.run(&repo, &["branch", "--show-current"]);
    assert_success(&branch, "read current branch");
    let branch = String::from_utf8_lossy(&branch.stdout).trim().to_string();
    assert!(!branch.is_empty(), "expected a current branch");

    let target = env.root.join("remote.git");
    fs::create_dir_all(&target).expect("create bare target directory");
    let target_arg = target.to_string_lossy().into_owned();
    let init_bare = env.run(&repo, &["init", "--vault", "false", "--bare", &target_arg]);
    assert_success(&init_bare, "init bare push target");

    let first_push = env.run(&repo, &["push", &target_arg, &branch]);
    assert_success(&first_push, "seed remote branch");

    // Advance the remote from a second local repository (using --force)
    // instead of rewriting the first repository's worktree: reset/switch
    // replacement is intentionally unsupported on this Windows build and is
    // unrelated to the push exit-code contract under test.
    let other = env.repo_dir("push-other");
    init_repo(&env, &other);
    commit_file(&env, &other, "divergent.txt", "divergent\n", "divergent");
    let force_push = env.run(&other, &["push", "--force", &target_arg, &branch]);
    assert_success(&force_push, "force-advance remote branch");

    // The first repository is still at its original commit; the new sibling
    // commit is therefore not a fast-forward of the forced remote tip.
    commit_file(&env, &repo, "sibling.txt", "sibling\n", "sibling");

    let rejected = env.run(&repo, &["push", &target_arg, &branch]);
    assert_eq!(
        rejected.status.code(),
        Some(1),
        "single-ref non-fast-forward push must exit 1 like Git\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&rejected.stdout),
        String::from_utf8_lossy(&rejected.stderr)
    );
    let stderr = String::from_utf8_lossy(&rejected.stderr);
    assert!(
        stderr.contains("non-fast-forward") || stderr.contains("fast-forward"),
        "rejection should explain the non-fast-forward update: {stderr}"
    );
}

#[test]
fn http_proxy_tls_verify_and_ca_config_are_accepted_without_panic() {
    let env = CliEnv::new();
    let repo = env.repo_dir("http-config");
    init_repo(&env, &repo);
    let ca_path = env.root.join("corp-ca.pem");
    fs::write(&ca_path, TEST_CA_PEM).expect("write CA certificate fixture");
    let ca_path = ca_path.to_string_lossy().into_owned();

    for args in [
        ["config", "set", "http.proxy", "http://127.0.0.1:9"],
        ["config", "set", "http.sslVerify", "false"],
        ["config", "set", "http.sslCAInfo", ca_path.as_str()],
    ] {
        let output = env.run(&repo, &args);
        assert_success(&output, "store HTTP transport configuration");
    }

    // Port 1 on loopback is refused immediately, so this constructs the HTTPS
    // client with all three settings while never reaching external network.
    let output = env.run(&repo, &["ls-remote", "https://127.0.0.1:1/repo.git"]);
    assert_eq!(
        output.status.code(),
        Some(128),
        "loopback connection refusal should remain a normal network error, not a crash\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("panicked at"),
        "HTTP transport configuration must not panic: {stderr}"
    );
}

#[test]
fn no_pager_and_piped_non_tty_output_work_cleanly() {
    let env = CliEnv::new();
    let repo = env.repo_dir("pager");
    init_repo(&env, &repo);
    commit_file(&env, &repo, "pager.txt", "pager fixture\n", "pager base");

    // `log` pages human output, so this exercises the pager path directly.
    // --no-pager must bypass even an explicit forced-pager request and a
    // deliberately missing pager binary.
    let mut no_pager = env.command(&repo, &["--no-pager", "log", "--oneline", "-1"]);
    no_pager
        .env_remove("LIBRA_TEST")
        .env("LIBRA_PAGER", "always")
        .env("GIT_PAGER", "missing-libra-pager")
        .env("PAGER", "missing-libra-pager");
    let output = no_pager.output().expect("run --no-pager log");
    assert_success(&output, "libra --no-pager log");
    assert!(
        !String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "--no-pager log must still emit log output"
    );

    // Captured stdout is not a TTY. Auto mode must write directly to stdout
    // instead of waiting on or failing to spawn the configured pager.
    let mut piped = env.command(&repo, &["log", "--oneline", "-1"]);
    piped
        .env_remove("LIBRA_TEST")
        .env_remove("LIBRA_PAGER")
        .env("GIT_PAGER", "missing-libra-pager")
        .env("PAGER", "missing-libra-pager");
    let output = piped.output().expect("run piped log");
    assert_success(&output, "piped non-TTY libra log");
    assert!(
        !String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "piped log must emit its normal output"
    );

    #[cfg(windows)]
    {
        // On Windows an explicit pager request with a missing binary must
        // still degrade safely to stdout rather than failing or hanging.
        let mut forced = env.command(&repo, &["log", "--oneline", "-1"]);
        forced
            .env_remove("LIBRA_TEST")
            .env("LIBRA_PAGER", "always")
            .env("GIT_PAGER", "missing-libra-pager --flag")
            .env("PAGER", "missing-libra-pager");
        let output = forced.output().expect("run forced missing pager log");
        assert_success(&output, "Windows missing-pager fallback");
        assert!(
            !String::from_utf8_lossy(&output.stdout).trim().is_empty(),
            "missing-pager fallback must still emit log output"
        );
    }
}
