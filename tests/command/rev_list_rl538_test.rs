//! Issue #538 (`rev-list`) compatibility test suite (`rl538`), starting with
//! RL-01 count-option grammar and diagnostics.

#![allow(non_snake_case)]

use std::{fs, path::PathBuf, process::Output};

use tempfile::TempDir;

use super::{assert_cli_success, run_libra_command_with_env};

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

/// GC-RL-05 refusal gate family generator. Each U-type entry expands into 7
/// independent single-predicate test functions (`__msg`, `__code`, `__exit`,
/// `__stdout`, `__json`, `__machine_lines`, `__machine_json`).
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
