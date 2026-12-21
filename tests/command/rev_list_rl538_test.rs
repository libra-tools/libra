//! Issue #538 (`rev-list`) compatibility test suite (`rl538`), starting with
//! RL-01 count-option grammar and diagnostics.

#![allow(non_snake_case)]

use std::{fs, path::PathBuf, process::Output};

use tempfile::TempDir;

use super::{
    assert_cli_success, fixture_cache, run_libra_command_with_env, run_libra_command_with_stdin,
    run_libra_command_with_stdin_and_env,
};

struct RlFixture {
    _root: TempDir,
    repo_dir: PathBuf,
    home_dir: PathBuf,
    xdg_dir: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl RlFixture {
    fn from_root(root: TempDir) -> Self {
        Self {
            repo_dir: root.path().join("repo"),
            home_dir: root.path().join("home"),
            xdg_dir: root.path().join("xdg"),
            global_db: root.path().join("global.db"),
            system_db: root.path().join("system.db"),
            _root: root,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        let home = self.home_dir.to_string_lossy().to_string();
        let xdg = self.xdg_dir.to_string_lossy().to_string();
        let global_db = self.global_db.to_string_lossy().to_string();
        let system_db = self.system_db.to_string_lossy().to_string();
        run_libra_command_with_env(
            args,
            &self.repo_dir,
            &[
                ("HOME", &home),
                ("XDG_CONFIG_HOME", &xdg),
                ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
                ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
            ],
        )
    }

    fn run_with_dates(&self, args: &[&str], timestamp: u64) -> Output {
        let home = self.home_dir.to_string_lossy().to_string();
        let xdg = self.xdg_dir.to_string_lossy().to_string();
        let global_db = self.global_db.to_string_lossy().to_string();
        let system_db = self.system_db.to_string_lossy().to_string();
        let date = format!("{timestamp} +0000");
        run_libra_command_with_env(
            args,
            &self.repo_dir,
            &[
                ("HOME", &home),
                ("XDG_CONFIG_HOME", &xdg),
                ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
                ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
                ("GIT_AUTHOR_DATE", &date),
                ("GIT_COMMITTER_DATE", &date),
                ("GIT_AUTHOR_NAME", "RL Tester"),
                ("GIT_AUTHOR_EMAIL", "rl@example.com"),
                ("GIT_COMMITTER_NAME", "RL Tester"),
                ("GIT_COMMITTER_EMAIL", "rl@example.com"),
            ],
        )
    }

    fn rev_parse(&self, spec: &str) -> String {
        let out = self.run(&["rev-parse", spec]);
        assert_cli_success(&out, &format!("rev-parse {spec}"));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn run_with_stdin(&self, args: &[&str], stdin_body: &str) -> Output {
        let home = self.home_dir.to_string_lossy().to_string();
        let xdg = self.xdg_dir.to_string_lossy().to_string();
        let global_db = self.global_db.to_string_lossy().to_string();
        let system_db = self.system_db.to_string_lossy().to_string();
        run_libra_command_with_stdin_and_env(
            args,
            &self.repo_dir,
            stdin_body,
            &[
                ("HOME", &home),
                ("XDG_CONFIG_HOME", &xdg),
                ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
                ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
            ],
        )
    }

    fn run_in_subdir(&self, subdir: &str, args: &[&str]) -> Output {
        let home = self.home_dir.to_string_lossy().to_string();
        let xdg = self.xdg_dir.to_string_lossy().to_string();
        let global_db = self.global_db.to_string_lossy().to_string();
        let system_db = self.system_db.to_string_lossy().to_string();
        run_libra_command_with_env(
            args,
            &self.repo_dir.join(subdir),
            &[
                ("HOME", &home),
                ("XDG_CONFIG_HOME", &xdg),
                ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
                ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
            ],
        )
    }

    fn run_with_extra_env(&self, args: &[&str], extra_env: &[(&str, &str)]) -> Output {
        let home = self.home_dir.to_string_lossy().to_string();
        let xdg = self.xdg_dir.to_string_lossy().to_string();
        let global_db = self.global_db.to_string_lossy().to_string();
        let system_db = self.system_db.to_string_lossy().to_string();
        let mut envs: Vec<(&str, &str)> = vec![
            ("HOME", &home),
            ("XDG_CONFIG_HOME", &xdg),
            ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
            ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
        ];
        envs.extend_from_slice(extra_env);
        run_libra_command_with_env(args, &self.repo_dir, &envs)
    }
}

fn cached_rl_fixture(name: &str, build: impl Fn() -> TempDir) -> RlFixture {
    let layout = fixture_cache::FixtureStorage {
        backend: libra::storage::backend::StorageBackendKind::compiled_default(),
        repo: "repo",
        home: "home",
    };
    RlFixture::from_root(fixture_cache::fixture(
        name,
        &[include_bytes!("rev_list_rl538_test.rs")],
        layout,
        build,
    ))
}

fn new_linear_fixture() -> RlFixture {
    let fixture = RlFixture::from_root(tempfile::tempdir().expect("create linear fixture tempdir"));
    fs::create_dir(&fixture.repo_dir).expect("create repo_dir");
    fs::create_dir(&fixture.home_dir).expect("create home_dir");
    fs::create_dir(&fixture.xdg_dir).expect("create xdg_dir");
    fixture
}

/// GC-RL-04 fixture `rl_f1()`: 5 linear commits on `main`, file `a` set to
/// `"1"`..`"5"` with strictly increasing timestamps.
fn rl_f1() -> RlFixture {
    cached_rl_fixture("rev-list-rl-f1", build_rl_f1)
}

fn build_rl_f1() -> TempDir {
    let fixture = new_linear_fixture();

    assert_cli_success(
        &fixture.run(&["init", "--initial-branch=main"]),
        "init rl_f1",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.name", "RL Tester"]),
        "config user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "rl@example.com"]),
        "config user.email",
    );

    let base_ts: u64 = 1_700_000_000;
    for idx in 1..=5u64 {
        fs::write(fixture.repo_dir.join("a"), format!("{idx}\n")).expect("write file a");
        assert_cli_success(&fixture.run(&["add", "a"]), "add a");
        assert_cli_success(
            &fixture.run_with_dates(
                &["commit", "-m", &format!("commit {idx}"), "--no-verify"],
                base_ts + idx * 60,
            ),
            &format!("commit {idx}"),
        );
    }

    fixture._root
}

fn expected_u_json(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "fatal",
        "message": msg,
    })
}

fn expected_t_json(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 129,
        "severity": "fatal",
        "message": msg,
    })
}

fn expected_th_json(msg: &str, hint: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 129,
        "severity": "fatal",
        "message": msg,
        "hints": [hint],
    })
}

fn expected_i_json(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-IO-001",
        "category": "io",
        "exit_code": 128,
        "severity": "fatal",
        "message": msg,
    })
}

fn expected_c_json(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-002",
        "category": "cli",
        "exit_code": 129,
        "severity": "error",
        "message": msg,
    })
}

fn expected_x_json(msg: &str, hint: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-UNSUPPORTED-001",
        "category": "internal",
        "exit_code": 128,
        "severity": "error",
        "message": msg,
        "hints": [hint],
    })
}

fn expected_e_json(msg: &str) -> serde_json::Value {
    serde_json::json!({
        "ok": false,
        "error_code": "LBR-CLI-003",
        "category": "cli",
        "exit_code": 129,
        "severity": "error",
        "message": msg,
    })
}

/// GC-RL-05 refusal gate family generator.
/// - U / T / I expand into 7 independent single-predicate test functions
///   (`__msg`, `__code`, `__exit`, `__stdout`, `__json`, `__machine_lines`, `__machine_json`).
/// - Th expands into 8 functions (adding `__hint`).
macro_rules! rl_refusal_gates {
    (
        U,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-CLI-002", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_u_json($msg));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_u_json($msg));
        }
    };
    (
        T,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-CLI-003", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_t_json($msg));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_t_json($msg));
        }
    };
    (
        Th,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident, $fn_hint:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr,
        $hint:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-CLI-003", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_th_json($msg, $hint));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_th_json($msg, $hint));
        }

        #[test]
        fn $fn_hint() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Hint: {}", $hint);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(
                matches, 1,
                "expected exactly one '{expected}' line, stderr was:\n{stderr}"
            );
        }
    };
    (
        I,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        [$($env:expr),* $(,)?],
        $msg:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&[$($arg),+], &[$($env),*]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("fatal: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&[$($arg),+], &[$($env),*]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-IO-001", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&[$($arg),+], &[$($env),*]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&[$($arg),+], &[$($env),*]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&["--json", $($arg),+], &[$($env),*]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_i_json($msg));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&["--machine", $($arg),+], &[$($env),*]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run_with_extra_env(&["--machine", $($arg),+], &[$($env),*]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_i_json($msg));
        }
    };
    (
        C,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("error: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-CLI-002", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_c_json($msg));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_c_json($msg));
        }
    };
    (
        X,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident, $fn_hint:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr,
        $hint:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("error: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-UNSUPPORTED-001", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(128),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_x_json($msg, $hint));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_x_json($msg, $hint));
        }

        #[test]
        fn $fn_hint() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let expected = format!("Hint: {}", $hint);
            let matches = stderr.lines().filter(|line| *line == expected).count();
            assert_eq!(
                matches, 1,
                "expected exactly one '{expected}' line, stderr was:\n{stderr}"
            );
        }
    };
    (
        E,
        ($fn_msg:ident, $fn_code:ident, $fn_exit:ident, $fn_stdout:ident, $fn_json:ident, $fn_mlines:ident, $fn_mjson:ident),
        $fixture:expr,
        [$($arg:expr),+ $(,)?],
        $msg:expr
    ) => {
        #[test]
        fn $fn_msg() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let first = stderr.lines().next().unwrap_or("");
            assert_eq!(first, format!("error: {}", $msg), "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_code() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let second = stderr.lines().nth(1).unwrap_or("");
            assert_eq!(second, "Error-Code: LBR-CLI-003", "stderr was:\n{stderr}");
        }

        #[test]
        fn $fn_exit() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert_eq!(
                out.status.code(),
                Some(129),
                "stderr was:\n{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        #[test]
        fn $fn_stdout() {
            let fx = $fixture;
            let out = fx.run(&[$($arg),+]);
            assert!(
                out.stdout.is_empty(),
                "expected empty stdout, got: {:?}",
                String::from_utf8_lossy(&out.stdout)
            );
        }

        #[test]
        fn $fn_json() {
            let fx = $fixture;
            let out = fx.run(&["--json", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let parsed: serde_json::Value = serde_json::from_str(stderr.trim())
                .unwrap_or_else(|err| panic!("invalid --json stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_e_json($msg));
        }

        #[test]
        fn $fn_mlines() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let lines: Vec<&str> = stderr.lines().collect();
            assert_eq!(lines.len(), 1, "expected 1 stderr line, got:\n{stderr}");
        }

        #[test]
        fn $fn_mjson() {
            let fx = $fixture;
            let out = fx.run(&["--machine", $($arg),+]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let line = stderr.lines().next().unwrap_or("");
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|err| panic!("invalid --machine stderr ({err}):\n{stderr}"));
            assert_eq!(parsed, expected_e_json($msg));
        }
    };
}

// --- RL-01: 14 U-type refusal gate families (98 tests) ---

rl_refusal_gates!(
    U,
    (
        rl01_max_count_1q__msg,
        rl01_max_count_1q__code,
        rl01_max_count_1q__exit,
        rl01_max_count_1q__stdout,
        rl01_max_count_1q__json,
        rl01_max_count_1q__machine_lines,
        rl01_max_count_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-count=1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_dash_1q__msg,
        rl01_dash_1q__code,
        rl01_dash_1q__exit,
        rl01_dash_1q__stdout,
        rl01_dash_1q__json,
        rl01_dash_1q__machine_lines,
        rl01_dash_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "-1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_n_sep_1q__msg,
        rl01_n_sep_1q__code,
        rl01_n_sep_1q__exit,
        rl01_n_sep_1q__stdout,
        rl01_n_sep_1q__json,
        rl01_n_sep_1q__machine_lines,
        rl01_n_sep_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "-n", "1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_n_attached_2x__msg,
        rl01_n_attached_2x__code,
        rl01_n_attached_2x__exit,
        rl01_n_attached_2x__stdout,
        rl01_n_attached_2x__json,
        rl01_n_attached_2x__machine_lines,
        rl01_n_attached_2x__machine_json
    ),
    rl_f1(),
    ["rev-list", "-n2x", "HEAD"],
    "'2x': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_skip_1q__msg,
        rl01_skip_1q__code,
        rl01_skip_1q__exit,
        rl01_skip_1q__stdout,
        rl01_skip_1q__json,
        rl01_skip_1q__machine_lines,
        rl01_skip_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "--skip", "1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_max_parents_1q__msg,
        rl01_max_parents_1q__code,
        rl01_max_parents_1q__exit,
        rl01_max_parents_1q__stdout,
        rl01_max_parents_1q__json,
        rl01_max_parents_1q__machine_lines,
        rl01_max_parents_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-parents=1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_min_parents_1q__msg,
        rl01_min_parents_1q__code,
        rl01_min_parents_1q__exit,
        rl01_min_parents_1q__stdout,
        rl01_min_parents_1q__json,
        rl01_min_parents_1q__machine_lines,
        rl01_min_parents_1q__machine_json
    ),
    rl_f1(),
    ["rev-list", "--min-parents=1q", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_max_count_empty__msg,
        rl01_max_count_empty__code,
        rl01_max_count_empty__exit,
        rl01_max_count_empty__stdout,
        rl01_max_count_empty__json,
        rl01_max_count_empty__machine_lines,
        rl01_max_count_empty__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-count=", "HEAD"],
    "'': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_max_count_overflow__msg,
        rl01_max_count_overflow__code,
        rl01_max_count_overflow__exit,
        rl01_max_count_overflow__stdout,
        rl01_max_count_overflow__json,
        rl01_max_count_overflow__machine_lines,
        rl01_max_count_overflow__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-count=99999999999999999999", "HEAD"],
    "'99999999999999999999': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_max_count_invalid_then_valid__msg,
        rl01_max_count_invalid_then_valid__code,
        rl01_max_count_invalid_then_valid__exit,
        rl01_max_count_invalid_then_valid__stdout,
        rl01_max_count_invalid_then_valid__json,
        rl01_max_count_invalid_then_valid__machine_lines,
        rl01_max_count_invalid_then_valid__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-count=1q", "--max-count=1", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_skip_invalid_then_valid__msg,
        rl01_skip_invalid_then_valid__code,
        rl01_skip_invalid_then_valid__exit,
        rl01_skip_invalid_then_valid__stdout,
        rl01_skip_invalid_then_valid__json,
        rl01_skip_invalid_then_valid__machine_lines,
        rl01_skip_invalid_then_valid__machine_json
    ),
    rl_f1(),
    ["rev-list", "--skip=1q", "--skip=1", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_max_parents_invalid_then_valid__msg,
        rl01_max_parents_invalid_then_valid__code,
        rl01_max_parents_invalid_then_valid__exit,
        rl01_max_parents_invalid_then_valid__stdout,
        rl01_max_parents_invalid_then_valid__json,
        rl01_max_parents_invalid_then_valid__machine_lines,
        rl01_max_parents_invalid_then_valid__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-parents=1q", "--max-parents=1", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_min_parents_invalid_then_valid__msg,
        rl01_min_parents_invalid_then_valid__code,
        rl01_min_parents_invalid_then_valid__exit,
        rl01_min_parents_invalid_then_valid__stdout,
        rl01_min_parents_invalid_then_valid__json,
        rl01_min_parents_invalid_then_valid__machine_lines,
        rl01_min_parents_invalid_then_valid__machine_json
    ),
    rl_f1(),
    ["rev-list", "--min-parents=1q", "--min-parents=1", "HEAD"],
    "'1q': not an integer"
);
rl_refusal_gates!(
    U,
    (
        rl01_trailing_space__msg,
        rl01_trailing_space__code,
        rl01_trailing_space__exit,
        rl01_trailing_space__stdout,
        rl01_trailing_space__json,
        rl01_trailing_space__machine_lines,
        rl01_trailing_space__machine_json
    ),
    rl_f1(),
    ["rev-list", "--max-count=1 ", "HEAD"],
    "'1 ': not an integer"
);

// --- RL-01: 13 integration success gates ---

#[test]
fn rl01_dash_one() {
    let fx = rl_f1();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&["rev-list", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list -1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{head}\n"));
}

#[test]
fn rl01_dash_zero() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-0", "HEAD"]);
    assert_cli_success(&out, "rev-list -0 HEAD");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl01_n_negative() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-n", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list -n -1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);
}

#[test]
fn rl01_max_count_negative() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--max-count=-5", "HEAD"]);
    assert_cli_success(&out, "rev-list --max-count=-5 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);
}

#[test]
fn rl01_skip_negative() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--skip=-1", "HEAD"]);
    assert_cli_success(&out, "rev-list --skip=-1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);
}

#[test]
fn rl01_parents_negative() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--max-parents=-1", "--min-parents=-1", "HEAD"]);
    assert_cli_success(&out, "rev-list --max-parents=-1 --min-parents=-1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);
}

#[test]
fn rl01_last_dash_wins() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-n", "2", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list -n 2 -1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
}

#[test]
fn rl01_last_n_wins() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-1", "-n", "3", "HEAD"]);
    assert_cli_success(&out, "rev-list -1 -n 3 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 3);
}

#[test]
fn rl01_repeated_n() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-n", "2", "-n", "1", "HEAD"]);
    assert_cli_success(&out, "rev-list -n 2 -n 1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
}

#[test]
fn rl01_repeated_skip() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--skip=4", "--skip=1", "HEAD"]);
    assert_cli_success(&out, "rev-list --skip=4 --skip=1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 4);
}

#[test]
fn rl01_leading_space() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--max-count= 1", "HEAD"]);
    assert_cli_success(&out, "rev-list '--max-count= 1' HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 1);
}

#[test]
fn rl01_cluster_value_kept() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "-in", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list -in -1 HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout).lines().count(), 5);
}

#[test]
fn rl01_dashdash_literal() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "HEAD", "--", "-1"]);
    assert_cli_success(&out, "rev-list HEAD -- -1");
    assert!(out.stdout.is_empty());
}

// --- RL-19: `--disk-usage=<invalid>` diagnostics & pre-walk validation (9 gates) ---

rl_refusal_gates!(
    U,
    (
        rl19_disk_usage_typo__msg,
        rl19_disk_usage_typo__code,
        rl19_disk_usage_typo__exit,
        rl19_disk_usage_typo__stdout,
        rl19_disk_usage_typo__json,
        rl19_disk_usage_typo__machine_lines,
        rl19_disk_usage_typo__machine_json
    ),
    rl_f1(),
    ["rev-list", "--objects", "HEAD", "--disk-usage=typo"],
    "invalid value for '--disk-usage=<format>': 'typo', the only allowed format is 'human'"
);

#[test]
fn rl19_validated_first() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--disk-usage=typo", "nosuchref"]);
    assert_eq!(
        out.status.code(),
        Some(129),
        "stderr was:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "fatal: invalid value for '--disk-usage=<format>': 'typo', the only allowed format is 'human'",
        "stderr was:\n{stderr}"
    );
}

#[test]
fn rl19_disk_usage_invalid_exit_129_under_fine_exit_codes() {
    let fx = rl_f1();
    let home = fx.home_dir.to_string_lossy().to_string();
    let xdg = fx.xdg_dir.to_string_lossy().to_string();
    let global_db = fx.global_db.to_string_lossy().to_string();
    let system_db = fx.system_db.to_string_lossy().to_string();
    let out = run_libra_command_with_env(
        &["rev-list", "--objects", "HEAD", "--disk-usage=typo"],
        &fx.repo_dir,
        &[
            ("HOME", &home),
            ("XDG_CONFIG_HOME", &xdg),
            ("LIBRA_CONFIG_GLOBAL_DB", &global_db),
            ("LIBRA_CONFIG_SYSTEM_DB", &system_db),
            ("LIBRA_FINE_EXIT_CODES", "1"),
        ],
    );
    assert_eq!(
        out.status.code(),
        Some(129),
        "stderr was:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let first = stderr.lines().next().unwrap_or("");
    assert_eq!(
        first,
        "fatal: invalid value for '--disk-usage=<format>': 'typo', the only allowed format is 'human'",
        "stderr was:\n{stderr}"
    );
}

#[test]
fn rl19_raw_kept() {
    let fx = rl_f1();
    let out = fx.run(&["rev-list", "--objects", "--disk-usage=raw", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --disk-usage=raw HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 1, "expected 1 line, got: {stdout:?}");
    assert!(
        !lines[0].is_empty() && lines[0].bytes().all(|b| b.is_ascii_digit()),
        "expected decimal integer, got: {:?}",
        lines[0]
    );
}

// --- RL-02: `--object-names` / `--no-object-names` (7 integration gates) ---

/// GC-RL-04 fixture `rl_f2()` (G2 shape):
/// - commit `one`: `wanted_file`="content1\n", `unwanted_file`="content2\n"
/// - commit `two`: adds empty `foo/file` (ts=1700000100)
/// - annotated tag `v1.0` pointing to `two`
fn rl_f2() -> RlFixture {
    cached_rl_fixture("rev-list-rl-f2", build_rl_f2)
}

fn build_rl_f2() -> TempDir {
    let fixture = new_linear_fixture();

    assert_cli_success(
        &fixture.run(&["init", "--initial-branch=main"]),
        "init rl_f2",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.name", "RL Tester"]),
        "config user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "rl@example.com"]),
        "config user.email",
    );

    fs::write(fixture.repo_dir.join("wanted_file"), "content1\n").expect("write wanted_file");
    fs::write(fixture.repo_dir.join("unwanted_file"), "content2\n").expect("write unwanted_file");
    assert_cli_success(
        &fixture.run(&["add", "wanted_file", "unwanted_file"]),
        "add commit one",
    );
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "one", "--no-verify"], 1_700_000_000),
        "commit one",
    );

    fs::create_dir_all(fixture.repo_dir.join("foo")).expect("create foo dir");
    fs::write(fixture.repo_dir.join("foo/file"), b"").expect("write foo/file");
    assert_cli_success(&fixture.run(&["add", "foo/file"]), "add foo/file");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "two", "--no-verify"], 1_700_000_100),
        "commit two",
    );
    assert_cli_success(
        &fixture.run_with_dates(&["tag", "-a", "-m", "annotated", "v1.0"], 1_700_000_120),
        "tag v1.0",
    );

    fixture._root
}

fn rl02_expected_no_names(fx: &RlFixture) -> String {
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    format!(
        "{head}\n\
{head_prev}\n\
4158b467b3785792a82c1d90816426808b0558c2\n\
df2b8fc99e1c1d4dbc0a854d9f72157f1d6ea078\n\
e69de29bb2d1d6434b8b29ae775ad8c2e48c5391\n\
637f0347d31dad180d6fc7f6720c187b05a8754c\n\
ac3e272b72bbf89def8657766b855d0656630ed4\n\
94cb0eb5dd7d7427095bdce335effc1f13582448\n"
    )
}

#[test]
fn rl02_no_names() {
    let fx = rl_f2();
    let expected = rl02_expected_no_names(&fx);
    let out = fx.run(&["rev-list", "--objects", "--no-object-names", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --no-object-names HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl02_names_last() {
    let fx = rl_f2();
    let baseline = fx.run(&["rev-list", "--objects", "HEAD"]);
    assert_cli_success(&baseline, "rev-list --objects HEAD");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--no-object-names",
        "--object-names",
        "HEAD",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --no-object-names --object-names HEAD",
    );
    assert_eq!(out.stdout, baseline.stdout);
}

#[test]
fn rl02_no_names_last() {
    let fx = rl_f2();
    let expected = rl02_expected_no_names(&fx);
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--object-names",
        "--no-object-names",
        "HEAD",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --object-names --no-object-names HEAD",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl02_commits_unaffected() {
    let fx = rl_f2();
    let baseline = fx.run(&["rev-list", "HEAD"]);
    assert_cli_success(&baseline, "rev-list HEAD");
    let out = fx.run(&["rev-list", "--no-object-names", "HEAD"]);
    assert_cli_success(&out, "rev-list --no-object-names HEAD");
    assert_eq!(out.stdout, baseline.stdout);
}

#[test]
fn rl02_count_unaffected() {
    let fx = rl_f2();
    let out = fx.run(&[
        "rev-list",
        "--count",
        "--objects",
        "--no-object-names",
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --count --objects --no-object-names HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "8\n");
}

#[test]
fn rl02_edge_no_names() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects-edge",
        "--no-object-names",
        "HEAD~1..HEAD",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects-edge --no-object-names HEAD~1..HEAD",
    );
    let mut actual: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(ToString::to_string)
        .collect();
    actual.sort();
    let mut expected = vec![
        format!("-{head_prev}"),
        head,
        "4158b467b3785792a82c1d90816426808b0558c2".to_string(),
        "df2b8fc99e1c1d4dbc0a854d9f72157f1d6ea078".to_string(),
        "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".to_string(),
    ];
    expected.sort();
    assert_eq!(actual, expected);
}

#[test]
fn rl02_json_keeps_paths() {
    let fx = rl_f2();
    let baseline = fx.run(&["--json", "rev-list", "--objects", "HEAD"]);
    assert_cli_success(&baseline, "--json rev-list --objects HEAD");
    let out = fx.run(&[
        "--json",
        "rev-list",
        "--objects",
        "--no-object-names",
        "HEAD",
    ]);
    assert_cli_success(&out, "--json rev-list --objects --no-object-names HEAD");
    let base_json: serde_json::Value =
        serde_json::from_slice(&baseline.stdout).expect("parse baseline json");
    let no_names_json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse no-object-names json");
    assert_eq!(
        no_names_json["data"]["objects"],
        base_json["data"]["objects"]
    );
}

// --- RL-03: `--header` raw commit blocks (8 integration gates) ---

const RL03_RAW_COMMIT_OID: &str = "f1a21be5232868bc3e3548c6b4d0cf982545e316";

/// GC-RL-04 fixture `rl_f2h()`: `rl_f2()` plus the raw commit written via
/// `hash-object -t commit -w --stdin` matching probe #14.
fn rl_f2h() -> RlFixture {
    let fx = rl_f2();
    let raw_commit = concat!(
        "tree 4158b467b3785792a82c1d90816426808b0558c2\n",
        "author T <t@e> 1700000000 +0000\n",
        "committer T <t@e> 1700000000 +0000\n",
        "\n",
        "\n",
        "subj\n",
        "\n",
        "body line\n",
        "  indented\n",
        "\n",
        "\n",
    );
    let out = fx.run_with_stdin(
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        raw_commit,
    );
    assert_cli_success(&out, "hash-object -t commit -w --stdin");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        RL03_RAW_COMMIT_OID
    );
    fx
}

#[test]
fn rl03_raw_layout() {
    let fx = rl_f2h();
    let out = fx.run(&["rev-list", "--header", RL03_RAW_COMMIT_OID]);
    assert_cli_success(&out, "rev-list --header raw commit");
    let expected = concat!(
        "f1a21be5232868bc3e3548c6b4d0cf982545e316\n",
        "tree 4158b467b3785792a82c1d90816426808b0558c2\n",
        "author T <t@e> 1700000000 +0000\n",
        "committer T <t@e> 1700000000 +0000\n",
        "\n",
        "    subj\n",
        "    \n",
        "    body line\n",
        "      indented\n",
        "\0",
    );
    assert_eq!(out.stdout, expected.as_bytes());
}

#[test]
fn rl03_nul_after_each() {
    let fx = rl_f2h();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--header", "--max-count=2", "HEAD"]);
    assert_cli_success(&out, "rev-list --header --max-count=2 HEAD");
    let replaced = String::from_utf8_lossy(&out.stdout).replace('\0', "Q");
    let q_lines: Vec<&str> = replaced
        .lines()
        .filter(|line| line.starts_with('Q'))
        .collect();
    let expected_first = format!("Q{head_prev}");
    assert_eq!(q_lines, vec![expected_first.as_str(), "Q"]);
}

#[test]
fn rl03_parents_line() {
    let fx = rl_f2h();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--header", "--parents", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list --header --parents -1 HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(first, format!("{head} {head_prev}"));
}

#[test]
fn rl03_timestamp_line() {
    let fx = rl_f2h();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&["rev-list", "--header", "--timestamp", "-1", "HEAD"]);
    assert_cli_success(&out, "rev-list --header --timestamp -1 HEAD");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(first, format!("1700000100 {head}"));
}

#[test]
fn rl03_left_right_line() {
    let fx = rl_f2h();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&[
        "rev-list",
        "--header",
        "--left-right",
        "-1",
        "HEAD...HEAD~1",
    ]);
    assert_cli_success(&out, "rev-list --header --left-right -1 HEAD...HEAD~1");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("");
    assert_eq!(first, format!("<{head}"));
}

#[test]
fn rl03_objects_follow_nul() {
    let fx = rl_f2h();
    let out = fx.run(&["rev-list", "--header", "--objects", "-1", "HEAD~1"]);
    assert_cli_success(&out, "rev-list --header --objects -1 HEAD~1");
    let nul_positions: Vec<usize> = out
        .stdout
        .iter()
        .enumerate()
        .filter_map(|(idx, &b)| (b == 0).then_some(idx))
        .collect();
    assert_eq!(nul_positions.len(), 1, "expected exactly one NUL byte");
    let after_nul = &out.stdout[nul_positions[0] + 1..];
    let expected = concat!(
        "94cb0eb5dd7d7427095bdce335effc1f13582448 \n",
        "637f0347d31dad180d6fc7f6720c187b05a8754c unwanted_file\n",
        "ac3e272b72bbf89def8657766b855d0656630ed4 wanted_file\n",
    );
    assert_eq!(after_nul, expected.as_bytes());
}

#[test]
fn rl03_count_ignores_header() {
    let fx = rl_f2h();
    let out = fx.run(&["rev-list", "--header", "--count", "HEAD"]);
    assert_cli_success(&out, "rev-list --header --count HEAD");
    assert_eq!(out.stdout, b"2\n");
}

#[test]
fn rl03_json_unchanged() {
    let fx = rl_f2h();
    let baseline = fx.run(&["--json", "rev-list", "HEAD"]);
    assert_cli_success(&baseline, "--json rev-list HEAD");
    let with_header = fx.run(&["--json", "rev-list", "--header", "HEAD"]);
    assert_cli_success(&with_header, "--json rev-list --header HEAD");
    let base_json: serde_json::Value =
        serde_json::from_slice(&baseline.stdout).expect("parse baseline json");
    let header_json: serde_json::Value =
        serde_json::from_slice(&with_header.stdout).expect("parse header json");
    assert_eq!(header_json["data"], base_json["data"]);
}

// --- RL-04: `-z` NUL framing & incompatible combinations (56 refusal + 8 success = 64 gates) ---

rl_refusal_gates!(
    U,
    (
        rl04_timestamp__msg,
        rl04_timestamp__code,
        rl04_timestamp__exit,
        rl04_timestamp__stdout,
        rl04_timestamp__json,
        rl04_timestamp__machine_lines,
        rl04_timestamp__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--timestamp", "HEAD"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_header__msg,
        rl04_header__code,
        rl04_header__exit,
        rl04_header__stdout,
        rl04_header__json,
        rl04_header__machine_lines,
        rl04_header__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--header", "HEAD"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_disk_usage__msg,
        rl04_disk_usage__code,
        rl04_disk_usage__exit,
        rl04_disk_usage__stdout,
        rl04_disk_usage__json,
        rl04_disk_usage__machine_lines,
        rl04_disk_usage__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--disk-usage", "HEAD"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_objects_edge__msg,
        rl04_objects_edge__code,
        rl04_objects_edge__exit,
        rl04_objects_edge__stdout,
        rl04_objects_edge__json,
        rl04_objects_edge__machine_lines,
        rl04_objects_edge__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--objects-edge", "HEAD~1..HEAD"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_objects_edge_aggressive__msg,
        rl04_objects_edge_aggressive__code,
        rl04_objects_edge_aggressive__exit,
        rl04_objects_edge_aggressive__stdout,
        rl04_objects_edge_aggressive__json,
        rl04_objects_edge_aggressive__machine_lines,
        rl04_objects_edge_aggressive__machine_json
    ),
    rl_f2(),
    [
        "rev-list",
        "-z",
        "--objects-edge-aggressive",
        "HEAD~1..HEAD"
    ],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_left_right__msg,
        rl04_left_right__code,
        rl04_left_right__exit,
        rl04_left_right__stdout,
        rl04_left_right__json,
        rl04_left_right__machine_lines,
        rl04_left_right__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--left-right", "HEAD...HEAD~1"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_cherry_mark__msg,
        rl04_cherry_mark__code,
        rl04_cherry_mark__exit,
        rl04_cherry_mark__stdout,
        rl04_cherry_mark__json,
        rl04_cherry_mark__machine_lines,
        rl04_cherry_mark__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--cherry-mark", "HEAD...HEAD~1"],
    "-z option used with unsupported option"
);
rl_refusal_gates!(
    U,
    (
        rl04_cherry__msg,
        rl04_cherry__code,
        rl04_cherry__exit,
        rl04_cherry__stdout,
        rl04_cherry__json,
        rl04_cherry__machine_lines,
        rl04_cherry__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--cherry", "HEAD...HEAD~1"],
    "-z option used with unsupported option"
);

#[test]
fn rl04_commits() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "HEAD"]);
    assert_cli_success(&out, "rev-list -z HEAD");
    assert_eq!(out.stdout, format!("{head}\0{head_prev}\0").into_bytes());
}

#[test]
fn rl04_objects() {
    let fx = rl_f2();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "--objects", "HEAD~1"]);
    assert_cli_success(&out, "rev-list -z --objects HEAD~1");
    let expected = format!(
        "{head_prev}\0\
94cb0eb5dd7d7427095bdce335effc1f13582448\0\
637f0347d31dad180d6fc7f6720c187b05a8754c\0path=unwanted_file\0\
ac3e272b72bbf89def8657766b855d0656630ed4\0path=wanted_file\0"
    );
    assert_eq!(out.stdout, expected.into_bytes());
}

#[test]
fn rl04_objects_no_names() {
    let fx = rl_f2();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "--objects", "--no-object-names", "HEAD~1"]);
    assert_cli_success(&out, "rev-list -z --objects --no-object-names HEAD~1");
    let expected = format!(
        "{head_prev}\0\
94cb0eb5dd7d7427095bdce335effc1f13582448\0\
637f0347d31dad180d6fc7f6720c187b05a8754c\0\
ac3e272b72bbf89def8657766b855d0656630ed4\0"
    );
    assert_eq!(out.stdout, expected.into_bytes());
}

#[test]
fn rl04_boundary() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "--boundary", "HEAD~1..HEAD"]);
    assert_cli_success(&out, "rev-list -z --boundary HEAD~1..HEAD");
    assert_eq!(
        out.stdout,
        format!("{head}\0{head_prev}\0boundary=yes\0").into_bytes()
    );
}

#[test]
fn rl04_parents() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "--parents", "HEAD"]);
    assert_cli_success(&out, "rev-list -z --parents HEAD");
    assert_eq!(
        out.stdout,
        format!("{head} {head_prev}\0{head_prev}\0").into_bytes()
    );
}

#[test]
fn rl04_reverse() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "-z", "--reverse", "HEAD"]);
    assert_cli_success(&out, "rev-list -z --reverse HEAD");
    assert_eq!(out.stdout, format!("{head_prev}\0{head}\0").into_bytes());
}

#[test]
fn rl04_count() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "-z", "--count", "HEAD"]);
    assert_cli_success(&out, "rev-list -z --count HEAD");
    assert_eq!(out.stdout, b"2\n");
}

#[test]
fn rl04_left_only() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&["rev-list", "-z", "--left-only", "HEAD...HEAD~1"]);
    assert_cli_success(&out, "rev-list -z --left-only HEAD...HEAD~1");
    assert_eq!(out.stdout, format!("{head}\0").into_bytes());
}

// --- RL-05: positional revision/path disambiguation (97 gates) ---

const RL05_HINT_A: &str = "use '--' to separate paths from revisions, like this: 'libra rev-list [<revision>...] -- [<file>...]'";
const RL05_HINT_B: &str =
    "use 'libra rev-list -- <path>...' to specify paths that do not exist locally";

fn rl_f2_with_main_file() -> RlFixture {
    let fx = rl_f2();
    fs::write(fx.repo_dir.join("main"), "x").expect("write untracked file main");
    fx
}

fn rl_f2_with_untracked_dir() -> RlFixture {
    let fx = rl_f2();
    fs::create_dir_all(fx.repo_dir.join("d")).expect("create untracked dir d");
    fs::write(fx.repo_dir.join("d/f"), "x").expect("write untracked file d/f");
    fx
}

// 5 Th-type refusal families (40 gates)
rl_refusal_gates!(
    Th,
    (
        rl05_unknown__msg,
        rl05_unknown__code,
        rl05_unknown__exit,
        rl05_unknown__stdout,
        rl05_unknown__json,
        rl05_unknown__machine_lines,
        rl05_unknown__machine_json,
        rl05_unknown__hint
    ),
    rl_f2(),
    ["rev-list", "HEAD", "nosuch"],
    "ambiguous argument 'nosuch': unknown revision or path not in the working tree.",
    RL05_HINT_A
);
rl_refusal_gates!(
    Th,
    (
        rl05_unknown_first__msg,
        rl05_unknown_first__code,
        rl05_unknown_first__exit,
        rl05_unknown_first__stdout,
        rl05_unknown_first__json,
        rl05_unknown_first__machine_lines,
        rl05_unknown_first__machine_json,
        rl05_unknown_first__hint
    ),
    rl_f2(),
    ["rev-list", "nosuch", "wanted_file"],
    "ambiguous argument 'nosuch': unknown revision or path not in the working tree.",
    RL05_HINT_A
);
rl_refusal_gates!(
    Th,
    (
        rl05_range_unknown__msg,
        rl05_range_unknown__code,
        rl05_range_unknown__exit,
        rl05_range_unknown__stdout,
        rl05_range_unknown__json,
        rl05_range_unknown__machine_lines,
        rl05_range_unknown__machine_json,
        rl05_range_unknown__hint
    ),
    rl_f2(),
    ["rev-list", "badref..HEAD"],
    "ambiguous argument 'badref..HEAD': unknown revision or path not in the working tree.",
    RL05_HINT_A
);
rl_refusal_gates!(
    Th,
    (
        rl05_both__msg,
        rl05_both__code,
        rl05_both__exit,
        rl05_both__stdout,
        rl05_both__json,
        rl05_both__machine_lines,
        rl05_both__machine_json,
        rl05_both__hint
    ),
    rl_f2_with_main_file(),
    ["rev-list", "main"],
    "ambiguous argument 'main': both revision and filename",
    RL05_HINT_A
);
rl_refusal_gates!(
    Th,
    (
        rl05_rev_after_path__msg,
        rl05_rev_after_path__code,
        rl05_rev_after_path__exit,
        rl05_rev_after_path__stdout,
        rl05_rev_after_path__json,
        rl05_rev_after_path__machine_lines,
        rl05_rev_after_path__machine_json,
        rl05_rev_after_path__hint
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "HEAD~1"],
    "HEAD~1: no such path in the working tree.",
    RL05_HINT_B
);

// 2 T-type refusal families (14 gates)
rl_refusal_gates!(
    T,
    (
        rl05_bad_before_dashdash__msg,
        rl05_bad_before_dashdash__code,
        rl05_bad_before_dashdash__exit,
        rl05_bad_before_dashdash__stdout,
        rl05_bad_before_dashdash__json,
        rl05_bad_before_dashdash__machine_lines,
        rl05_bad_before_dashdash__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "--", "foo"],
    "bad revision 'wanted_file'"
);
rl_refusal_gates!(
    T,
    (
        rl05_bad_exclusion__msg,
        rl05_bad_exclusion__code,
        rl05_bad_exclusion__exit,
        rl05_bad_exclusion__stdout,
        rl05_bad_exclusion__json,
        rl05_bad_exclusion__machine_lines,
        rl05_bad_exclusion__machine_json
    ),
    rl_f2(),
    ["rev-list", "^badref", "HEAD"],
    "bad revision '^badref'"
);

// 4 U-type refusal families: option after implicit path (28 gates)
rl_refusal_gates!(
    U,
    (
        rl05_option_after_path_all__msg,
        rl05_option_after_path_all__code,
        rl05_option_after_path_all__exit,
        rl05_option_after_path_all__stdout,
        rl05_option_after_path_all__json,
        rl05_option_after_path_all__machine_lines,
        rl05_option_after_path_all__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "--all"],
    "option '--all' must come before non-option arguments"
);
rl_refusal_gates!(
    U,
    (
        rl05_option_after_path_not__msg,
        rl05_option_after_path_not__code,
        rl05_option_after_path_not__exit,
        rl05_option_after_path_not__stdout,
        rl05_option_after_path_not__json,
        rl05_option_after_path_not__machine_lines,
        rl05_option_after_path_not__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "--not"],
    "option '--not' must come before non-option arguments"
);
rl_refusal_gates!(
    U,
    (
        rl05_option_after_path_value__msg,
        rl05_option_after_path_value__code,
        rl05_option_after_path_value__exit,
        rl05_option_after_path_value__stdout,
        rl05_option_after_path_value__json,
        rl05_option_after_path_value__machine_lines,
        rl05_option_after_path_value__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "--max-count=1"],
    "option '--max-count=1' must come before non-option arguments"
);
rl_refusal_gates!(
    U,
    (
        rl05_option_after_path_separated__msg,
        rl05_option_after_path_separated__code,
        rl05_option_after_path_separated__exit,
        rl05_option_after_path_separated__stdout,
        rl05_option_after_path_separated__json,
        rl05_option_after_path_separated__machine_lines,
        rl05_option_after_path_separated__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file", "-n", "1"],
    "option '-n' must come before non-option arguments"
);

// 1 I-type refusal family: stat failure fault injection (7 gates)
rl_refusal_gates!(
    I,
    (
        rl05_stat_failure__msg,
        rl05_stat_failure__code,
        rl05_stat_failure__exit,
        rl05_stat_failure__stdout,
        rl05_stat_failure__json,
        rl05_stat_failure__machine_lines,
        rl05_stat_failure__machine_json
    ),
    rl_f2(),
    ["rev-list", "HEAD", "wanted_file"],
    [
        ("LIBRA_TEST", "1"),
        ("LIBRA_TEST_REV_LIST_FAIL_STAT", "wanted_file"),
    ],
    "failed to stat 'wanted_file': injected by LIBRA_TEST_REV_LIST_FAIL_STAT"
);

// 8 success gates
#[test]
fn rl05_path_after_rev() {
    let fx = rl_f2();
    let implicit = fx.run(&["rev-list", "HEAD", "wanted_file"]);
    assert_cli_success(&implicit, "rev-list HEAD wanted_file");
    let explicit = fx.run(&["rev-list", "HEAD", "--", "wanted_file"]);
    assert_cli_success(&explicit, "rev-list HEAD -- wanted_file");
    assert_eq!(implicit.stdout, explicit.stdout);
}

#[test]
fn rl05_objects_path() {
    let fx = rl_f2();
    let implicit = fx.run(&["rev-list", "--objects", "HEAD", "wanted_file"]);
    assert_cli_success(&implicit, "rev-list --objects HEAD wanted_file");
    let explicit = fx.run(&["rev-list", "--objects", "HEAD", "--", "wanted_file"]);
    assert_cli_success(&explicit, "rev-list --objects HEAD -- wanted_file");
    assert_eq!(implicit.stdout, explicit.stdout);
}

#[test]
fn rl05_untracked_dir() {
    let fx = rl_f2_with_untracked_dir();
    let out = fx.run(&["rev-list", "HEAD", "d"]);
    assert_cli_success(&out, "rev-list HEAD d");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl05_path_only_defaults_head() {
    let fx = rl_f2();
    let implicit = fx.run(&["rev-list", "wanted_file"]);
    assert_cli_success(&implicit, "rev-list wanted_file");
    let explicit = fx.run(&["rev-list", "HEAD", "--", "wanted_file"]);
    assert_cli_success(&explicit, "rev-list HEAD -- wanted_file");
    assert_eq!(implicit.stdout, explicit.stdout);
}

#[test]
fn rl05_dotdot_is_path() {
    let fx = rl_f2();
    let dotdot = fx.run_in_subdir("foo", &["rev-list", "HEAD", ".."]);
    assert_cli_success(&dotdot, "rev-list HEAD .. in foo/");
    let full = fx.run_in_subdir("foo", &["rev-list", "HEAD"]);
    assert_cli_success(&full, "rev-list HEAD in foo/");
    assert_eq!(dotdot.stdout, full.stdout);
}

#[test]
fn rl05_dotdot_with_dashdash_is_range() {
    let fx = rl_f2();
    let out = fx.run_in_subdir("foo", &["rev-list", "HEAD", "..", "--"]);
    assert_cli_success(&out, "rev-list HEAD .. -- in foo/");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl05_subdir_relative_path() {
    let fx = rl_f2();
    let implicit = fx.run_in_subdir("foo", &["rev-list", "HEAD", "file"]);
    assert_cli_success(&implicit, "rev-list HEAD file in foo/");
    let explicit = fx.run_in_subdir("foo", &["rev-list", "HEAD", "--", "file"]);
    assert_cli_success(&explicit, "rev-list HEAD -- file in foo/");
    assert_eq!(implicit.stdout, explicit.stdout);
}

#[test]
fn rl05_global_option_after_path() {
    let fx = rl_f2();
    let trailing = fx.run(&["rev-list", "HEAD", "wanted_file", "--json"]);
    assert_cli_success(&trailing, "rev-list HEAD wanted_file --json");
    let leading = fx.run(&["--json", "rev-list", "HEAD", "--", "wanted_file"]);
    assert_cli_success(&leading, "--json rev-list HEAD -- wanted_file");
    let trailing_json: serde_json::Value =
        serde_json::from_slice(&trailing.stdout).expect("parse trailing --json stdout");
    let leading_json: serde_json::Value =
        serde_json::from_slice(&leading.stdout).expect("parse leading --json stdout");
    assert_eq!(trailing_json["data"], leading_json["data"]);
}

// ===========================================================================
// RL-06 & RL-07 fixture `rl_f6()` (GC-RL-04) and gates
// ===========================================================================

/// GC-RL-04 fixture `rl_f6()`:
/// - Source repo commits `m1` -> `r1`, cloned into target (`origin/main` = `r1`).
/// - Target resets `main` hard to `m1`, then commits `m2` (`r1` reachable only via remote-tracking ref).
/// - Branches `feat` (`f1`) and `sub/x` (`x1`) branch off `m1`.
/// - Temporary branch off `m1` commits `tg`, tagged with lightweight tag `t1`, then deleted (`tg` reachable only via tag).
/// - `HEAD` is on `main` (`m2`); timestamps strictly increase.
fn rl_f6() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f6 tempdir");
    let src_dir = root.path().join("src");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&src_dir).expect("create src_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let home = home_dir.to_string_lossy().to_string();
    let xdg = xdg_dir.to_string_lossy().to_string();
    let global_s = global_db.to_string_lossy().to_string();
    let system_s = system_db.to_string_lossy().to_string();
    let base_env: [(&str, &str); 4] = [
        ("HOME", &home),
        ("XDG_CONFIG_HOME", &xdg),
        ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
        ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
    ];

    let run_src_commit = |file: &str, body: &str, msg: &str, ts: u64| {
        fs::write(src_dir.join(file), body).expect("write src file");
        assert_cli_success(
            &run_libra_command_with_env(&["add", file], &src_dir, &base_env),
            "src add",
        );
        let date = format!("{ts} +0000");
        assert_cli_success(
            &run_libra_command_with_env(
                &["commit", "-m", msg, "--no-verify"],
                &src_dir,
                &[
                    ("HOME", &home),
                    ("XDG_CONFIG_HOME", &xdg),
                    ("LIBRA_CONFIG_GLOBAL_DB", &global_s),
                    ("LIBRA_CONFIG_SYSTEM_DB", &system_s),
                    ("GIT_AUTHOR_DATE", &date),
                    ("GIT_COMMITTER_DATE", &date),
                    ("GIT_AUTHOR_NAME", "RL Tester"),
                    ("GIT_AUTHOR_EMAIL", "rl@example.com"),
                    ("GIT_COMMITTER_NAME", "RL Tester"),
                    ("GIT_COMMITTER_EMAIL", "rl@example.com"),
                ],
            ),
            msg,
        );
    };

    assert_cli_success(
        &run_libra_command_with_env(&["init", "--initial-branch=main"], &src_dir, &base_env),
        "init src",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "RL Tester"], &src_dir, &base_env),
        "src config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "user.email", "rl@example.com"],
            &src_dir,
            &base_env,
        ),
        "src config user.email",
    );
    run_src_commit("base.txt", "m1\n", "m1", 1_700_000_100);
    run_src_commit("remote.txt", "r1\n", "r1", 1_700_000_200);

    let src_url = format!("file://{}", src_dir.display());
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "clone",
                &src_url,
                repo_dir.to_str().expect("repo_dir utf-8"),
            ],
            root.path(),
            &base_env,
        ),
        "clone src into repo",
    );

    let fixture = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(
        &fixture.run(&["config", "user.name", "RL Tester"]),
        "dst config user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "rl@example.com"]),
        "dst config user.email",
    );

    // Reset main back to m1 so r1 is reachable ONLY via refs/remotes/origin/main.
    assert_cli_success(&fixture.run(&["reset", "--hard", "HEAD~1"]), "reset to m1");
    let m1 = fixture.rev_parse("HEAD");

    // Commit m2 on main.
    fs::write(fixture.repo_dir.join("main.txt"), "m2\n").expect("write main.txt");
    assert_cli_success(&fixture.run(&["add", "main.txt"]), "add main.txt");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "m2", "--no-verify"], 1_700_000_300),
        "commit m2",
    );

    // Branch feat from m1 -> commit f1.
    assert_cli_success(
        &fixture.run(&["switch", "-c", "feat", &m1]),
        "create branch feat",
    );
    fs::write(fixture.repo_dir.join("feat.txt"), "f1\n").expect("write feat.txt");
    assert_cli_success(&fixture.run(&["add", "feat.txt"]), "add feat.txt");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "f1", "--no-verify"], 1_700_000_400),
        "commit f1",
    );

    // Branch sub/x from m1 -> commit x1.
    assert_cli_success(
        &fixture.run(&["switch", "-c", "sub/x", &m1]),
        "create branch sub/x",
    );
    fs::write(fixture.repo_dir.join("subx.txt"), "x1\n").expect("write subx.txt");
    assert_cli_success(&fixture.run(&["add", "subx.txt"]), "add subx.txt");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "x1", "--no-verify"], 1_700_000_500),
        "commit x1",
    );

    // Temporary branch from m1 -> commit tg -> lightweight tag t1 -> delete temp branch.
    assert_cli_success(
        &fixture.run(&["switch", "-c", "tmp-tag", &m1]),
        "create tmp-tag",
    );
    fs::write(fixture.repo_dir.join("tag.txt"), "tg\n").expect("write tag.txt");
    assert_cli_success(&fixture.run(&["add", "tag.txt"]), "add tag.txt");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "tg", "--no-verify"], 1_700_000_600),
        "commit tg",
    );
    assert_cli_success(&fixture.run(&["tag", "t1"]), "create lightweight tag t1");
    assert_cli_success(&fixture.run(&["switch", "main"]), "switch back to main");
    assert_cli_success(
        &fixture.run(&["branch", "-D", "tmp-tag"]),
        "delete tmp-tag branch",
    );

    fixture
}

// --- RL-06: 10 integration gates ---

#[test]
fn rl06_not_basic() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "main", "--not", "feat"]);
    assert_cli_success(&got, "rev-list main --not feat");
    let expected = fx.run(&["rev-list", "main", "^feat"]);
    assert_cli_success(&expected, "rev-list main ^feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_not_twice() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "main", "--not", "--not", "feat"]);
    assert_cli_success(&got, "rev-list main --not --not feat");
    let expected = fx.run(&["rev-list", "main", "feat"]);
    assert_cli_success(&expected, "rev-list main feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_not_leading() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "main", "feat"]);
    assert_cli_success(&got, "rev-list --not main feat");
    assert!(got.stdout.is_empty());
}

#[test]
fn rl06_not_caret() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "^main", "feat"]);
    assert_cli_success(&got, "rev-list --not ^main feat");
    let expected = fx.run(&["rev-list", "main", "^feat"]);
    assert_cli_success(&expected, "rev-list main ^feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_all_not_all() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--all", "--not", "--all"]);
    assert_cli_success(&got, "rev-list --all --not --all");
    assert!(got.stdout.is_empty());
}

#[test]
fn rl06_all_not_feat() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--all", "--not", "feat"]);
    assert_cli_success(&got, "rev-list --all --not feat");
    let expected = fx.run(&["rev-list", "--all", "^feat"]);
    assert_cli_success(&expected, "rev-list --all ^feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_not_two_dot() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "main..feat"]);
    assert_cli_success(&got, "rev-list --not main..feat");
    let expected = fx.run(&["rev-list", "main", "^feat"]);
    assert_cli_success(&expected, "rev-list main ^feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_not_three_dot() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "main...feat"]);
    assert_cli_success(&got, "rev-list --not main...feat");
    assert!(got.stdout.is_empty());
}

#[test]
fn rl06_not_open_left() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "..feat"]);
    assert_cli_success(&got, "rev-list --not ..feat");
    let expected = fx.run(&["rev-list", "HEAD", "^feat"]);
    assert_cli_success(&expected, "rev-list HEAD ^feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl06_not_open_right() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--not", "feat.."]);
    assert_cli_success(&got, "rev-list --not feat..");
    let expected = fx.run(&["rev-list", "feat", "^HEAD"]);
    assert_cli_success(&expected, "rev-list feat ^HEAD");
    assert_eq!(got.stdout, expected.stdout);
}

// --- RL-07: 16 integration gates ---

#[test]
fn rl07_branches() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--branches"]);
    assert_cli_success(&got, "rev-list --branches");
    let expected = fx.run(&["rev-list", "main", "feat", "sub/x"]);
    assert_cli_success(&expected, "rev-list main feat sub/x");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_branches_glob() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--branches=sub/*"]);
    assert_cli_success(&got, "rev-list --branches=sub/*");
    let expected = fx.run(&["rev-list", "sub/x"]);
    assert_cli_success(&expected, "rev-list sub/x");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_branches_prefix() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--branches=sub"]);
    assert_cli_success(&got, "rev-list --branches=sub");
    let expected = fx.run(&["rev-list", "sub/x"]);
    assert_cli_success(&expected, "rev-list sub/x");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_all_includes_remote_only() {
    let fx = rl_f6();
    let r1 = fx.rev_parse("origin/main");
    let got = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&got, "rev-list --all");
    let stdout = String::from_utf8_lossy(&got.stdout);
    assert!(
        stdout.lines().any(|line| line == r1),
        "expected --all to contain remote-only commit {r1}, got:\n{stdout}"
    );
}

#[test]
fn rl07_all_includes_tag_only() {
    let fx = rl_f6();
    let tg = fx.rev_parse("t1");
    let got = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&got, "rev-list --all");
    let stdout = String::from_utf8_lossy(&got.stdout);
    assert!(
        stdout.lines().any(|line| line == tg),
        "expected --all to contain tag-only commit {tg}, got:\n{stdout}"
    );
}

#[test]
fn rl07_tags() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--tags"]);
    assert_cli_success(&got, "rev-list --tags");
    let expected = fx.run(&["rev-list", "t1"]);
    assert_cli_success(&expected, "rev-list t1");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_remotes() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--remotes"]);
    assert_cli_success(&got, "rev-list --remotes");
    let expected = fx.run(&["rev-list", "origin/main"]);
    assert_cli_success(&expected, "rev-list origin/main");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_glob_short() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--glob=heads/f*"]);
    assert_cli_success(&got, "rev-list --glob=heads/f*");
    let expected = fx.run(&["rev-list", "feat"]);
    assert_cli_success(&expected, "rev-list feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_star_all() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--exclude=*", "--all"]);
    assert_cli_success(&got, "rev-list --exclude=* --all");
    assert!(got.stdout.is_empty());
}

#[test]
fn rl07_exclude_remotes_all() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--exclude=refs/remotes/*", "--all"]);
    assert_cli_success(&got, "rev-list --exclude=refs/remotes/* --all");
    let expected = fx.run(&["rev-list", "--branches", "--tags"]);
    assert_cli_success(&expected, "rev-list --branches --tags");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_short_branches() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--exclude=sub/*", "--branches"]);
    assert_cli_success(&got, "rev-list --exclude=sub/* --branches");
    let expected = fx.run(&["rev-list", "main", "feat"]);
    assert_cli_success(&expected, "rev-list main feat");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_full_glob() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--exclude=refs/heads/f*", "--glob=refs/heads/*"]);
    assert_cli_success(&got, "rev-list --exclude=refs/heads/f* --glob=refs/heads/*");
    let expected = fx.run(&["rev-list", "main", "sub/x"]);
    assert_cli_success(&expected, "rev-list main sub/x");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_after_ignored() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--all", "--exclude=refs/heads/*"]);
    assert_cli_success(&got, "rev-list --all --exclude=refs/heads/*");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_accumulate() {
    let fx = rl_f6();
    let got = fx.run(&[
        "rev-list",
        "--exclude=refs/remotes/*",
        "--exclude=refs/tags/*",
        "--all",
    ]);
    assert_cli_success(
        &got,
        "rev-list --exclude=refs/remotes/* --exclude=refs/tags/* --all",
    );
    let expected = fx.run(&["rev-list", "--branches"]);
    assert_cli_success(&expected, "rev-list --branches");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_keeps_head() {
    let fx = rl_f6();
    let got = fx.run(&["rev-list", "--exclude=r*", "--all"]);
    assert_cli_success(&got, "rev-list --exclude=r* --all");
    let expected = fx.run(&["rev-list", "HEAD"]);
    assert_cli_success(&expected, "rev-list HEAD");
    assert_eq!(got.stdout, expected.stdout);
}

#[test]
fn rl07_exclude_cleared_by_use() {
    let fx = rl_f6();
    let got = fx.run(&[
        "rev-list",
        "--exclude=feat",
        "--branches",
        "--exclude=main",
        "--branches",
    ]);
    assert_cli_success(
        &got,
        "rev-list --exclude=feat --branches --exclude=main --branches",
    );
    let expected = fx.run(&["rev-list", "--branches"]);
    assert_cli_success(&expected, "rev-list --branches");
    assert_eq!(got.stdout, expected.stdout);
}

fn assert_glob_extra_namespaces(backend: &str) {
    let root = TempDir::new().expect("create tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::create_dir_all(&home_dir).expect("mkdir home");
    fs::create_dir_all(&xdg_dir).expect("mkdir xdg");

    let home = home_dir.to_string_lossy().to_string();
    let xdg = xdg_dir.to_string_lossy().to_string();
    let global_db_s = global_db.to_string_lossy().to_string();
    let system_db_s = system_db.to_string_lossy().to_string();
    let env = [
        ("HOME", home.as_str()),
        ("XDG_CONFIG_HOME", xdg.as_str()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db_s.as_str()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_db_s.as_str()),
        ("LIBRA_STORAGE_BACKEND", backend),
    ];

    assert_cli_success(
        &run_libra_command_with_env(&["init"], &repo_dir, &env),
        "init repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "RL Tester"], &repo_dir, &env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "rl@example.com"], &repo_dir, &env),
        "config user.email",
    );

    // Commit m1 on main.
    fs::write(repo_dir.join("base.txt"), "m1\n").expect("write base.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &repo_dir, &env),
        "add base.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m1", "--no-verify"], &repo_dir, &env),
        "commit m1",
    );
    let m1 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();

    // Commit m2 on main.
    fs::write(repo_dir.join("base.txt"), "m2\n").expect("write base.txt v2");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &repo_dir, &env),
        "add base.txt v2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "m2", "--no-verify"], &repo_dir, &env),
        "commit m2",
    );
    let m2 = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();

    // Create two commits unreachable from main/tags/remotes: `repl_c` and `notes_c`.
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "tmp-repl", &m1], &repo_dir, &env),
        "switch -c tmp-repl",
    );
    fs::write(repo_dir.join("repl.txt"), "repl\n").expect("write repl.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "repl.txt"], &repo_dir, &env),
        "add repl.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "repl", "--no-verify"], &repo_dir, &env),
        "commit repl",
    );
    let repl_c = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "tmp-notes", &m1], &repo_dir, &env),
        "switch -c tmp-notes",
    );
    fs::write(repo_dir.join("notes.txt"), "notes\n").expect("write notes.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "notes.txt"], &repo_dir, &env),
        "add notes.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "notes", "--no-verify"], &repo_dir, &env),
        "commit notes",
    );
    let notes_c = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();

    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], &repo_dir, &env),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "-D", "tmp-repl"], &repo_dir, &env),
        "delete tmp-repl",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "-D", "tmp-notes"], &repo_dir, &env),
        "delete tmp-notes",
    );

    // Wire refs/replace/<m2> -> repl_c via `libra replace`, plus a blob replacement
    // to ensure non-commit replace refs do not break commit walks.
    assert_cli_success(
        &run_libra_command_with_env(&["replace", &m2, &repl_c], &repo_dir, &env),
        "libra replace commit",
    );
    let blob1_out = run_libra_command_with_stdin_and_env(
        &["hash-object", "-w", "--stdin"],
        &repo_dir,
        "blob-one\n",
        &env,
    );
    assert_cli_success(&blob1_out, "hash-object blob1");
    let blob1 = String::from_utf8_lossy(&blob1_out.stdout)
        .trim()
        .to_string();
    let blob2_out = run_libra_command_with_stdin_and_env(
        &["hash-object", "-w", "--stdin"],
        &repo_dir,
        "blob-two\n",
        &env,
    );
    assert_cli_success(&blob2_out, "hash-object blob2");
    let blob2 = String::from_utf8_lossy(&blob2_out.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["replace", &blob1, &blob2], &repo_dir, &env),
        "libra replace blob",
    );

    // Create loose refs under refs/notes/* and refs/custom/*.
    let notes_dir = repo_dir.join(".libra/refs/notes");
    fs::create_dir_all(&notes_dir).expect("mkdir refs/notes");
    fs::write(notes_dir.join("commits"), format!("{notes_c}\n")).expect("write refs/notes/commits");

    let custom_dir = repo_dir.join(".libra/refs/custom");
    fs::create_dir_all(&custom_dir).expect("mkdir refs/custom");
    fs::write(custom_dir.join("topic"), format!("{notes_c}\n")).expect("write refs/custom/topic");

    // --glob=refs/replace/* and short --glob=replace/* must walk repl_c.
    let glob_replace =
        run_libra_command_with_env(&["rev-list", "--glob=refs/replace/*"], &repo_dir, &env);
    assert_cli_success(&glob_replace, "rev-list --glob=refs/replace/*");
    let glob_replace_stdout = String::from_utf8_lossy(&glob_replace.stdout);
    assert!(
        glob_replace_stdout.contains(&repl_c),
        "expected --glob=refs/replace/* to include {repl_c}, got:\n{glob_replace_stdout}"
    );
    assert!(
        !glob_replace_stdout.contains(&notes_c),
        "expected --glob=refs/replace/* not to include {notes_c}, got:\n{glob_replace_stdout}"
    );

    let glob_replace_short =
        run_libra_command_with_env(&["rev-list", "--glob=replace/*"], &repo_dir, &env);
    assert_cli_success(&glob_replace_short, "rev-list --glob=replace/*");
    assert_eq!(glob_replace.stdout, glob_replace_short.stdout);

    // --glob=refs/notes/* and --glob=refs/custom/* must walk notes_c.
    let glob_notes =
        run_libra_command_with_env(&["rev-list", "--glob=refs/notes/*"], &repo_dir, &env);
    assert_cli_success(&glob_notes, "rev-list --glob=refs/notes/*");
    let glob_notes_stdout = String::from_utf8_lossy(&glob_notes.stdout);
    assert!(
        glob_notes_stdout.contains(&notes_c),
        "expected --glob=refs/notes/* to include {notes_c}, got:\n{glob_notes_stdout}"
    );

    let glob_custom =
        run_libra_command_with_env(&["rev-list", "--glob=refs/custom/*"], &repo_dir, &env);
    assert_cli_success(&glob_custom, "rev-list --glob=refs/custom/*");
    assert_eq!(glob_notes.stdout, glob_custom.stdout);

    // --branches stays strictly scoped to refs/heads/*.
    let branches_only = run_libra_command_with_env(&["rev-list", "--branches"], &repo_dir, &env);
    assert_cli_success(&branches_only, "rev-list --branches");
    let branches_stdout = String::from_utf8_lossy(&branches_only.stdout);
    assert!(
        !branches_stdout.contains(&notes_c),
        "--branches must not include refs/notes/* or refs/custom/*: {branches_stdout}"
    );

    // --all covers all refs under refs/ (including extra namespaces) and skips blob replacements cleanly.
    let all_out = run_libra_command_with_env(&["rev-list", "--all"], &repo_dir, &env);
    assert_cli_success(&all_out, "rev-list --all");
    let all_stdout = String::from_utf8_lossy(&all_out.stdout);
    assert!(
        all_stdout.contains(&repl_c) && all_stdout.contains(&notes_c),
        "expected --all to include repl_c and notes_c, got:\n{all_stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn rl07_glob_extra_namespaces_sqlite() {
    assert_glob_extra_namespaces("sqlite");
}

#[cfg(feature = "storage-redb")]
#[test]
fn rl07_glob_extra_namespaces_redb() {
    assert_glob_extra_namespaces("redb");
}

#[cfg(unix)]
#[test]
fn rl07_loose_refs_skip_symlinks_unix() {
    use std::os::unix::fs::symlink;

    let fx = rl_f1();
    let m1 = fx.rev_parse("HEAD~4");

    // Create two unreachable commits: `valid_c` (inside refs/custom/valid) and
    // `ext_c` (placed outside .libra/refs/ and referenced only via symlinks).
    assert_cli_success(
        &fx.run(&["switch", "-c", "tmp-valid", &m1]),
        "switch -c tmp-valid",
    );
    fs::write(fx.repo_dir.join("valid.txt"), "valid\n").expect("write valid.txt");
    assert_cli_success(&fx.run(&["add", "valid.txt"]), "add valid.txt");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "valid", "--no-verify"], 1_700_000_700),
        "commit valid",
    );
    let valid_c = fx.rev_parse("HEAD");

    assert_cli_success(
        &fx.run(&["switch", "-c", "tmp-ext", &m1]),
        "switch -c tmp-ext",
    );
    fs::write(fx.repo_dir.join("ext.txt"), "ext\n").expect("write ext.txt");
    assert_cli_success(&fx.run(&["add", "ext.txt"]), "add ext.txt");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "ext", "--no-verify"], 1_700_000_800),
        "commit ext",
    );
    let ext_c = fx.rev_parse("HEAD");

    assert_cli_success(&fx.run(&["switch", "main"]), "switch main");
    assert_cli_success(&fx.run(&["branch", "-D", "tmp-valid"]), "delete tmp-valid");
    assert_cli_success(&fx.run(&["branch", "-D", "tmp-ext"]), "delete tmp-ext");

    let refs_dir = fx.repo_dir.join(".libra/refs");
    let custom_dir = refs_dir.join("custom");
    fs::create_dir_all(&custom_dir).expect("mkdir refs/custom");
    fs::write(custom_dir.join("valid"), format!("{valid_c}\n")).expect("write refs/custom/valid");

    let external_dir = fx._root.path().join("outside_refs");
    fs::create_dir_all(&external_dir).expect("mkdir outside_refs");
    let external_file = external_dir.join("secret");
    fs::write(&external_file, format!("{ext_c}\n")).expect("write outside_refs/secret");

    // Plant a self-looping symlink, a parent-looping symlink, an external directory
    // symlink, and a symlinked loose ref file under .libra/refs/.
    symlink(".", refs_dir.join("loop")).expect("symlink self loop");
    symlink("..", custom_dir.join("parent_loop")).expect("symlink parent loop");
    symlink(&external_dir, refs_dir.join("escape")).expect("symlink external dir");
    symlink(&external_file, custom_dir.join("linked_ref")).expect("symlink external file");

    let glob_out = fx.run(&["rev-list", "--glob=refs/*"]);
    assert_cli_success(&glob_out, "rev-list --glob=refs/* with symlinks");
    let glob_stdout = String::from_utf8_lossy(&glob_out.stdout);
    assert!(
        glob_stdout.contains(&valid_c),
        "expected --glob=refs/* to include valid loose ref {valid_c}, got:\n{glob_stdout}"
    );
    assert!(
        !glob_stdout.contains(&ext_c),
        "expected --glob=refs/* to skip symlinked target {ext_c}, got:\n{glob_stdout}"
    );

    let all_out = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&all_out, "rev-list --all with symlinks");
    let all_stdout = String::from_utf8_lossy(&all_out.stdout);
    assert!(
        all_stdout.contains(&valid_c),
        "expected --all to include valid loose ref {valid_c}, got:\n{all_stdout}"
    );
    assert!(
        !all_stdout.contains(&ext_c),
        "expected --all to skip symlinked target {ext_c}, got:\n{all_stdout}"
    );
}

fn assert_remotes_include_unconfigured_and_loose(backend: &str) {
    let root = TempDir::new().expect("create tempdir");
    let src_dir = root.path().join("src");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&src_dir).expect("mkdir src");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::create_dir_all(&home_dir).expect("mkdir home");
    fs::create_dir_all(&xdg_dir).expect("mkdir xdg");

    let home = home_dir.to_string_lossy().to_string();
    let xdg = xdg_dir.to_string_lossy().to_string();
    let global_db_s = global_db.to_string_lossy().to_string();
    let system_db_s = system_db.to_string_lossy().to_string();
    let env = [
        ("HOME", home.as_str()),
        ("XDG_CONFIG_HOME", xdg.as_str()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db_s.as_str()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_db_s.as_str()),
        ("LIBRA_STORAGE_BACKEND", backend),
    ];

    // Create source repo with branch `feat` -> unique commit `orphan_c`.
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--initial-branch=main"], &src_dir, &env),
        "init src",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "RL Tester"], &src_dir, &env),
        "src config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "rl@example.com"], &src_dir, &env),
        "src config user.email",
    );
    fs::write(src_dir.join("base.txt"), "base\n").expect("write src base.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &src_dir, &env),
        "src add base.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "src base", "--no-verify"], &src_dir, &env),
        "src commit base",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "feat"], &src_dir, &env),
        "src switch -c feat",
    );
    fs::write(src_dir.join("feat.txt"), "orphan\n").expect("write src feat.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "feat.txt"], &src_dir, &env),
        "src add feat.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "orphan feat", "--no-verify"],
            &src_dir,
            &env,
        ),
        "src commit orphan feat",
    );
    let orphan_c = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &src_dir, &env).stdout,
    )
    .trim()
    .to_string();

    // Initialize target repo, fetch from `orphan`, then remove all `remote.orphan.*` config
    // so `refs/remotes/orphan/feat` remains in storage with no matching remote config.
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--initial-branch=main"], &repo_dir, &env),
        "init target repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "RL Tester"], &repo_dir, &env),
        "repo config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "rl@example.com"], &repo_dir, &env),
        "repo config user.email",
    );
    fs::write(repo_dir.join("local.txt"), "local\n").expect("write local.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "local.txt"], &repo_dir, &env),
        "add local.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "local init", "--no-verify"],
            &repo_dir,
            &env,
        ),
        "commit local init",
    );
    let local_init = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();

    let src_str = src_dir.to_string_lossy().to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["remote", "add", "orphan", &src_str], &repo_dir, &env),
        "remote add orphan",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["fetch", "orphan"], &repo_dir, &env),
        "fetch orphan",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--unset-all", "remote.orphan.url"],
            &repo_dir,
            &env,
        ),
        "unset remote.orphan.url",
    );
    let _ = run_libra_command_with_env(
        &["config", "--unset-all", "remote.orphan.fetch"],
        &repo_dir,
        &env,
    );

    // Also add an unreachable commit referenced only by a loose `refs/remotes/loose_orphan/topic`.
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "tmp-loose", &local_init], &repo_dir, &env),
        "switch -c tmp-loose",
    );
    fs::write(repo_dir.join("loose.txt"), "loose\n").expect("write loose.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "loose.txt"], &repo_dir, &env),
        "add loose.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["commit", "-m", "loose remote", "--no-verify"],
            &repo_dir,
            &env,
        ),
        "commit loose remote",
    );
    let loose_c = String::from_utf8_lossy(
        &run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env).stdout,
    )
    .trim()
    .to_string();
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], &repo_dir, &env),
        "switch main",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["branch", "-D", "tmp-loose"], &repo_dir, &env),
        "delete tmp-loose",
    );
    let loose_remote_dir = repo_dir.join(".libra/refs/remotes/loose_orphan");
    fs::create_dir_all(&loose_remote_dir).expect("mkdir refs/remotes/loose_orphan");
    fs::write(loose_remote_dir.join("topic"), format!("{loose_c}\n"))
        .expect("write refs/remotes/loose_orphan/topic");

    // Verify `orphan` is no longer configured.
    let remote_list = run_libra_command_with_env(&["remote"], &repo_dir, &env);
    assert_cli_success(&remote_list, "libra remote");
    assert!(
        !String::from_utf8_lossy(&remote_list.stdout).contains("orphan"),
        "expected remote `orphan` to be unconfigured, got: {}",
        String::from_utf8_lossy(&remote_list.stdout)
    );

    // `--remotes` must include both stored unconfigured `orphan/feat` and loose `loose_orphan/topic`.
    let remotes_out = run_libra_command_with_env(&["rev-list", "--remotes"], &repo_dir, &env);
    assert_cli_success(&remotes_out, "rev-list --remotes");
    let remotes_stdout = String::from_utf8_lossy(&remotes_out.stdout);
    assert!(
        remotes_stdout.contains(&orphan_c),
        "expected --remotes ({backend}) to include retained orphan/feat {orphan_c}, got:\n{remotes_stdout}"
    );
    assert!(
        remotes_stdout.contains(&loose_c),
        "expected --remotes ({backend}) to include loose loose_orphan/topic {loose_c}, got:\n{remotes_stdout}"
    );

    // `--remotes=orphan/*` must match the retained unconfigured remote ref and exclude loose_orphan.
    let orphan_out =
        run_libra_command_with_env(&["rev-list", "--remotes=orphan/*"], &repo_dir, &env);
    assert_cli_success(&orphan_out, "rev-list --remotes=orphan/*");
    let orphan_stdout = String::from_utf8_lossy(&orphan_out.stdout);
    assert!(
        orphan_stdout.contains(&orphan_c),
        "expected --remotes=orphan/* ({backend}) to include {orphan_c}, got:\n{orphan_stdout}"
    );
    assert!(
        !orphan_stdout.contains(&loose_c),
        "expected --remotes=orphan/* ({backend}) not to include {loose_c}, got:\n{orphan_stdout}"
    );

    // `--remotes=loose_orphan/*` must match the loose remote ref.
    let loose_out =
        run_libra_command_with_env(&["rev-list", "--remotes=loose_orphan/*"], &repo_dir, &env);
    assert_cli_success(&loose_out, "rev-list --remotes=loose_orphan/*");
    let loose_stdout = String::from_utf8_lossy(&loose_out.stdout);
    assert!(
        loose_stdout.contains(&loose_c),
        "expected --remotes=loose_orphan/* ({backend}) to include {loose_c}, got:\n{loose_stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn rl07_remotes_include_unconfigured_and_loose_sqlite() {
    assert_remotes_include_unconfigured_and_loose("sqlite");
}

#[cfg(feature = "storage-redb")]
#[test]
fn rl07_remotes_include_unconfigured_and_loose_redb() {
    assert_remotes_include_unconfigured_and_loose("redb");
}

fn assert_branch_named_refs_prefix(backend: &str) {
    let root = TempDir::new().expect("create tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("mkdir repo");
    fs::create_dir_all(&home_dir).expect("mkdir home");
    fs::create_dir_all(&xdg_dir).expect("mkdir xdg");

    let home = home_dir.to_string_lossy().to_string();
    let xdg = xdg_dir.to_string_lossy().to_string();
    let global_db_s = global_db.to_string_lossy().to_string();
    let system_db_s = system_db.to_string_lossy().to_string();
    let env = [
        ("HOME", home.as_str()),
        ("XDG_CONFIG_HOME", xdg.as_str()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db_s.as_str()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_db_s.as_str()),
        ("LIBRA_STORAGE_BACKEND", backend),
    ];

    assert_cli_success(
        &run_libra_command_with_env(&["init", "--initial-branch=main"], &repo_dir, &env),
        "init repo",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "RL Tester"], &repo_dir, &env),
        "config user.name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "rl@example.com"], &repo_dir, &env),
        "config user.email",
    );

    fs::write(repo_dir.join("base.txt"), "base\n").expect("write base.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "base.txt"], &repo_dir, &env),
        "add base.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "base", "--no-verify"], &repo_dir, &env),
        "commit base",
    );

    // Create a local branch literally named `refs/notes/review` pointing to a unique commit.
    assert_cli_success(
        &run_libra_command_with_env(&["switch", "-c", "refs/notes/review"], &repo_dir, &env),
        "switch -c refs/notes/review",
    );
    fs::write(repo_dir.join("review.txt"), "review\n").expect("write review.txt");
    assert_cli_success(
        &run_libra_command_with_env(&["add", "review.txt"], &repo_dir, &env),
        "add review.txt",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "review", "--no-verify"], &repo_dir, &env),
        "commit review",
    );
    let review_head = run_libra_command_with_env(&["rev-parse", "HEAD"], &repo_dir, &env);
    assert_cli_success(&review_head, "rev-parse review HEAD");
    let review_c = String::from_utf8_lossy(&review_head.stdout)
        .trim()
        .to_string();
    assert!(!review_c.is_empty(), "rev-parse HEAD returned an empty OID");

    assert_cli_success(
        &run_libra_command_with_env(&["switch", "main"], &repo_dir, &env),
        "switch main",
    );

    // `--branches` and `--branches=refs/notes/*` must include `refs/notes/review`.
    let branches_out = run_libra_command_with_env(&["rev-list", "--branches"], &repo_dir, &env);
    assert_cli_success(&branches_out, "rev-list --branches");
    let branches_stdout = String::from_utf8_lossy(&branches_out.stdout);
    assert!(
        branches_stdout.contains(&review_c),
        "expected --branches ({backend}) to include local branch `refs/notes/review` ({review_c}), got:\n{branches_stdout}"
    );

    let branches_pat_out =
        run_libra_command_with_env(&["rev-list", "--branches=refs/notes/*"], &repo_dir, &env);
    assert_cli_success(&branches_pat_out, "rev-list --branches=refs/notes/*");
    let branches_pat_stdout = String::from_utf8_lossy(&branches_pat_out.stdout);
    assert!(
        branches_pat_stdout.contains(&review_c),
        "expected --branches=refs/notes/* ({backend}) to include {review_c}, got:\n{branches_pat_stdout}"
    );

    // Full ref name must be `refs/heads/refs/notes/review`, NOT `refs/notes/review`.
    let glob_heads =
        run_libra_command_with_env(&["rev-list", "--glob=refs/heads/*"], &repo_dir, &env);
    assert_cli_success(&glob_heads, "rev-list --glob=refs/heads/*");
    let glob_heads_stdout = String::from_utf8_lossy(&glob_heads.stdout);
    assert!(
        glob_heads_stdout.contains(&review_c),
        "expected --glob=refs/heads/* ({backend}) to include {review_c}, got:\n{glob_heads_stdout}"
    );

    let glob_exact = run_libra_command_with_env(
        &["rev-list", "--glob=refs/heads/refs/notes/*"],
        &repo_dir,
        &env,
    );
    assert_cli_success(&glob_exact, "rev-list --glob=refs/heads/refs/notes/*");
    let glob_exact_stdout = String::from_utf8_lossy(&glob_exact.stdout);
    assert!(
        glob_exact_stdout.contains(&review_c),
        "expected --glob=refs/heads/refs/notes/* ({backend}) to include {review_c}, got:\n{glob_exact_stdout}"
    );

    let glob_notes =
        run_libra_command_with_env(&["rev-list", "--glob=refs/notes/*"], &repo_dir, &env);
    assert_cli_success(&glob_notes, "rev-list --glob=refs/notes/*");
    let glob_notes_stdout = String::from_utf8_lossy(&glob_notes.stdout);
    assert!(
        !glob_notes_stdout.contains(&review_c),
        "expected --glob=refs/notes/* ({backend}) NOT to misclassify local branch `refs/notes/review`, got:\n{glob_notes_stdout}"
    );
}

#[cfg(feature = "storage-sqlite")]
#[test]
fn rl07_branch_named_refs_prefix_sqlite() {
    assert_branch_named_refs_prefix("sqlite");
}

#[cfg(feature = "storage-redb")]
#[test]
fn rl07_branch_named_refs_prefix_redb() {
    assert_branch_named_refs_prefix("redb");
}

#[test]
fn rl07_deep_nested_tag_chain_and_non_commit_replace() {
    let fx = rl_f1();
    let m1 = fx.rev_parse("HEAD~4");

    // Create an unreachable commit `deep_c`.
    assert_cli_success(
        &fx.run(&["switch", "-c", "tmp-deep", &m1]),
        "switch -c tmp-deep",
    );
    fs::write(fx.repo_dir.join("deep.txt"), "deep\n").expect("write deep.txt");
    assert_cli_success(&fx.run(&["add", "deep.txt"]), "add deep.txt");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "deep", "--no-verify"], 1_700_000_900),
        "commit deep",
    );
    let deep_c = fx.rev_parse("HEAD");
    assert_cli_success(&fx.run(&["switch", "main"]), "switch main");
    assert_cli_success(&fx.run(&["branch", "-D", "tmp-deep"]), "delete tmp-deep");

    // Construct a valid 20-deep chain of annotated tag objects (> old 16 limit).
    let mut target_oid = deep_c.clone();
    let mut target_type = "commit";
    for depth in 1..=20u32 {
        let payload = format!(
            "object {target_oid}\ntype {target_type}\ntag deep-{depth}\ntagger RL Tester <rl@example.com> 1700000900 +0000\n\nnested tag {depth}\n"
        );
        let out = fx.run_with_stdin(&["hash-object", "-t", "tag", "-w", "--stdin"], &payload);
        assert_cli_success(&out, &format!("hash-object tag {depth}"));
        target_oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
        target_type = "tag";
    }

    let custom_dir = fx.repo_dir.join(".libra/refs/custom");
    fs::create_dir_all(&custom_dir).expect("mkdir refs/custom");
    fs::write(custom_dir.join("deep"), format!("{target_oid}\n")).expect("write refs/custom/deep");

    // Also add a valid blob replacement under `refs/replace/*` to confirm non-commit
    // refs are still skipped cleanly.
    let blob1_out = fx.run_with_stdin(&["hash-object", "-w", "--stdin"], "blob-a\n");
    assert_cli_success(&blob1_out, "hash-object blob1");
    let blob1 = String::from_utf8_lossy(&blob1_out.stdout)
        .trim()
        .to_string();
    let blob2_out = fx.run_with_stdin(&["hash-object", "-w", "--stdin"], "blob-b\n");
    assert_cli_success(&blob2_out, "hash-object blob2");
    let blob2 = String::from_utf8_lossy(&blob2_out.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &fx.run(&["replace", &blob1, &blob2]),
        "libra replace blob1 blob2",
    );

    let glob_custom = fx.run(&["rev-list", "--glob=refs/custom/*"]);
    assert_cli_success(&glob_custom, "rev-list --glob=refs/custom/*");
    let glob_custom_stdout = String::from_utf8_lossy(&glob_custom.stdout);
    assert!(
        glob_custom_stdout.contains(&deep_c),
        "expected 20-deep tag chain under refs/custom/deep to include {deep_c}, got:\n{glob_custom_stdout}"
    );

    let all_out = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&all_out, "rev-list --all with 20-deep tag and blob replace");
    let all_stdout = String::from_utf8_lossy(&all_out.stdout);
    assert!(
        all_stdout.contains(&deep_c),
        "expected --all to include {deep_c}, got:\n{all_stdout}"
    );

    // Corrupt/dangling tag target under refs/custom/broken must fail closed with LBR-REPO-002 / exit 128.
    let missing_oid = "1".repeat(deep_c.len());
    let broken_tag_payload = format!(
        "object {missing_oid}\ntype commit\ntag broken-target\ntagger RL Tester <rl@example.com> 1700000901 +0000\n\nbroken tag\n"
    );
    let broken_tag_out = fx.run_with_stdin(
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        &broken_tag_payload,
    );
    assert_cli_success(&broken_tag_out, "hash-object broken tag");
    let broken_tag_oid = String::from_utf8_lossy(&broken_tag_out.stdout)
        .trim()
        .to_string();
    fs::write(custom_dir.join("broken"), format!("{broken_tag_oid}\n"))
        .expect("write refs/custom/broken");

    let broken_out = fx.run(&["rev-list", "--glob=refs/custom/*"]);
    assert_eq!(
        broken_out.status.code(),
        Some(128),
        "expected exit 128 on broken tag chain, stderr:\n{}",
        String::from_utf8_lossy(&broken_out.stderr)
    );
    let broken_stderr = String::from_utf8_lossy(&broken_out.stderr);
    assert!(
        broken_stderr.contains("LBR-REPO-002"),
        "expected LBR-REPO-002 on broken tag chain, got:\n{broken_stderr}"
    );
}

#[cfg(unix)]
#[test]
fn rl07_unreadable_loose_ref_fails_closed_unix() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses DAC 0o000 read permissions; skip if running as root.
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    let fx = rl_f1();
    let head = fx.rev_parse("HEAD");
    let custom_dir = fx.repo_dir.join(".libra/refs/custom");
    fs::create_dir_all(&custom_dir).expect("mkdir refs/custom");
    let secret_ref = custom_dir.join("secret");
    fs::write(&secret_ref, format!("{head}\n")).expect("write refs/custom/secret");
    fs::set_permissions(&secret_ref, fs::Permissions::from_mode(0o000))
        .expect("chmod 000 refs/custom/secret");

    struct RestorePerm(std::path::PathBuf);
    impl Drop for RestorePerm {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
        }
    }
    let _guard = RestorePerm(secret_ref.clone());

    // `--branches` only walks `refs/heads` and MUST NOT touch unrelated `refs/custom/`.
    let branches_out = fx.run(&["rev-list", "--branches"]);
    assert_cli_success(
        &branches_out,
        "rev-list --branches ignores unreadable refs/custom",
    );

    // `--glob=refs/custom/*` and `--all` MUST fail closed on the unreadable loose ref
    // with exit 128 + `LBR-IO-001` instead of silently returning incomplete results.
    for args in [
        &["rev-list", "--glob=refs/custom/*"][..],
        &["rev-list", "--all"][..],
    ] {
        let out = fx.run(args);
        assert_eq!(
            out.status.code(),
            Some(128),
            "expected exit 128 for {args:?} on unreadable loose ref, stderr:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("LBR-IO-001"),
            "expected LBR-IO-001 for {args:?}, got:\n{stderr}"
        );
    }
}

// ===========================================================================
// RL-08: `--exclude-hidden=<section>` (69 integration gates)
// ===========================================================================

fn rl_f6_with_garbage_system_config() -> RlFixture {
    let fx = rl_f6();
    fs::write(&fx.system_db, "garbage").expect("write garbage system db");
    fx
}

fn rl_f6_with_garbage_global_config() -> RlFixture {
    let fx = rl_f6();
    fs::write(&fx.global_db, "garbage").expect("write garbage global db");
    fx
}

fn rl_f6_with_future_global_schema() -> RlFixture {
    use sea_orm::{ConnectionTrait, Database, Statement};

    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&[
            "config",
            "set",
            "--global",
            "transfer.hideRefs",
            "refs/heads/feat",
        ]),
        "config set --global transfer.hideRefs",
    );
    let url = format!("sqlite://{}?mode=rw", fx.global_db.display());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime");
    rt.block_on(async {
        let conn = Database::connect(&url)
            .await
            .expect("connect to global config db");
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "CREATE TABLE IF NOT EXISTS schema_versions (version INTEGER PRIMARY KEY, name TEXT NOT NULL, applied_at TEXT NOT NULL)".to_string(),
        ))
        .await
        .expect("ensure schema_versions table");
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "INSERT INTO schema_versions (version, name, applied_at) VALUES (2099010101, 'future-reader', '2000-01-01T00:00:00Z')".to_string(),
        ))
        .await
        .expect("insert future-reader schema receipt");
        conn.close().await.expect("close global config db");
    });
    fx
}

// 2 U-type refusal families (14 gates)
rl_refusal_gates!(
    U,
    (
        rl08_bad_section__msg,
        rl08_bad_section__code,
        rl08_bad_section__exit,
        rl08_bad_section__stdout,
        rl08_bad_section__json,
        rl08_bad_section__machine_lines,
        rl08_bad_section__machine_json
    ),
    rl_f6(),
    ["rev-list", "--exclude-hidden=bogus", "--all"],
    "unsupported section for hidden refs: bogus"
);

rl_refusal_gates!(
    U,
    (
        rl08_twice__msg,
        rl08_twice__code,
        rl08_twice__exit,
        rl08_twice__stdout,
        rl08_twice__json,
        rl08_twice__machine_lines,
        rl08_twice__machine_json
    ),
    rl_f6(),
    [
        "rev-list",
        "--exclude-hidden=fetch",
        "--exclude-hidden=fetch",
        "--all",
    ],
    "--exclude-hidden= passed more than once"
);

// 3 C-type refusal families (21 gates)
rl_refusal_gates!(
    C,
    (
        rl08_then_branches__msg,
        rl08_then_branches__code,
        rl08_then_branches__exit,
        rl08_then_branches__stdout,
        rl08_then_branches__json,
        rl08_then_branches__machine_lines,
        rl08_then_branches__machine_json
    ),
    rl_f6(),
    ["rev-list", "--exclude-hidden=fetch", "--branches"],
    "options '--exclude-hidden' and '--branches' cannot be used together"
);

rl_refusal_gates!(
    C,
    (
        rl08_then_tags__msg,
        rl08_then_tags__code,
        rl08_then_tags__exit,
        rl08_then_tags__stdout,
        rl08_then_tags__json,
        rl08_then_tags__machine_lines,
        rl08_then_tags__machine_json
    ),
    rl_f6(),
    ["rev-list", "--exclude-hidden=fetch", "--tags"],
    "options '--exclude-hidden' and '--tags' cannot be used together"
);

rl_refusal_gates!(
    C,
    (
        rl08_then_remotes__msg,
        rl08_then_remotes__code,
        rl08_then_remotes__exit,
        rl08_then_remotes__stdout,
        rl08_then_remotes__json,
        rl08_then_remotes__machine_lines,
        rl08_then_remotes__machine_json
    ),
    rl_f6(),
    ["rev-list", "--exclude-hidden=fetch", "--remotes"],
    "options '--exclude-hidden' and '--remotes' cannot be used together"
);

// 3 I-type refusal families (21 gates)
rl_refusal_gates!(
    I,
    (
        rl08_system_config_unreadable__msg,
        rl08_system_config_unreadable__code,
        rl08_system_config_unreadable__exit,
        rl08_system_config_unreadable__stdout,
        rl08_system_config_unreadable__json,
        rl08_system_config_unreadable__machine_lines,
        rl08_system_config_unreadable__machine_json
    ),
    rl_f6_with_garbage_system_config(),
    ["rev-list", "--exclude-hidden=fetch", "--all"],
    [],
    "failed to read hideRefs configuration from system config"
);

rl_refusal_gates!(
    I,
    (
        rl08_global_config_unreadable__msg,
        rl08_global_config_unreadable__code,
        rl08_global_config_unreadable__exit,
        rl08_global_config_unreadable__stdout,
        rl08_global_config_unreadable__json,
        rl08_global_config_unreadable__machine_lines,
        rl08_global_config_unreadable__machine_json
    ),
    rl_f6_with_garbage_global_config(),
    ["rev-list", "--exclude-hidden=fetch", "--all"],
    [],
    "failed to read hideRefs configuration from global config"
);

rl_refusal_gates!(
    I,
    (
        rl08_global_config_newer_schema__msg,
        rl08_global_config_newer_schema__code,
        rl08_global_config_newer_schema__exit,
        rl08_global_config_newer_schema__stdout,
        rl08_global_config_newer_schema__json,
        rl08_global_config_newer_schema__machine_lines,
        rl08_global_config_newer_schema__machine_json
    ),
    rl_f6_with_future_global_schema(),
    ["rev-list", "--exclude-hidden=fetch", "--all"],
    [],
    "failed to read hideRefs configuration from global config"
);

// 13 integration success gates
#[test]
fn rl08_all_includes_f1() {
    let fx = rl_f6();
    let f1 = fx.rev_parse("feat");
    let out = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&out, "rev-list --all");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| line == f1),
        "expected --all to include f1 ({f1}), got:\n{stdout}"
    );
}

#[test]
fn rl08_global_only_hide() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&[
            "config",
            "set",
            "--global",
            "transfer.hideRefs",
            "refs/heads/feat",
        ]),
        "config set --global transfer.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/feat", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/feat --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_system_only_hide() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&[
            "config",
            "set",
            "--system",
            "fetch.hideRefs",
            "refs/heads/feat",
        ]),
        "config set --system fetch.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/feat", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/feat --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_unconfigured() {
    let fx = rl_f6();
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_transfer() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "transfer.hideRefs", "refs/heads/feat"]),
        "config set transfer.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/feat", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/feat --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_section() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "fetch.hideRefs", "refs/heads/feat"]),
        "config set fetch.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/feat", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/feat --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_other_section_ignored() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "receive.hideRefs", "refs/heads/feat"]),
        "config set receive.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_negation() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "transfer.hideRefs", "refs/heads/feat"]),
        "config set transfer.hideRefs",
    );
    assert_cli_success(
        &fx.run(&["config", "set", "fetch.hideRefs", "!refs/heads/feat"]),
        "config set fetch.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_trailing_slash() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "transfer.hideRefs", "refs/heads/sub/"]),
        "config set transfer.hideRefs refs/heads/sub/",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/sub/*", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/sub/* --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_uploadpack() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "uploadpack.hideRefs", "refs/heads/feat"]),
        "config set uploadpack.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=uploadpack", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=uploadpack --all");
    let expected = fx.run(&["rev-list", "--exclude=refs/heads/feat", "--all"]);
    assert_cli_success(&expected, "rev-list --exclude=refs/heads/feat --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_not_all() {
    let fx = rl_f6();
    let out = fx.run(&[
        "rev-list",
        "--all",
        "--exclude-hidden=fetch",
        "--not",
        "--all",
    ]);
    assert_cli_success(&out, "rev-list --all --exclude-hidden=fetch --not --all");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl08_repeated_values() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&["config", "set", "transfer.hideRefs", "refs/heads/feat"]),
        "config set transfer.hideRefs",
    );
    assert_cli_success(
        &fx.run(&[
            "config",
            "set",
            "--add",
            "transfer.hideRefs",
            "!refs/heads/feat",
        ]),
        "config set --add transfer.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl08_global_hide_local_unhide() {
    let fx = rl_f6();
    assert_cli_success(
        &fx.run(&[
            "config",
            "set",
            "--global",
            "transfer.hideRefs",
            "refs/heads/feat",
        ]),
        "config set --global transfer.hideRefs",
    );
    assert_cli_success(
        &fx.run(&["config", "set", "fetch.hideRefs", "!refs/heads/feat"]),
        "config set fetch.hideRefs",
    );
    let actual = fx.run(&["rev-list", "--exclude-hidden=fetch", "--all"]);
    assert_cli_success(&actual, "rev-list --exclude-hidden=fetch --all");
    let expected = fx.run(&["rev-list", "--all"]);
    assert_cli_success(&expected, "rev-list --all");
    assert_eq!(actual.stdout, expected.stdout);
}

// --- RL-09: Non-commit endpoints & Git pending object order (11 integration gates) ---

const G2_ROOT_TWO: &str = "4158b467b3785792a82c1d90816426808b0558c2";
const G2_TREE_FOO: &str = "df2b8fc99e1c1d4dbc0a854d9f72157f1d6ea078";
const G2_BLOB_EMPTY: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const G2_BLOB_UNWANTED: &str = "637f0347d31dad180d6fc7f6720c187b05a8754c";
const G2_BLOB_WANTED: &str = "ac3e272b72bbf89def8657766b855d0656630ed4";
const G2_ROOT_ONE: &str = "94cb0eb5dd7d7427095bdce335effc1f13582448";

/// Return `<TAG>`: the tag object OID of `refs/tags/v1.0` from `libra show-ref` (GC-RL-04).
fn rl_f2_tag_oid(fx: &RlFixture) -> String {
    let out = fx.run(&["show-ref"]);
    assert_cli_success(&out, "show-ref");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let oid = parts.next()?;
            let name = parts.next()?;
            (name == "refs/tags/v1.0").then(|| oid.to_string())
        })
        .expect("refs/tags/v1.0 must exist in show-ref output")
}

#[test]
fn rl09_tree_tip() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--objects", "HEAD^{tree}"]);
    assert_cli_success(&out, "rev-list --objects HEAD^{tree}");
    let expected = format!(
        "{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl09_tree_uninteresting() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--objects", "^HEAD^{tree}", "HEAD^{tree}"]);
    assert_cli_success(&out, "rev-list --objects ^HEAD^{tree} HEAD^{tree}");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl09_non_commit_without_objects() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "HEAD^{tree}", "HEAD:wanted_file"]);
    assert_cli_success(&out, "rev-list HEAD^{tree} HEAD:wanted_file");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl09_count_tree() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--count", "--objects", "HEAD^{tree}"]);
    assert_cli_success(&out, "rev-list --count --objects HEAD^{tree}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "5\n");
}

#[test]
fn rl09_blob_tip() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--objects", "HEAD:wanted_file"]);
    assert_cli_success(&out, "rev-list --objects HEAD:wanted_file");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{G2_BLOB_WANTED} wanted_file\n")
    );
}

#[test]
fn rl09_pending_order() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "HEAD", "HEAD:foo"]);
    assert_cli_success(&out, "rev-list --objects HEAD HEAD:foo");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_ROOT_TWO} \n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl09_tag_object() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let tag = rl_f2_tag_oid(&fx);
    let out = fx.run(&["rev-list", "--objects", "v1.0"]);
    assert_cli_success(&out, "rev-list --objects v1.0");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{tag} v1.0\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl09_exclude_subtree() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "^HEAD:foo", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects ^HEAD:foo HEAD");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_ROOT_TWO} \n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl09_tag_raw_oid() {
    let fx = rl_f2();
    let tag = rl_f2_tag_oid(&fx);
    let out = fx.run(&["rev-list", "--objects", &tag]);
    assert_cli_success(&out, "rev-list --objects <TAG>");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected_line = format!("{tag} v1.0");
    assert!(
        stdout.lines().any(|line| line == expected_line),
        "expected line '{expected_line}' in stdout:\n{stdout}"
    );
}

#[test]
fn rl09_tag_alias_ref() {
    let fx = rl_f2();
    let tag = rl_f2_tag_oid(&fx);
    assert_cli_success(
        &fx.run(&["update-ref", "refs/tags/alias", &tag]),
        "update-ref refs/tags/alias <TAG>",
    );
    let out = fx.run(&["rev-list", "--objects", "alias"]);
    assert_cli_success(&out, "rev-list --objects alias");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let expected_line = format!("{tag} v1.0");
    assert!(
        stdout.lines().any(|line| line == expected_line),
        "expected stored tag name '{expected_line}' in stdout:\n{stdout}"
    );
}

#[test]
fn rl09_tag_chain() {
    let fx = rl_f2();
    let tag = rl_f2_tag_oid(&fx);
    let raw_outer = format!(
        "object {tag}\ntype tag\ntag outer\ntagger RL Tester <rl@example.com> 1700000200 +0000\n\nouter tag\n"
    );
    let outer_out = fx.run_with_stdin(&["hash-object", "-t", "tag", "-w", "--stdin"], &raw_outer);
    assert_cli_success(&outer_out, "hash-object -t tag -w --stdin");
    let outer = String::from_utf8_lossy(&outer_out.stdout)
        .trim()
        .to_string();

    let out = fx.run(&["rev-list", "--objects", &outer]);
    assert_cli_success(&out, "rev-list --objects <OUTER>");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    let outer_line = format!("{outer} outer");
    let inner_line = format!("{tag} v1.0");
    let outer_pos = lines
        .iter()
        .position(|&line| line == outer_line)
        .expect("outer tag line must appear");
    let inner_pos = lines
        .iter()
        .position(|&line| line == inner_line)
        .expect("inner tag line must appear");
    assert!(
        outer_pos < inner_pos,
        "expected outer tag ({outer_pos}) before inner tag ({inner_pos}) in:\n{stdout}"
    );
}

// --- RL-10: `--indexed-objects` (8 integration gates) ---

/// GC-RL-04 fixture `rl_f8()`: merge conflict leaving `f` at stages 1/2/3.
fn rl_f8() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f8 tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let fx = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(&fx.run(&["init"]), "init rl_f8");
    fs::write(fx.repo_dir.join("f"), "base\n").expect("write base f");
    assert_cli_success(&fx.run(&["add", "f"]), "add base f");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "base", "--no-verify"], 1_700_000_000),
        "commit base",
    );

    assert_cli_success(&fx.run(&["switch", "-c", "other"]), "switch -c other");
    fs::write(fx.repo_dir.join("f"), "theirs\n").expect("write theirs f");
    assert_cli_success(&fx.run(&["add", "f"]), "add theirs f");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "theirs", "--no-verify"], 1_700_000_100),
        "commit theirs",
    );

    assert_cli_success(&fx.run(&["switch", "main"]), "switch main");
    fs::write(fx.repo_dir.join("f"), "ours\n").expect("write ours f");
    assert_cli_success(&fx.run(&["add", "f"]), "add ours f");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "ours", "--no-verify"], 1_700_000_200),
        "commit ours",
    );

    let merge = fx.run_with_dates(&["merge", "other"], 1_700_000_300);
    assert!(
        !merge.status.success(),
        "expected merge conflict in rl_f8 fixture"
    );
    fx
}

#[test]
fn rl10_staged_new_file() {
    let fx = rl_f2();
    fs::write(fx.repo_dir.join("newf"), "x\n").expect("write newf");
    assert_cli_success(&fx.run(&["add", "newf"]), "add newf");
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = format!(
        "{G2_BLOB_EMPTY} foo/file\n\
587be6b4c3f93f93c489c0111bba5596147a26cb newf\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl10_clean_index() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = format!(
        "{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl10_without_objects() {
    let fx = rl_f2();
    let out = fx.run(&["rev-list", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --indexed-objects");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl10_negate() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&[
        "rev-list",
        "-1",
        "--objects",
        "HEAD",
        "--not",
        "--indexed-objects",
    ]);
    assert_cli_success(&out, "rev-list -1 --objects HEAD --not --indexed-objects");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{head}\n"));
}

#[test]
fn rl10_duplicate_blob() {
    let fx = rl_f2();
    fs::write(fx.repo_dir.join("dup"), "content1\n").expect("write dup");
    assert_cli_success(&fx.run(&["add", "dup"]), "add dup");
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = format!(
        "{G2_BLOB_WANTED} dup\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl10_intent_to_add_root() {
    let fx = rl_f2();
    fs::write(fx.repo_dir.join("a_new"), "pending\n").expect("write a_new");
    assert_cli_success(&fx.run(&["add", "-N", "a_new"]), "add -N a_new");
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = format!(
        "{G2_BLOB_EMPTY} a_new\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl10_intent_to_add_subdir() {
    let fx = rl_f2();
    fs::write(fx.repo_dir.join("foo/new"), "pending\n").expect("write foo/new");
    assert_cli_success(&fx.run(&["add", "-N", "foo/new"]), "add -N foo/new");
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = format!(
        "{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl10_conflict_stages() {
    let fx = rl_f8();
    let out = fx.run(&["rev-list", "--objects", "--indexed-objects"]);
    assert_cli_success(&out, "rev-list --objects --indexed-objects");
    let expected = "\
df967b96a579e45a18b8251732d16804b2e56a55 f\n\
b19a1e93bec1317dc6097229e12afaffbfa74dc2 f\n\
950b81b7eee953d050aa05a641f8e056c85dd1bd f\n";
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

// --- RL-11: `--in-commit-order` (6 integration gates) ---

#[test]
fn rl11_interleaved() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--in-commit-order", "--objects", "HEAD"]);
    assert_cli_success(&out, "rev-list --in-commit-order --objects HEAD");
    let expected = format!(
        "{head}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{head_prev}\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl11_reverse() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--in-commit-order",
        "--objects",
        "--reverse",
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --in-commit-order --objects --reverse HEAD");
    let expected = format!(
        "{head_prev}\n\
{G2_ROOT_ONE} \n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{head}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl11_pending_after_first() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--in-commit-order",
        "--objects",
        "HEAD",
        "HEAD:foo",
    ]);
    assert_cli_success(&out, "rev-list --in-commit-order --objects HEAD HEAD:foo");
    let expected = format!(
        "{head}\n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_ROOT_TWO} \n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{head_prev}\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl11_tag_after_first() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let tag = rl_f2_tag_oid(&fx);
    let out = fx.run(&["rev-list", "--in-commit-order", "--objects", "v1.0"]);
    assert_cli_success(&out, "rev-list --in-commit-order --objects v1.0");
    let expected = format!(
        "{head}\n\
{tag} v1.0\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{head_prev}\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl11_no_objects() {
    let fx = rl_f2();
    let actual = fx.run(&["rev-list", "--in-commit-order", "HEAD"]);
    assert_cli_success(&actual, "rev-list --in-commit-order HEAD");
    let expected = fx.run(&["rev-list", "HEAD"]);
    assert_cli_success(&expected, "rev-list HEAD");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl11_count() {
    let fx = rl_f2();
    let out = fx.run(&[
        "rev-list",
        "--in-commit-order",
        "--count",
        "--objects",
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --in-commit-order --count --objects HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "8\n");
}

// --- RL-12: `--filter=<spec>`, `--no-filter`, `--filter-provided-objects` (85 refusal + 25 success = 110 gates) ---

rl_refusal_gates!(
    U,
    (
        rl12_bogus__msg,
        rl12_bogus__code,
        rl12_bogus__exit,
        rl12_bogus__stdout,
        rl12_bogus__json,
        rl12_bogus__machine_lines,
        rl12_bogus__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=bogus", "HEAD"],
    "invalid filter-spec 'bogus'"
);
rl_refusal_gates!(
    U,
    (
        rl12_limit_bad__msg,
        rl12_limit_bad__code,
        rl12_limit_bad__exit,
        rl12_limit_bad__stdout,
        rl12_limit_bad__json,
        rl12_limit_bad__machine_lines,
        rl12_limit_bad__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=blob:limit=x", "HEAD"],
    "invalid filter-spec 'blob:limit=x'"
);
rl_refusal_gates!(
    U,
    (
        rl12_limit_negative__msg,
        rl12_limit_negative__code,
        rl12_limit_negative__exit,
        rl12_limit_negative__stdout,
        rl12_limit_negative__json,
        rl12_limit_negative__machine_lines,
        rl12_limit_negative__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=blob:limit=-1", "HEAD"],
    "invalid filter-spec 'blob:limit=-1'"
);
rl_refusal_gates!(
    U,
    (
        rl12_empty__msg,
        rl12_empty__code,
        rl12_empty__exit,
        rl12_empty__stdout,
        rl12_empty__json,
        rl12_empty__machine_lines,
        rl12_empty__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=", "HEAD"],
    "invalid filter-spec ''"
);
rl_refusal_gates!(
    U,
    (
        rl12_plus_without_combine__msg,
        rl12_plus_without_combine__code,
        rl12_plus_without_combine__exit,
        rl12_plus_without_combine__stdout,
        rl12_plus_without_combine__json,
        rl12_plus_without_combine__machine_lines,
        rl12_plus_without_combine__machine_json
    ),
    rl_f2(),
    [
        "rev-list",
        "--objects",
        "--filter=blob:none+object:type=tree",
        "HEAD"
    ],
    "invalid filter-spec 'blob:none+object:type=tree'"
);
rl_refusal_gates!(
    U,
    (
        rl12_tree_bad__msg,
        rl12_tree_bad__code,
        rl12_tree_bad__exit,
        rl12_tree_bad__stdout,
        rl12_tree_bad__json,
        rl12_tree_bad__machine_lines,
        rl12_tree_bad__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=tree:x", "HEAD"],
    "expected 'tree:<depth>'"
);
rl_refusal_gates!(
    U,
    (
        rl12_tree_negative__msg,
        rl12_tree_negative__code,
        rl12_tree_negative__exit,
        rl12_tree_negative__stdout,
        rl12_tree_negative__json,
        rl12_tree_negative__machine_lines,
        rl12_tree_negative__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=tree:-1", "HEAD"],
    "expected 'tree:<depth>'"
);
rl_refusal_gates!(
    U,
    (
        rl12_type_bad__msg,
        rl12_type_bad__code,
        rl12_type_bad__exit,
        rl12_type_bad__stdout,
        rl12_type_bad__json,
        rl12_type_bad__machine_lines,
        rl12_type_bad__machine_json
    ),
    rl_f2(),
    [
        "rev-list",
        "--objects",
        "--filter=object:type=bogus",
        "HEAD"
    ],
    "'bogus' for 'object:type=<type>' is not a valid object type"
);
rl_refusal_gates!(
    U,
    (
        rl12_combine_empty__msg,
        rl12_combine_empty__code,
        rl12_combine_empty__exit,
        rl12_combine_empty__stdout,
        rl12_combine_empty__json,
        rl12_combine_empty__machine_lines,
        rl12_combine_empty__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=combine:", "HEAD"],
    "expected something after combine:"
);
rl_refusal_gates!(
    U,
    (
        rl12_sparse_path__msg,
        rl12_sparse_path__code,
        rl12_sparse_path__exit,
        rl12_sparse_path__stdout,
        rl12_sparse_path__json,
        rl12_sparse_path__machine_lines,
        rl12_sparse_path__machine_json
    ),
    rl_f2(),
    ["rev-list", "--objects", "--filter=sparse:path=x", "HEAD"],
    "sparse:path filters support has been dropped"
);
rl_refusal_gates!(
    U,
    (
        rl12_requires_objects__msg,
        rl12_requires_objects__code,
        rl12_requires_objects__exit,
        rl12_requires_objects__stdout,
        rl12_requires_objects__json,
        rl12_requires_objects__machine_lines,
        rl12_requires_objects__machine_json
    ),
    rl_f2(),
    ["rev-list", "--filter=blob:none", "HEAD"],
    "object filtering requires --objects"
);
#[test]
fn plm03_sparse_oid_filter_end_to_end() {
    let fx = rl_f2();
    // Create a sparse-checkout pattern blob selecting only `wanted_file`.
    let pat_out = run_libra_command_with_stdin(
        &["hash-object", "-w", "--stdin"],
        &fx.repo_dir,
        "/wanted_file\n",
    );
    assert_cli_success(&pat_out, "hash-object sparse pattern blob");
    let pat_oid = String::from_utf8_lossy(&pat_out.stdout).trim().to_string();

    let out = fx.run(&[
        "rev-list",
        "--objects",
        &format!("--filter=sparse:oid={pat_oid}"),
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --objects --filter=sparse:oid=<blob>");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains(" wanted_file\n"),
        "expected wanted_file to be emitted: {stdout}"
    );
    assert!(
        !stdout.contains(" unwanted_file"),
        "expected unwanted_file to be omitted by sparse:oid: {stdout}"
    );

    // Non-blob sparse:oid target fails closed with Git's diagnostic.
    let tree_oid_out = fx.run(&["rev-parse", "HEAD^{tree}"]);
    assert_cli_success(&tree_oid_out, "rev-parse HEAD^{tree}");
    let tree_oid = String::from_utf8_lossy(&tree_oid_out.stdout)
        .trim()
        .to_string();
    let bad = fx.run(&[
        "rev-list",
        "--objects",
        &format!("--filter=sparse:oid={tree_oid}"),
        "HEAD",
    ]);
    assert!(!bad.status.success(), "non-blob sparse:oid must fail");
    assert!(
        String::from_utf8_lossy(&bad.stderr).contains("unable to parse sparse filter data"),
        "unexpected stderr: {}",
        String::from_utf8_lossy(&bad.stderr)
    );
}

/// GC-RL-04 fixture `rl_f9()`: single commit where `a/b/x` and `z/x` share the
/// exact same subtree OID `ab69b4abf3bb84d4e268bd42d84e4a9a5e242bd3`.
fn rl_f9() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f9 tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let fx = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(&fx.run(&["init"]), "init rl_f9");
    fs::create_dir_all(fx.repo_dir.join("a/b")).expect("create a/b");
    fs::create_dir_all(fx.repo_dir.join("z")).expect("create z");
    fs::write(fx.repo_dir.join("a/b/x"), "x\n").expect("write a/b/x");
    fs::write(fx.repo_dir.join("z/x"), "x\n").expect("write z/x");
    assert_cli_success(&fx.run(&["add", "a/b/x", "z/x"]), "add a/b/x z/x");
    assert_cli_success(
        &fx.run_with_dates(
            &["commit", "-m", "shared-tree", "--no-verify"],
            1_700_000_000,
        ),
        "commit shared-tree",
    );
    fx
}

fn rl12_expected_blob_none(fx: &RlFixture) -> String {
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    format!(
        "{head}\n\
{head_prev}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_ROOT_ONE} \n"
    )
}

#[test]
fn rl12_blob_none() {
    let fx = rl_f2();
    let expected = rl12_expected_blob_none(&fx);
    let out = fx.run(&["rev-list", "--objects", "--filter=blob:none", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=blob:none HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_blob_limit_below() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "--filter=blob:limit=8", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=blob:limit=8 HEAD");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_blob_limit_equal() {
    let fx = rl_f2();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "--filter=blob:limit=9", "HEAD~1"]);
    assert_cli_success(&out, "rev-list --objects --filter=blob:limit=9 HEAD~1");
    let expected = format!("{head_prev}\n{G2_ROOT_ONE} \n");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_blob_limit_above() {
    let fx = rl_f2();
    let actual = fx.run(&["rev-list", "--objects", "--filter=blob:limit=10", "HEAD~1"]);
    assert_cli_success(&actual, "rev-list --objects --filter=blob:limit=10 HEAD~1");
    let expected = fx.run(&["rev-list", "--objects", "HEAD~1"]);
    assert_cli_success(&expected, "rev-list --objects HEAD~1");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl12_blob_limit_unit() {
    let fx = rl_f2();
    let actual = fx.run(&["rev-list", "--objects", "--filter=blob:limit=1K", "HEAD"]);
    assert_cli_success(&actual, "rev-list --objects --filter=blob:limit=1K HEAD");
    let expected = fx.run(&["rev-list", "--objects", "HEAD"]);
    assert_cli_success(&expected, "rev-list --objects HEAD");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl12_tree0() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "--filter=tree:0", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:0 HEAD");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{head}\n{head_prev}\n")
    );
}

#[test]
fn rl12_tree1() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "--filter=tree:1", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:1 HEAD");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_ROOT_TWO} \n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_tree2() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&["rev-list", "--objects", "--filter=tree:2", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:2 HEAD");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_tree0_provided_tree() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=tree:0",
        "HEAD",
        "HEAD:foo",
    ]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:0 HEAD HEAD:foo");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_tree1_provided_tree() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=tree:1",
        "HEAD",
        "HEAD:foo",
    ]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:1 HEAD HEAD:foo");
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_TREE_FOO} foo\n\
{G2_BLOB_EMPTY} foo/file\n\
{G2_ROOT_TWO} \n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_type_tree() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&["rev-list", "--objects", "--filter=object:type=tree", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=object:type=tree HEAD");
    let expected = format!(
        "{head}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_type_commit() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=object:type=commit",
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --objects --filter=object:type=commit HEAD");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{head}\n{head_prev}\n")
    );
}

#[test]
fn rl12_type_tag() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let tag = rl_f2_tag_oid(&fx);
    let out = fx.run(&["rev-list", "--objects", "--filter=object:type=tag", "v1.0"]);
    assert_cli_success(&out, "rev-list --objects --filter=object:type=tag v1.0");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{head}\n{tag} v1.0\n")
    );
}

#[test]
fn rl12_provided_tag() {
    let fx = rl_f2();
    let tag = rl_f2_tag_oid(&fx);
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter-provided-objects",
        "--filter=object:type=tag",
        "v1.0",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter-provided-objects --filter=object:type=tag v1.0",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{tag} v1.0\n")
    );
}

#[test]
fn rl12_provided_blob_kept() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "HEAD",
        "HEAD:wanted_file",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=blob:none HEAD HEAD:wanted_file",
    );
    let expected = format!(
        "{head}\n\
{head_prev}\n\
{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_provided_blob_filtered() {
    let fx = rl_f2();
    let expected = rl12_expected_blob_none(&fx);
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "--filter-provided-objects",
        "HEAD",
        "HEAD:wanted_file",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=blob:none --filter-provided-objects HEAD HEAD:wanted_file",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_two_filters() {
    let fx = rl_f2();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:limit=1000",
        "--filter=object:type=blob",
        "HEAD~1",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=blob:limit=1000 --filter=object:type=blob HEAD~1",
    );
    let expected = format!(
        "{head_prev}\n\
{G2_BLOB_UNWANTED} unwanted_file\n\
{G2_BLOB_WANTED} wanted_file\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_combine() {
    let fx = rl_f2();
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=combine:blob:none+object:type=tree",
        "HEAD~1",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=combine:blob:none+object:type=tree HEAD~1",
    );
    let expected = format!("{head_prev}\n{G2_ROOT_ONE} \n");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_no_filter() {
    let fx = rl_f2();
    let actual = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "--no-filter",
        "HEAD~1",
    ]);
    assert_cli_success(
        &actual,
        "rev-list --objects --filter=blob:none --no-filter HEAD~1",
    );
    let expected = fx.run(&["rev-list", "--objects", "HEAD~1"]);
    assert_cli_success(&expected, "rev-list --objects HEAD~1");
    assert_eq!(actual.stdout, expected.stdout);
}

#[test]
fn rl12_count() {
    let fx = rl_f2();
    let out = fx.run(&[
        "rev-list",
        "--filter=blob:none",
        "--count",
        "--objects",
        "HEAD",
    ]);
    assert_cli_success(&out, "rev-list --filter=blob:none --count --objects HEAD");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "5\n");
}

#[test]
fn rl12_in_commit_order() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--in-commit-order",
        "--objects",
        "--filter=blob:none",
        "HEAD",
    ]);
    assert_cli_success(
        &out,
        "rev-list --in-commit-order --objects --filter=blob:none HEAD",
    );
    let expected = format!(
        "{head}\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n\
{head_prev}\n\
{G2_ROOT_ONE} \n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_root_tree_collision() {
    let fx = rl_f2();
    let head = fx.rev_parse("HEAD");
    let head_prev = fx.rev_parse("HEAD~1");
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=tree:0",
        "HEAD",
        "HEAD^{tree}",
    ]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:0 HEAD HEAD^{tree}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{head}\n{head_prev}\n")
    );
}

#[test]
fn rl12_blob_after_tree() {
    let fx = rl_f2();
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "HEAD^{tree}",
        "HEAD:wanted_file",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=blob:none HEAD^{tree} HEAD:wanted_file",
    );
    let expected = format!(
        "{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_blob_before_tree() {
    let fx = rl_f2();
    let out = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "HEAD:wanted_file",
        "HEAD^{tree}",
    ]);
    assert_cli_success(
        &out,
        "rev-list --objects --filter=blob:none HEAD:wanted_file HEAD^{tree}",
    );
    let expected = format!(
        "{G2_BLOB_WANTED} wanted_file\n\
{G2_ROOT_TWO} \n\
{G2_TREE_FOO} foo\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn rl12_tree_revisit_shallower() {
    let fx = rl_f9();
    let head = fx.rev_parse("HEAD");
    let out = fx.run(&["rev-list", "--objects", "--filter=tree:3", "HEAD"]);
    assert_cli_success(&out, "rev-list --objects --filter=tree:3 HEAD");
    let expected = format!(
        "{head}\n\
ea0350ec1bdf9ee67331e8ffe1753e06fb490817 \n\
c3d11b97056b899a974f7d526f3bb86c8d299e30 a\n\
ab69b4abf3bb84d4e268bd42d84e4a9a5e242bd3 a/b\n\
ab69b4abf3bb84d4e268bd42d84e4a9a5e242bd3 z\n\
587be6b4c3f93f93c489c0111bba5596147a26cb z/x\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

// --- RL-13: Cherry equivalence scoped to pathspec (8 integration gates) ---

/// GC-RL-04 fixture `rl_f3()`: t6007 shape with strictly increasing commit
/// timestamps in creation order `A`, `C`, `E`, `B`, `D`, `F` and matching
/// lightweight tags.
fn rl_f3() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f3 tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let fx = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(&fx.run(&["init"]), "init rl_f3");
    // A (main): foo = Hallo
    fs::write(fx.repo_dir.join("foo"), "Hallo\n").expect("write foo A");
    assert_cli_success(&fx.run(&["add", "foo"]), "add foo A");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "A", "--no-verify"], 1_700_000_000),
        "commit A",
    );
    assert_cli_success(&fx.run(&["tag", "A"]), "tag A");

    // branch: C (foo = Bello, bar = Cello), E (bar = Dello)
    assert_cli_success(&fx.run(&["switch", "-c", "branch"]), "switch -c branch");
    fs::write(fx.repo_dir.join("foo"), "Bello\n").expect("write foo C");
    fs::write(fx.repo_dir.join("bar"), "Cello\n").expect("write bar C");
    assert_cli_success(&fx.run(&["add", "foo", "bar"]), "add foo bar C");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "C", "--no-verify"], 1_700_000_100),
        "commit C",
    );
    assert_cli_success(&fx.run(&["tag", "C"]), "tag C");

    fs::write(fx.repo_dir.join("bar"), "Dello\n").expect("write bar E");
    assert_cli_success(&fx.run(&["add", "bar"]), "add bar E");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "E", "--no-verify"], 1_700_000_200),
        "commit E",
    );
    assert_cli_success(&fx.run(&["tag", "E"]), "tag E");

    // main: B (foo = Bello), D (bar = Cello), F (bar = Nello)
    assert_cli_success(&fx.run(&["switch", "main"]), "switch main");
    fs::write(fx.repo_dir.join("foo"), "Bello\n").expect("write foo B");
    assert_cli_success(&fx.run(&["add", "foo"]), "add foo B");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "B", "--no-verify"], 1_700_000_300),
        "commit B",
    );
    assert_cli_success(&fx.run(&["tag", "B"]), "tag B");

    fs::write(fx.repo_dir.join("bar"), "Cello\n").expect("write bar D");
    assert_cli_success(&fx.run(&["add", "bar"]), "add bar D");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "D", "--no-verify"], 1_700_000_400),
        "commit D",
    );
    assert_cli_success(&fx.run(&["tag", "D"]), "tag D");

    fs::write(fx.repo_dir.join("bar"), "Nello\n").expect("write bar F");
    assert_cli_success(&fx.run(&["add", "bar"]), "add bar F");
    assert_cli_success(
        &fx.run_with_dates(&["commit", "-m", "F", "--no-verify"], 1_700_000_500),
        "commit F",
    );
    assert_cli_success(&fx.run(&["tag", "F"]), "tag F");

    fx
}

#[test]
fn rl13_pick_foo_empty() {
    let fx = rl_f3();
    let out = fx.run(&[
        "rev-list",
        "--left-right",
        "--cherry-pick",
        "B...C",
        "--",
        "foo",
    ]);
    assert_cli_success(&out, "rev-list --left-right --cherry-pick B...C -- foo");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl13_pick_bar_b_c() {
    let fx = rl_f3();
    let c = fx.rev_parse("C");
    let out = fx.run(&[
        "rev-list",
        "--left-right",
        "--cherry-pick",
        "B...C",
        "--",
        "bar",
    ]);
    assert_cli_success(&out, "rev-list --left-right --cherry-pick B...C -- bar");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!(">{c}\n"));
}

#[test]
fn rl13_pick_bar_f_e() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let e = fx.rev_parse("E");
    let out = fx.run(&[
        "rev-list",
        "--left-right",
        "--cherry-pick",
        "F...E",
        "--",
        "bar",
    ]);
    assert_cli_success(&out, "rev-list --left-right --cherry-pick F...E -- bar");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("<{f}\n>{e}\n")
    );
}

#[test]
fn rl13_mark_lr_count() {
    let fx = rl_f3();
    let out = fx.run(&[
        "rev-list",
        "--cherry-mark",
        "--left-right",
        "--count",
        "F...E",
        "--",
        "bar",
    ]);
    assert_cli_success(
        &out,
        "rev-list --cherry-mark --left-right --count F...E -- bar",
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\t1\t2\n");
}

#[test]
fn rl13_cherry_count() {
    let fx = rl_f3();
    let out = fx.run(&["rev-list", "--cherry", "--count", "F...E", "--", "bar"]);
    assert_cli_success(&out, "rev-list --cherry --count F...E -- bar");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1\t1\n");
}

#[test]
fn rl13_mark_count() {
    let fx = rl_f3();
    let out = fx.run(&["rev-list", "--cherry-mark", "--count", "F...E", "--", "bar"]);
    assert_cli_success(&out, "rev-list --cherry-mark --count F...E -- bar");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "2\t2\n");
}

#[test]
fn rl13_mark_plain() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let d = fx.rev_parse("D");
    let e = fx.rev_parse("E");
    let c = fx.rev_parse("C");
    let out = fx.run(&["rev-list", "--cherry-mark", "F...E", "--", "bar"]);
    assert_cli_success(&out, "rev-list --cherry-mark F...E -- bar");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("+{f}\n={d}\n+{e}\n={c}\n")
    );
}

#[test]
fn rl13_no_pathspec_unchanged() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let d = fx.rev_parse("D");
    let b = fx.rev_parse("B");
    let e = fx.rev_parse("E");
    let c = fx.rev_parse("C");
    let out = fx.run(&["rev-list", "--left-right", "--cherry-pick", "F...E"]);
    assert_cli_success(&out, "rev-list --left-right --cherry-pick F...E");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("<{f}\n<{d}\n<{b}\n>{e}\n>{c}\n")
    );
}

// --- RL-14: `--cherry-mark --left-right` markers (5 integration gates) ---

#[test]
fn rl14_mark_lr() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let d = fx.rev_parse("D");
    let e = fx.rev_parse("E");
    let c = fx.rev_parse("C");
    let out = fx.run(&[
        "rev-list",
        "--cherry-mark",
        "--left-right",
        "F...E",
        "--",
        "bar",
    ]);
    assert_cli_success(&out, "rev-list --cherry-mark --left-right F...E -- bar");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("<{f}\n={d}\n>{e}\n={c}\n")
    );
}

#[test]
fn rl14_mark_lr_left_only() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let d = fx.rev_parse("D");
    let out = fx.run(&[
        "rev-list",
        "--cherry-mark",
        "--left-right",
        "--left-only",
        "F...E",
        "--",
        "bar",
    ]);
    assert_cli_success(
        &out,
        "rev-list --cherry-mark --left-right --left-only F...E -- bar",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("<{f}\n={d}\n")
    );
}

#[test]
fn rl14_cherry_lr() {
    let fx = rl_f3();
    let e = fx.rev_parse("E");
    let c = fx.rev_parse("C");
    let out = fx.run(&["rev-list", "--cherry", "--left-right", "F...E", "--", "bar"]);
    assert_cli_success(&out, "rev-list --cherry --left-right F...E -- bar");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(">{e}\n={c}\n")
    );
}

#[test]
fn rl14_mark_lr_no_pathspec() {
    let fx = rl_f3();
    let f = fx.rev_parse("F");
    let d = fx.rev_parse("D");
    let b = fx.rev_parse("B");
    let e = fx.rev_parse("E");
    let c = fx.rev_parse("C");
    let out = fx.run(&["rev-list", "--cherry-mark", "--left-right", "F...E"]);
    assert_cli_success(&out, "rev-list --cherry-mark --left-right F...E");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("<{f}\n<{d}\n<{b}\n>{e}\n>{c}\n")
    );
}

#[test]
fn rl14_count_unchanged() {
    let fx = rl_f3();
    let out = fx.run(&[
        "rev-list",
        "--cherry-mark",
        "--left-right",
        "--count",
        "F...E",
    ]);
    assert_cli_success(&out, "rev-list --cherry-mark --left-right --count F...E");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3\t2\t0\n");
}

// --- RL-15: `--full-history` selection & parent rewriting (32 integration gates) ---

/// GC-RL-04 fixture `rl_f4()`: t6013 shape with `one` (`root`), `two`, side
/// branch `three`, `merge` (tree == `two`, parents `two`, `three`), `five`
/// (changes `foo`), `six` (adds `g`), `seven` (changes `foo`).
fn rl_f4() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f4 tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let fixture = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(
        &fixture.run(&["init", "--initial-branch=main"]),
        "init rl_f4",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.name", "RL Tester"]),
        "config user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "rl@example.com"]),
        "config user.email",
    );

    let base_ts: u64 = 1_700_000_000;

    // one (also tag `root`)
    fs::write(fixture.repo_dir.join("foo"), "one\n").expect("write foo one");
    assert_cli_success(&fixture.run(&["add", "foo"]), "add foo one");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "one", "--no-verify"], base_ts + 10),
        "commit one",
    );
    assert_cli_success(&fixture.run(&["tag", "root"]), "tag root");
    assert_cli_success(&fixture.run(&["tag", "one"]), "tag one");

    // two on main
    fs::write(fixture.repo_dir.join("foo"), "two\n").expect("write foo two");
    assert_cli_success(&fixture.run(&["add", "foo"]), "add foo two");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "two", "--no-verify"], base_ts + 20),
        "commit two",
    );
    assert_cli_success(&fixture.run(&["tag", "two"]), "tag two");

    // side branch from one -> three
    assert_cli_success(&fixture.run(&["branch", "side", "one"]), "branch side");
    assert_cli_success(&fixture.run(&["switch", "side"]), "switch side");
    fs::write(fixture.repo_dir.join("foo"), "three\n").expect("write foo three");
    assert_cli_success(&fixture.run(&["add", "foo"]), "add foo three");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "three", "--no-verify"], base_ts + 30),
        "commit three",
    );
    assert_cli_success(&fixture.run(&["tag", "three"]), "tag three");

    // merge on main with two's tree and parents (two, three)
    assert_cli_success(&fixture.run(&["switch", "main"]), "switch main");
    let two_tree = fixture.rev_parse("two^{tree}");
    let two_oid = fixture.rev_parse("two");
    let three_oid = fixture.rev_parse("three");
    let merge_out = fixture.run_with_dates(
        &[
            "commit-tree",
            &two_tree,
            "-p",
            &two_oid,
            "-p",
            &three_oid,
            "-m",
            "merge",
        ],
        base_ts + 40,
    );
    assert_cli_success(&merge_out, "commit-tree merge");
    let merge_oid = String::from_utf8_lossy(&merge_out.stdout)
        .trim()
        .to_string();
    assert_cli_success(
        &fixture.run(&["reset", "--hard", &merge_oid]),
        "reset main to merge",
    );
    assert_cli_success(&fixture.run(&["tag", "merge"]), "tag merge");

    // five: modify foo
    fs::write(fixture.repo_dir.join("foo"), "five\n").expect("write foo five");
    assert_cli_success(&fixture.run(&["add", "foo"]), "add foo five");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "five", "--no-verify"], base_ts + 50),
        "commit five",
    );
    assert_cli_success(&fixture.run(&["tag", "five"]), "tag five");

    // six: add g only
    fs::write(fixture.repo_dir.join("g"), "g\n").expect("write g");
    assert_cli_success(&fixture.run(&["add", "g"]), "add g");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "six", "--no-verify"], base_ts + 60),
        "commit six",
    );
    assert_cli_success(&fixture.run(&["tag", "six"]), "tag six");

    // seven: modify foo
    fs::write(fixture.repo_dir.join("foo"), "seven\n").expect("write foo seven");
    assert_cli_success(&fixture.run(&["add", "foo"]), "add foo seven");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "seven", "--no-verify"], base_ts + 70),
        "commit seven",
    );
    assert_cli_success(&fixture.run(&["tag", "seven"]), "tag seven");

    fixture
}

/// GC-RL-04 fixture `rl_f4e()`: `rl_f4()` plus `eight` (adds executable bit to `foo`).
fn rl_f4e() -> RlFixture {
    let fixture = rl_f4();
    let base_ts: u64 = 1_700_000_000;
    assert_cli_success(
        &fixture.run(&["update-index", "--chmod=+x", "foo"]),
        "chmod +x foo",
    );
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "eight", "--no-verify"], base_ts + 80),
        "commit eight",
    );
    assert_cli_success(&fixture.run(&["tag", "eight"]), "tag eight");
    fixture
}

/// GC-RL-04 fixture `rl_f4n()`: `rl_f4e()` plus `nine` (converts `foo` to symlink with same blob).
fn rl_f4n() -> RlFixture {
    let fixture = rl_f4e();
    let base_ts: u64 = 1_700_000_000;
    let foo_blob = fixture.rev_parse("seven:foo");
    let cacheinfo = format!("120000,{foo_blob},foo");
    assert_cli_success(
        &fixture.run(&["update-index", "--cacheinfo", &cacheinfo]),
        "cacheinfo symlink foo",
    );
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "nine", "--no-verify"], base_ts + 90),
        "commit nine",
    );
    assert_cli_success(&fixture.run(&["tag", "nine"]), "tag nine");
    fixture
}

rl_refusal_gates!(
    X,
    (
        rl15_children__msg,
        rl15_children__code,
        rl15_children__exit,
        rl15_children__stdout,
        rl15_children__json,
        rl15_children__machine_lines,
        rl15_children__machine_json,
        rl15_children__hint
    ),
    rl_f4(),
    [
        "rev-list",
        "--children",
        "--full-history",
        "main",
        "--",
        "foo"
    ],
    "--children with --full-history and a pathspec is not supported by libra rev-list",
    "drop the option, or run without a pathspec"
);

rl_refusal_gates!(
    X,
    (
        rl15_first_parent__msg,
        rl15_first_parent__code,
        rl15_first_parent__exit,
        rl15_first_parent__stdout,
        rl15_first_parent__json,
        rl15_first_parent__machine_lines,
        rl15_first_parent__machine_json,
        rl15_first_parent__hint
    ),
    rl_f4(),
    [
        "rev-list",
        "--first-parent",
        "--full-history",
        "main",
        "--",
        "foo"
    ],
    "--first-parent with --full-history and a pathspec is not supported by libra rev-list",
    "drop the option, or run without a pathspec"
);

#[test]
fn rl15_parents() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--parents",
        "--full-history",
        "main",
        "--",
        "foo",
    ]);
    assert_cli_success(&out, "rev-list --parents --full-history main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "{seven} {five}\n{five} {merge}\n{merge} {two} {three}\n{three} {one}\n{two} {one}\n{one}\n"
        )
    );
}

#[test]
fn rl15_plain() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&["rev-list", "--full-history", "main", "--", "foo"]);
    assert_cli_success(&out, "rev-list --full-history main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven}\n{five}\n{merge}\n{three}\n{two}\n{one}\n")
    );
}

#[test]
fn rl15_reverse_parents() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--reverse",
        "--parents",
        "--full-history",
        "main",
        "--",
        "foo",
    ]);
    assert_cli_success(
        &out,
        "rev-list --reverse --parents --full-history main -- foo",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "{one}\n{two} {one}\n{three} {one}\n{merge} {two} {three}\n{five} {merge}\n{seven} {five}\n"
        )
    );
}

#[test]
fn rl15_boundary() {
    let fx = rl_f4();
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--boundary",
        "--parents",
        "--full-history",
        "main",
        "^five",
        "--",
        "foo",
    ]);
    assert_cli_success(
        &out,
        "rev-list --boundary --parents --full-history main ^five -- foo",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven} {five}\n-{five} {merge}\n")
    );
}

#[test]
fn rl15_boundary_reverse() {
    let fx = rl_f4();
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--boundary",
        "--reverse",
        "--parents",
        "--full-history",
        "main",
        "^five",
        "--",
        "foo",
    ]);
    assert_cli_success(
        &out,
        "rev-list --boundary --reverse --parents --full-history main ^five -- foo",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("-{five} {merge}\n{seven} {five}\n")
    );
}

#[test]
fn rl15_no_pathspec_noop() {
    let fx = rl_f4();
    let plain = fx.run(&["rev-list", "main"]);
    assert_cli_success(&plain, "rev-list main");
    let full = fx.run(&["rev-list", "--full-history", "main"]);
    assert_cli_success(&full, "rev-list --full-history main");
    assert_eq!(full.stdout, plain.stdout);
}

#[test]
fn rl15_rewrite_ignores_grep() {
    let fx = rl_f4();
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--parents",
        "--grep=seven",
        "main",
        "--",
        "foo",
    ]);
    assert_cli_success(
        &out,
        "rev-list --full-history --parents --grep=seven main -- foo",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven} {five}\n")
    );
}

#[test]
fn rl15_rewrite_ignores_max_count() {
    let fx = rl_f4();
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--parents",
        "-1",
        "main",
        "--",
        "foo",
    ]);
    assert_cli_success(&out, "rev-list --full-history --parents -1 main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven} {five}\n")
    );
}

#[test]
fn rl15_rewrite_stops_at_uninteresting() {
    let fx = rl_f4();
    let six = fx.rev_parse("six");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--parents",
        "main",
        "^six",
        "--",
        "foo",
    ]);
    assert_cli_success(&out, "rev-list --full-history --parents main ^six -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven} {six}\n")
    );
}

#[test]
fn rl15_boundary_uninteresting() {
    let fx = rl_f4();
    let five = fx.rev_parse("five");
    let six = fx.rev_parse("six");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--boundary",
        "--parents",
        "main",
        "^six",
        "--",
        "foo",
    ]);
    assert_cli_success(
        &out,
        "rev-list --full-history --boundary --parents main ^six -- foo",
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven} {six}\n-{six} {five}\n")
    );
}

#[test]
fn rl15_treesame_merge_kept() {
    let fx = rl_f4();
    let merge = fx.rev_parse("merge");
    let six = fx.rev_parse("six");
    let out = fx.run(&["rev-list", "--full-history", "--parents", "main", "--", "g"]);
    assert_cli_success(&out, "rev-list --full-history --parents main -- g");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{six} {merge}\n{merge}\n")
    );
}

#[test]
fn rl15_treesame_merge_dropped() {
    let fx = rl_f4();
    let six = fx.rev_parse("six");
    let out = fx.run(&["rev-list", "--full-history", "main", "--", "g"]);
    assert_cli_success(&out, "rev-list --full-history main -- g");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{six}\n"));
}

#[test]
fn rl15_bottom_is_relevant() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let six = fx.rev_parse("six");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--parents",
        "main",
        "^side",
        "--",
        "g",
    ]);
    assert_cli_success(&out, "rev-list --full-history --parents main ^side -- g");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{six} {merge}\n{merge} {one} {three}\n")
    );
}

#[test]
fn rl15_boundary_without_parents() {
    let fx = rl_f4();
    let five = fx.rev_parse("five");
    let six = fx.rev_parse("six");
    let out = fx.run(&[
        "rev-list",
        "--full-history",
        "--boundary",
        "main",
        "--",
        "g",
    ]);
    assert_cli_success(&out, "rev-list --full-history --boundary main -- g");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{six}\n-{five}\n")
    );
}

#[test]
fn rl15_mode_change() {
    let fx = rl_f4e();
    let eight = fx.rev_parse("eight");
    let out = fx.run(&["rev-list", "--full-history", "main", "--", "foo"]);
    assert_cli_success(&out, "rev-list --full-history main -- foo (rl_f4e)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().next(), Some(eight.as_str()));
}

#[test]
fn rl15_symlink_transition() {
    let fx = rl_f4n();
    let nine = fx.rev_parse("nine");
    let out = fx.run(&["rev-list", "--full-history", "main", "--", "foo"]);
    assert_cli_success(&out, "rev-list --full-history main -- foo (rl_f4n)");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.lines().next(), Some(nine.as_str()));
}

// --- RL-16: `--ancestry-path[=<commit>]` (46 integration gates) ---

/// GC-RL-04 fixture `rl_f5()`: t6019 criss-cross — `A`, `xb` (`B`), `xc` (`C`),
/// `xbc` (`commit-tree -p B -p C`), `xcb` (`commit-tree -p C -p B`), `main` (`D`).
/// Lightweight tags `A`, `B`, `C`, `D` and branches `xb`, `xc`, `xbc`, `xcb`, `main`.
fn rl_f5() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f5 tempdir");
    let repo_dir = root.path().join("repo");
    let home_dir = root.path().join("home");
    let xdg_dir = root.path().join("xdg");
    let global_db = root.path().join("global.db");
    let system_db = root.path().join("system.db");
    fs::create_dir_all(&repo_dir).expect("create repo_dir");
    fs::create_dir_all(&home_dir).expect("create home_dir");
    fs::create_dir_all(&xdg_dir).expect("create xdg_dir");

    let fixture = RlFixture {
        _root: root,
        repo_dir,
        home_dir,
        xdg_dir,
        global_db,
        system_db,
    };

    assert_cli_success(
        &fixture.run(&["init", "--initial-branch=main"]),
        "init rl_f5",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.name", "RL Tester"]),
        "config user.name",
    );
    assert_cli_success(
        &fixture.run(&["config", "user.email", "rl@example.com"]),
        "config user.email",
    );

    let base_ts: u64 = 1_700_000_000;

    // A on main
    fs::write(fixture.repo_dir.join("a"), "A\n").expect("write a");
    assert_cli_success(&fixture.run(&["add", "a"]), "add a");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "A", "--no-verify"], base_ts + 10),
        "commit A",
    );
    assert_cli_success(&fixture.run(&["tag", "A"]), "tag A");

    // xb -> B
    assert_cli_success(&fixture.run(&["branch", "xb", "A"]), "branch xb");
    assert_cli_success(&fixture.run(&["switch", "xb"]), "switch xb");
    fs::write(fixture.repo_dir.join("b"), "B\n").expect("write b");
    assert_cli_success(&fixture.run(&["add", "b"]), "add b");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "B", "--no-verify"], base_ts + 20),
        "commit B",
    );
    assert_cli_success(&fixture.run(&["tag", "B"]), "tag B");

    // xc -> C
    assert_cli_success(&fixture.run(&["branch", "xc", "A"]), "branch xc");
    assert_cli_success(&fixture.run(&["switch", "xc"]), "switch xc");
    fs::write(fixture.repo_dir.join("c"), "C\n").expect("write c");
    assert_cli_success(&fixture.run(&["add", "c"]), "add c");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "C", "--no-verify"], base_ts + 30),
        "commit C",
    );
    assert_cli_success(&fixture.run(&["tag", "C"]), "tag C");

    let b_tree = fixture.rev_parse("B^{tree}");
    let b_oid = fixture.rev_parse("B");
    let c_oid = fixture.rev_parse("C");

    // xbc = commit-tree -p B -p C
    let xbc_out = fixture.run_with_dates(
        &[
            "commit-tree",
            &b_tree,
            "-p",
            &b_oid,
            "-p",
            &c_oid,
            "-m",
            "xbc",
        ],
        base_ts + 40,
    );
    assert_cli_success(&xbc_out, "commit-tree xbc");
    let xbc_oid = String::from_utf8_lossy(&xbc_out.stdout).trim().to_string();
    assert_cli_success(&fixture.run(&["branch", "xbc", &xbc_oid]), "branch xbc");

    // xcb = commit-tree -p C -p B
    let xcb_out = fixture.run_with_dates(
        &[
            "commit-tree",
            &b_tree,
            "-p",
            &c_oid,
            "-p",
            &b_oid,
            "-m",
            "xcb",
        ],
        base_ts + 50,
    );
    assert_cli_success(&xcb_out, "commit-tree xcb");
    let xcb_oid = String::from_utf8_lossy(&xcb_out.stdout).trim().to_string();
    assert_cli_success(&fixture.run(&["branch", "xcb", &xcb_oid]), "branch xcb");

    // main -> D
    assert_cli_success(&fixture.run(&["switch", "main"]), "switch main");
    fs::write(fixture.repo_dir.join("d"), "D\n").expect("write d");
    assert_cli_success(&fixture.run(&["add", "d"]), "add d");
    assert_cli_success(
        &fixture.run_with_dates(&["commit", "-m", "D", "--no-verify"], base_ts + 60),
        "commit D",
    );
    assert_cli_success(&fixture.run(&["tag", "D"]), "tag D");

    fixture
}

rl_refusal_gates!(
    U,
    (
        rl16_no_bottom__msg,
        rl16_no_bottom__code,
        rl16_no_bottom__exit,
        rl16_no_bottom__stdout,
        rl16_no_bottom__json,
        rl16_no_bottom__machine_lines,
        rl16_no_bottom__machine_json
    ),
    rl_f5(),
    ["rev-list", "--ancestry-path", "xbc"],
    "--ancestry-path given but there are no bottom commits"
);

rl_refusal_gates!(
    E,
    (
        rl16_bad_commit__msg,
        rl16_bad_commit__code,
        rl16_bad_commit__exit,
        rl16_bad_commit__stdout,
        rl16_bad_commit__json,
        rl16_bad_commit__machine_lines,
        rl16_bad_commit__machine_json
    ),
    rl_f5(),
    ["rev-list", "--ancestry-path=nosuch", "A..xbc"],
    "could not get commit for --ancestry-path argument nosuch"
);

rl_refusal_gates!(
    X,
    (
        rl16_children_pathspec__msg,
        rl16_children_pathspec__code,
        rl16_children_pathspec__exit,
        rl16_children_pathspec__stdout,
        rl16_children_pathspec__json,
        rl16_children_pathspec__machine_lines,
        rl16_children_pathspec__machine_json,
        rl16_children_pathspec__hint
    ),
    rl_f4(),
    [
        "rev-list",
        "--children",
        "--ancestry-path=root",
        "main",
        "--",
        "foo"
    ],
    "--children with --ancestry-path and a pathspec is not supported by libra rev-list",
    "drop the option, or run without a pathspec"
);

rl_refusal_gates!(
    X,
    (
        rl16_first_parent_pathspec__msg,
        rl16_first_parent_pathspec__code,
        rl16_first_parent_pathspec__exit,
        rl16_first_parent_pathspec__stdout,
        rl16_first_parent_pathspec__json,
        rl16_first_parent_pathspec__machine_lines,
        rl16_first_parent_pathspec__machine_json,
        rl16_first_parent_pathspec__hint
    ),
    rl_f4(),
    [
        "rev-list",
        "--first-parent",
        "--ancestry-path=root",
        "main",
        "--",
        "foo"
    ],
    "--first-parent with --ancestry-path and a pathspec is not supported by libra rev-list",
    "drop the option, or run without a pathspec"
);

#[test]
fn rl16_cb_bc() {
    let fx = rl_f5();
    let out = fx.run(&["rev-list", "--ancestry-path", "xcb..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path xcb..xbc");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl16_all_not_cb() {
    let fx = rl_f5();
    let out = fx.run(&["rev-list", "--ancestry-path", "--all", "^xcb"]);
    assert_cli_success(&out, "rev-list --ancestry-path --all ^xcb");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl16_a_bc() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let c = fx.rev_parse("C");
    let b = fx.rev_parse("B");
    let out = fx.run(&["rev-list", "--ancestry-path", "A..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path A..xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc}\n{c}\n{b}\n")
    );
}

#[test]
fn rl16_b_bc() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let out = fx.run(&["rev-list", "--ancestry-path", "B..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path B..xbc");
    assert_eq!(String::from_utf8_lossy(&out.stdout), format!("{xbc}\n"));
}

#[test]
fn rl16_commit_arg() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let b = fx.rev_parse("B");
    let out = fx.run(&["rev-list", "--ancestry-path=B", "A..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path=B A..xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc}\n{b}\n")
    );
}

#[test]
fn rl16_parents() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let b = fx.rev_parse("B");
    let c = fx.rev_parse("C");
    let out = fx.run(&["rev-list", "--ancestry-path", "--parents", "B..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path --parents B..xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc} {b} {c}\n")
    );
}

#[test]
fn rl16_count() {
    let fx = rl_f5();
    let out = fx.run(&["rev-list", "--ancestry-path", "--count", "A..xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path --count A..xbc");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "3\n");
}

#[test]
fn rl16_anchor_without_bottom() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let b = fx.rev_parse("B");
    let a = fx.rev_parse("A");
    let out = fx.run(&["rev-list", "--ancestry-path=B", "xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path=B xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc}\n{b}\n{a}\n")
    );
}

#[test]
fn rl16_anchor_union() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let c = fx.rev_parse("C");
    let b = fx.rev_parse("B");
    let out = fx.run(&[
        "rev-list",
        "--ancestry-path=B",
        "--ancestry-path=C",
        "A..xbc",
    ]);
    assert_cli_success(&out, "rev-list --ancestry-path=B --ancestry-path=C A..xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc}\n{c}\n{b}\n")
    );
}

#[test]
fn rl16_pathspec_full_history() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&["rev-list", "--ancestry-path=root", "main", "--", "foo"]);
    assert_cli_success(&out, "rev-list --ancestry-path=root main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven}\n{five}\n{merge}\n{three}\n{two}\n{one}\n")
    );
}

#[test]
fn rl16_pathspec_parents() {
    let fx = rl_f4();
    let one = fx.rev_parse("one");
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&[
        "rev-list",
        "--ancestry-path=root",
        "--parents",
        "main",
        "--",
        "foo",
    ]);
    assert_cli_success(&out, "rev-list --ancestry-path=root --parents main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "{seven} {five}\n{five} {merge}\n{merge} {two} {three}\n{three} {one}\n{two} {one}\n{one}\n"
        )
    );
}

#[test]
fn rl16_range_pathspec() {
    let fx = rl_f4();
    let two = fx.rev_parse("two");
    let three = fx.rev_parse("three");
    let merge = fx.rev_parse("merge");
    let five = fx.rev_parse("five");
    let seven = fx.rev_parse("seven");
    let out = fx.run(&["rev-list", "--ancestry-path", "root..main", "--", "foo"]);
    assert_cli_success(&out, "rev-list --ancestry-path root..main -- foo");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{seven}\n{five}\n{merge}\n{three}\n{two}\n")
    );
}

#[test]
fn rl16_boundary_without_parents() {
    let fx = rl_f4();
    let five = fx.rev_parse("five");
    let six = fx.rev_parse("six");
    let out = fx.run(&[
        "rev-list",
        "--ancestry-path=root",
        "--boundary",
        "main",
        "--",
        "g",
    ]);
    assert_cli_success(&out, "rev-list --ancestry-path=root --boundary main -- g");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{six}\n-{five}\n")
    );
}

#[test]
fn rl16_anchor_outside_walk_descendant() {
    let fx = rl_f5();
    let out = fx.run(&["rev-list", "--ancestry-path=B", "C"]);
    assert_cli_success(&out, "rev-list --ancestry-path=B C");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl16_anchor_outside_walk_ancestor() {
    let fx = rl_f5();
    let out = fx.run(&["rev-list", "--ancestry-path=xbc", "B"]);
    assert_cli_success(&out, "rev-list --ancestry-path=xbc B");
    assert!(out.stdout.is_empty());
}

#[test]
fn rl16_mixed_forms() {
    let fx = rl_f5();
    let xbc = fx.rev_parse("xbc");
    let b = fx.rev_parse("B");
    let a = fx.rev_parse("A");
    let out = fx.run(&["rev-list", "--ancestry-path=B", "--ancestry-path", "xbc"]);
    assert_cli_success(&out, "rev-list --ancestry-path=B --ancestry-path xbc");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("{xbc}\n{b}\n{a}\n")
    );
}

// --- RL-17: `--use-bitmap-index` no-op & `-z` rejection (9 integration gates) ---

rl_refusal_gates!(
    U,
    (
        rl17_bitmap_z__msg,
        rl17_bitmap_z__code,
        rl17_bitmap_z__exit,
        rl17_bitmap_z__stdout,
        rl17_bitmap_z__json,
        rl17_bitmap_z__machine_lines,
        rl17_bitmap_z__machine_json
    ),
    rl_f2(),
    ["rev-list", "-z", "--use-bitmap-index", "HEAD"],
    "-z option used with unsupported option"
);

#[test]
fn rl17_bitmap_noop() {
    let fx = rl_f2();
    let plain = fx.run(&["rev-list", "HEAD"]);
    assert_cli_success(&plain, "rev-list HEAD");
    let bitmap = fx.run(&["rev-list", "--use-bitmap-index", "HEAD"]);
    assert_cli_success(&bitmap, "rev-list --use-bitmap-index HEAD");
    assert_eq!(bitmap.stdout, plain.stdout);
}

#[test]
fn rl17_bitmap_objects() {
    let fx = rl_f2();
    let plain = fx.run(&["rev-list", "--objects", "HEAD"]);
    assert_cli_success(&plain, "rev-list --objects HEAD");
    let bitmap = fx.run(&["rev-list", "--objects", "--use-bitmap-index", "HEAD"]);
    assert_cli_success(&bitmap, "rev-list --objects --use-bitmap-index HEAD");
    assert_eq!(bitmap.stdout, plain.stdout);
}

// --- PLM-03: --missing=print-info, --unpacked, t6102, --disk-usage/bitmap, deferred options ---

#[test]
fn plm03_missing_print_info_lf_and_nul() {
    let fx = rl_f2();
    fs::create_dir_all(fx.repo_dir.join("sub")).expect("mkdir sub");
    fs::write(fx.repo_dir.join("sub/spaced name.txt"), "payload\n").expect("write spaced file");
    assert_cli_success(&fx.run(&["add", "sub/spaced name.txt"]), "add spaced file");
    assert_cli_success(
        &fx.run(&["commit", "-m", "add spaced", "--no-verify"]),
        "commit spaced",
    );

    let blob_out = fx.run(&["rev-parse", "HEAD:sub/spaced name.txt"]);
    assert_cli_success(&blob_out, "rev-parse blob");
    let blob_oid = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();
    let loose_path = fx
        .repo_dir
        .join(".libra/objects")
        .join(&blob_oid[..2])
        .join(&blob_oid[2..]);
    fs::remove_file(&loose_path).expect("remove loose blob to simulate missing");

    let lf = fx.run(&["rev-list", "--objects", "--missing=print-info", "HEAD"]);
    assert_cli_success(&lf, "missing=print-info LF");
    let lf_str = String::from_utf8_lossy(&lf.stdout);
    let expected_lf = format!("?{blob_oid} path=\"sub/spaced name.txt\" type=blob");
    assert!(
        lf_str.lines().any(|line| line == expected_lf),
        "expected `{expected_lf}` in LF output, got:\n{lf_str}"
    );

    let nul = fx.run(&[
        "rev-list",
        "-z",
        "--objects",
        "--missing=print-info",
        "HEAD",
    ]);
    assert_cli_success(&nul, "missing=print-info -z");
    let expected_nul = format!("{blob_oid}\0missing=yes\0path=sub/spaced name.txt\0type=blob\0");
    assert!(
        nul.stdout
            .windows(expected_nul.len())
            .any(|w| w == expected_nul.as_bytes()),
        "expected NUL print-info record `{expected_nul:?}` in {:?}",
        String::from_utf8_lossy(&nul.stdout)
    );
}

#[test]
fn plm03_unpacked_filters_packed_objects() {
    let fx = rl_f2();
    let repack = fx.run(&["repack", "-ad"]);
    assert_cli_success(&repack, "repack -ad");

    let after_repack = fx.run(&["rev-list", "--objects", "--unpacked", "HEAD"]);
    assert_cli_success(&after_repack, "rev-list --objects --unpacked after repack");
    assert!(
        String::from_utf8_lossy(&after_repack.stdout)
            .trim()
            .is_empty(),
        "expected empty output when all objects are packed, got: {}",
        String::from_utf8_lossy(&after_repack.stdout)
    );

    fs::write(
        fx.repo_dir.join("fresh_loose.txt"),
        "brand new loose blob\n",
    )
    .expect("write loose");
    assert_cli_success(&fx.run(&["add", "fresh_loose.txt"]), "add fresh");
    assert_cli_success(
        &fx.run(&["commit", "-m", "loose commit", "--no-verify"]),
        "commit fresh",
    );
    let new_head = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    let with_loose = fx.run(&["rev-list", "--objects", "--unpacked", "HEAD"]);
    assert_cli_success(&with_loose, "rev-list --objects --unpacked with new loose");
    let out = String::from_utf8_lossy(&with_loose.stdout);
    assert!(
        out.contains(&new_head),
        "new loose commit must appear: {out}"
    );
    assert!(
        out.contains(" fresh_loose.txt"),
        "new loose blob must appear: {out}"
    );
    assert!(
        !out.contains(" wanted_file"),
        "packed blob must be excluded: {out}"
    );
}

#[test]
fn plm03_t6102_expected_object_type_diagnostics() {
    use std::io::Write;

    use flate2::{Compression, write::ZlibEncoder};
    use git_internal::{hash::ObjectHash, internal::object::types::ObjectType};

    let write_raw_tree = |repo_dir: &std::path::Path, mode: &str, name: &str, oid_hex: &str| {
        let oid_bytes: Vec<u8> = (0..oid_hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&oid_hex[i..i + 2], 16).expect("hex byte"))
            .collect();
        let mut body = Vec::new();
        body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        body.extend_from_slice(&oid_bytes);
        let oid = ObjectHash::from_type_and_data(ObjectType::Tree, &body).to_string();
        let mut raw = Vec::new();
        raw.extend_from_slice(format!("tree {}\0", body.len()).as_bytes());
        raw.extend_from_slice(&body);
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw).expect("zlib write");
        let compressed = enc.finish().expect("zlib finish");
        let obj_path = repo_dir
            .join(".libra/objects")
            .join(&oid[..2])
            .join(&oid[2..]);
        fs::create_dir_all(obj_path.parent().expect("parent")).expect("mkdir objects");
        fs::write(&obj_path, compressed).expect("write loose tree");
        oid
    };

    let fx = rl_f2();
    let blob_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD:wanted_file"]).stdout)
        .trim()
        .to_string();
    let tree_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();

    // 1. Tree entry with blob mode pointing to a tree object -> `is not a blob`.
    let bad_tree_blob = write_raw_tree(&fx.repo_dir, "100644", "fake_blob", &tree_oid);
    let res1 = fx.run(&["rev-list", "--objects", &bad_tree_blob]);
    assert!(!res1.status.success(), "fake_blob tree walk must fail");
    let err1 = String::from_utf8_lossy(&res1.stderr);
    assert!(
        err1.contains(&format!("{tree_oid} is not a blob")),
        "expected `{tree_oid} is not a blob`, got:\n{err1}"
    );

    // 2. Tree entry with tree mode pointing to a blob object -> `is not a tree`.
    let bad_tree_dir = write_raw_tree(&fx.repo_dir, "40000", "fake_tree", &blob_oid);
    let res2 = fx.run(&["rev-list", "--objects", &bad_tree_dir]);
    assert!(!res2.status.success(), "fake_tree tree walk must fail");
    let err2 = String::from_utf8_lossy(&res2.stderr);
    assert!(
        err2.contains(&format!("{blob_oid} is not a tree")),
        "expected `{blob_oid} is not a tree`, got:\n{err2}"
    );

    // 3. Tag declaring `type commit` pointing to a blob -> `is not a commit`.
    let bad_tag_raw = format!(
        "object {blob_oid}\ntype commit\ntag badtag\ntagger RL <rl@example.com> 1700000100 +0000\n\nbad\n"
    );
    let tag_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        &fx.repo_dir,
        &bad_tag_raw,
    );
    assert_cli_success(&tag_out, "hash-object bad tag");
    let bad_tag_oid = String::from_utf8_lossy(&tag_out.stdout).trim().to_string();
    let res3 = fx.run(&["rev-list", "--objects", &bad_tag_oid]);
    assert!(!res3.status.success(), "bad tag target type must fail");
    let err3 = String::from_utf8_lossy(&res3.stderr);
    assert!(
        err3.contains(&format!("{blob_oid} is not a commit")),
        "expected `{blob_oid} is not a commit`, got:\n{err3}"
    );
}

#[test]
fn plm03_disk_usage_and_bitmap_index_parity() {
    let fx = rl_f2();
    let repack = fx.run(&["repack", "-adb"]);
    assert_cli_success(&repack, "repack -adb with bitmap");

    let pack_dir = fx.repo_dir.join(".libra/objects/pack");
    let has_bitmap = fs::read_dir(&pack_dir)
        .expect("read pack dir")
        .flatten()
        .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("bitmap"));
    assert!(has_bitmap, "repack -adb must produce a .bitmap file");

    let du_no_bm = fx.run(&["rev-list", "--objects", "--disk-usage", "HEAD"]);
    assert_cli_success(&du_no_bm, "disk-usage without bitmap");
    let du_bm = fx.run(&[
        "rev-list",
        "--objects",
        "--use-bitmap-index",
        "--disk-usage",
        "HEAD",
    ]);
    assert_cli_success(&du_bm, "disk-usage with bitmap");
    assert_eq!(du_bm.stdout, du_no_bm.stdout);
    let raw_bytes: u64 = String::from_utf8_lossy(&du_bm.stdout)
        .trim()
        .parse()
        .expect("bare --disk-usage outputs raw integer bytes");
    assert!(raw_bytes > 0);

    let du_human = fx.run(&[
        "rev-list",
        "--objects",
        "--use-bitmap-index",
        "--disk-usage=human",
        "HEAD",
    ]);
    assert_cli_success(&du_human, "disk-usage=human with bitmap");
    let human_str = String::from_utf8_lossy(&du_human.stdout).trim().to_string();
    assert!(
        human_str.ends_with(" bytes") || human_str.ends_with(" KiB"),
        "expected Git humanise bytes format, got: {human_str}"
    );

    let du_blob_none_no_bm = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "--disk-usage",
        "HEAD",
    ]);
    let du_blob_none_bm = fx.run(&[
        "rev-list",
        "--objects",
        "--use-bitmap-index",
        "--filter=blob:none",
        "--disk-usage",
        "HEAD",
    ]);
    assert_cli_success(&du_blob_none_no_bm, "du blob:none no bm");
    assert_cli_success(&du_blob_none_bm, "du blob:none bm");
    assert_eq!(du_blob_none_bm.stdout, du_blob_none_no_bm.stdout);

    let count_no_bm = fx.run(&["rev-list", "--count", "--objects", "HEAD"]);
    let count_bm = fx.run(&[
        "rev-list",
        "--count",
        "--objects",
        "--use-bitmap-index",
        "HEAD",
    ]);
    assert_cli_success(&count_no_bm, "count no bm");
    assert_cli_success(&count_bm, "count bm");
    assert_eq!(count_bm.stdout, count_no_bm.stdout);
}

#[test]
fn plm03_deferred_options_omitted_stdin_pretty_graph_end_of_options_and_hidden_refs() {
    let fx = rl_f2();
    let head_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let parent_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD~1"]).stdout)
        .trim()
        .to_string();

    // 1. `--filter-print-omitted` emits `~<oid>` lines.
    let omitted = fx.run(&[
        "rev-list",
        "--objects",
        "--filter=blob:none",
        "--filter-print-omitted",
        "HEAD",
    ]);
    assert_cli_success(&omitted, "filter-print-omitted");
    let omitted_str = String::from_utf8_lossy(&omitted.stdout);
    assert!(
        omitted_str.lines().any(|l| l.starts_with('~')),
        "expected ~<oid> omitted lines, got:\n{omitted_str}"
    );

    // 2. `--stdin` reads revisions and `--` pathspecs from stdin.
    let stdin_out = run_libra_command_with_stdin(
        &["rev-list", "--stdin"],
        &fx.repo_dir,
        &format!("{head_oid}\n^{parent_oid}\n"),
    );
    assert_cli_success(&stdin_out, "rev-list --stdin");
    assert_eq!(String::from_utf8_lossy(&stdin_out.stdout).trim(), head_oid);

    // 3. `--pretty=oneline`, `--format=%h %s`, `--no-commit-header`, `--graph`, `--end-of-options`.
    let oneline = fx.run(&["rev-list", "--pretty=oneline", "-1", "HEAD"]);
    assert_cli_success(&oneline, "pretty=oneline");
    assert!(
        String::from_utf8_lossy(&oneline.stdout).starts_with(&format!("{head_oid} ")),
        "expected `<oid> <subject>`, got: {}",
        String::from_utf8_lossy(&oneline.stdout)
    );

    let custom = fx.run(&[
        "rev-list",
        "--format=%s",
        "--no-commit-header",
        "-1",
        "HEAD",
    ]);
    assert_cli_success(&custom, "format --no-commit-header");
    assert!(
        !String::from_utf8_lossy(&custom.stdout).contains("commit "),
        "expected no commit header: {}",
        String::from_utf8_lossy(&custom.stdout)
    );

    let graphed = fx.run(&["rev-list", "--graph", "--topo-order", "HEAD"]);
    assert_cli_success(&graphed, "rev-list --graph --topo-order");
    assert!(
        String::from_utf8_lossy(&graphed.stdout).starts_with(&format!("* {head_oid}")),
        "expected `* <oid>` graph output, got:\n{}",
        String::from_utf8_lossy(&graphed.stdout)
    );

    let eoo = fx.run(&["rev-list", "--end-of-options", "HEAD"]);
    assert_cli_success(&eoo, "rev-list --end-of-options HEAD");
    assert!(String::from_utf8_lossy(&eoo.stdout).contains(&head_oid));

    // 4. `refs/hidden/*` and `refs/namespaces/*` created via `update-ref` work
    //    with `--all` and `--exclude-hidden=fetch` across both SQLite and Redb.
    assert_cli_success(
        &fx.run(&["update-ref", "refs/hidden/secret", &head_oid]),
        "create refs/hidden/secret",
    );
    assert_cli_success(
        &fx.run(&[
            "update-ref",
            "refs/namespaces/ns1/refs/heads/priv",
            &head_oid,
        ]),
        "create refs/namespaces/ns1/refs/heads/priv",
    );
    assert_cli_success(
        &fx.run(&["config", "transfer.hideRefs", "refs/hidden"]),
        "config hideRefs refs/hidden",
    );
    assert_cli_success(
        &fx.run(&[
            "config",
            "--add",
            "transfer.hideRefs",
            "refs/namespaces/ns1/refs/heads",
        ]),
        "config hideRefs refs/namespaces",
    );
    let glob_all = fx.run(&["rev-list", "--glob=refs/hidden/*"]);
    assert_cli_success(&glob_all, "glob refs/hidden/*");
    assert!(
        String::from_utf8_lossy(&glob_all.stdout).contains(&head_oid),
        "refs/hidden/secret must be discoverable via --glob"
    );
    let glob_hidden = fx.run(&["rev-list", "--exclude-hidden=fetch", "--glob=refs/hidden/*"]);
    assert_cli_success(&glob_hidden, "exclude-hidden glob refs/hidden/*");
    assert!(
        String::from_utf8_lossy(&glob_hidden.stdout)
            .trim()
            .is_empty(),
        "refs/hidden/secret must be hidden by --exclude-hidden=fetch, got: {}",
        String::from_utf8_lossy(&glob_hidden.stdout)
    );
    let glob_ns_hidden = fx.run(&[
        "rev-list",
        "--exclude-hidden=fetch",
        "--glob=refs/namespaces/ns1/refs/heads/*",
    ]);
    assert_cli_success(&glob_ns_hidden, "exclude-hidden glob refs/namespaces");
    assert!(
        String::from_utf8_lossy(&glob_ns_hidden.stdout)
            .trim()
            .is_empty(),
        "refs/namespaces/ns1/refs/heads/priv must be hidden by --exclude-hidden=fetch"
    );
}

#[test]
fn plm03_default_treesame_history_simplification_vs_full_history() {
    let fx = rl_f2();
    // Create a branch `side` modifying `wanted_file`, then merge back into `main`
    // keeping `main`'s version of `wanted_file` (so merge is TREESAME to first parent!).
    assert_cli_success(&fx.run(&["switch", "-c", "side"]), "switch -c side");
    fs::write(fx.repo_dir.join("wanted_file"), "side edit\n").expect("write side wanted");
    assert_cli_success(&fx.run(&["add", "wanted_file"]), "add side wanted");
    assert_cli_success(
        &fx.run(&["commit", "-m", "side wanted", "--no-verify"]),
        "commit side wanted",
    );
    let side_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();

    assert_cli_success(&fx.run(&["switch", "main"]), "switch main");
    fs::write(fx.repo_dir.join("other.txt"), "main other\n").expect("write main other");
    assert_cli_success(&fx.run(&["add", "other.txt"]), "add main other");
    assert_cli_success(
        &fx.run(&["commit", "-m", "main other", "--no-verify"]),
        "commit main other",
    );
    let main_oid = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD"]).stdout)
        .trim()
        .to_string();
    let main_tree = String::from_utf8_lossy(&fx.run(&["rev-parse", "HEAD^{tree}"]).stdout)
        .trim()
        .to_string();

    // Synthesize a merge commit whose tree equals `main_tree` (TREESAME to main on `wanted_file`).
    let merge_raw = format!(
        "tree {main_tree}\nparent {main_oid}\nparent {side_oid}\nauthor RL <rl@example.com> 1700000999 +0000\ncommitter RL <rl@example.com> 1700000999 +0000\n\nmerge keeping main wanted_file\n"
    );
    let merge_out = run_libra_command_with_stdin(
        &["hash-object", "-t", "commit", "-w", "--stdin"],
        &fx.repo_dir,
        &merge_raw,
    );
    assert_cli_success(&merge_out, "hash-object merge commit");
    let merge_oid = String::from_utf8_lossy(&merge_out.stdout)
        .trim()
        .to_string();

    // Default history simplification prunes the TREESAME merge and side branch.
    let default_out = fx.run(&["rev-list", &merge_oid, "--", "wanted_file"]);
    assert_cli_success(&default_out, "default TREESAME pathspec walk");
    let default_str = String::from_utf8_lossy(&default_out.stdout);
    assert!(
        !default_str.contains(&side_oid),
        "default simplification must prune side branch commit {side_oid}, got:\n{default_str}"
    );
    assert!(
        !default_str.contains(&merge_oid),
        "default simplification must drop TREESAME merge {merge_oid}, got:\n{default_str}"
    );

    // `--full-history` retains the side branch commit and merge.
    let full_out = fx.run(&[
        "rev-list",
        "--full-history",
        &merge_oid,
        "--",
        "wanted_file",
    ]);
    assert_cli_success(&full_out, "full-history pathspec walk");
    let full_str = String::from_utf8_lossy(&full_out.stdout);
    assert!(
        full_str.contains(&side_oid),
        "--full-history must retain side branch commit {side_oid}, got:\n{full_str}"
    );
}
