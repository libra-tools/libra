//! Issue #538 (`rev-list`) compatibility test suite (`rl538`), starting with
//! RL-01 count-option grammar and diagnostics.

#![allow(non_snake_case)]

use std::{fs, path::PathBuf, process::Output};

use tempfile::TempDir;

use super::{assert_cli_success, run_libra_command_with_env, run_libra_command_with_stdin_and_env};

struct RlFixture {
    _root: TempDir,
    repo_dir: PathBuf,
    home_dir: PathBuf,
    xdg_dir: PathBuf,
    global_db: PathBuf,
    system_db: PathBuf,
}

impl RlFixture {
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

/// GC-RL-04 fixture `rl_f1()`: 5 linear commits on `main`, file `a` set to
/// `"1"`..`"5"` with strictly increasing timestamps.
fn rl_f1() -> RlFixture {
    let root = tempfile::tempdir().expect("create rl_f1 tempdir");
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

    fixture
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
    let root = tempfile::tempdir().expect("create rl_f2 tempdir");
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

    fixture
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
