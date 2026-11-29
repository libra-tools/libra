//! CF-04 (M-FMT F1..F8): Output format, ordering, and default scope tests for `libra config`.

use std::fs;

use serial_test::serial;
use tempfile::tempdir;

use crate::command::{assert_cli_success, run_libra_command, run_libra_command_with_env};

/// CF-04 (M-FMT F1..F7): Comprehensive test matrix for `--list` and `--get-regexp`
/// ordering, formatting, scopes, and `--name-only`.
#[test]
#[serial(cwd, env)]
fn test_list_and_get_regexp_order_format_matrix() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    // Init repository
    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "init repo",
    );

    // Set global values in isolated environment
    assert_cli_success(
        &run_libra_command(&["config", "--global", "global.first", "g1"], &repo),
        "set global.first",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--global", "global.second", "g2"], &repo),
        "set global.second",
    );

    // Set local values in non-alphabetical insertion order: zz, aa, mm
    assert_cli_success(
        &run_libra_command(&["config", "--local", "zz.key", "1"], &repo),
        "set zz.key",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "aa.key", "2"], &repo),
        "set aa.key 2",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "--add", "aa.key", "4"], &repo),
        "add aa.key 4",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "mm.key", "3"], &repo),
        "set mm.key",
    );

    // ─────────────────────────────────────────────────────────────────────────
    // F1: Default `--list` lists all scopes: global first, then local in insertion order
    // ─────────────────────────────────────────────────────────────────────────
    let out_list = run_libra_command(&["config", "--list"], &repo);
    assert_cli_success(&out_list, "config --list");
    let stdout_list = String::from_utf8_lossy(&out_list.stdout);
    let list_lines: Vec<&str> = stdout_list.lines().collect();

    // Global entries appear before local entries
    let g1_idx = list_lines
        .iter()
        .position(|l| l.starts_with("global.first="))
        .expect("global.first");
    let g2_idx = list_lines
        .iter()
        .position(|l| l.starts_with("global.second="))
        .expect("global.second");
    let zz_idx = list_lines
        .iter()
        .position(|l| l.starts_with("zz.key="))
        .expect("zz.key");
    let aa2_idx = list_lines
        .iter()
        .position(|l| *l == "aa.key=2")
        .expect("aa.key=2");
    let aa4_idx = list_lines
        .iter()
        .position(|l| *l == "aa.key=4")
        .expect("aa.key=4");
    let mm_idx = list_lines
        .iter()
        .position(|l| l.starts_with("mm.key="))
        .expect("mm.key");

    assert!(g1_idx < g2_idx, "global entries in insertion order");
    assert!(g2_idx < zz_idx, "global entries precede local entries");
    assert!(zz_idx < aa2_idx, "zz precedes aa (insertion order)");
    assert!(
        aa2_idx < aa4_idx,
        "aa.key=2 precedes aa.key=4 (multi-value insertion order)"
    );
    assert!(aa4_idx < mm_idx, "aa precedes mm (insertion order)");

    // `config list` subcommand has identical behavior
    let out_sub_list = run_libra_command(&["config", "list"], &repo);
    assert_cli_success(&out_sub_list, "config list");
    assert_eq!(out_sub_list.stdout, out_list.stdout);

    // ─────────────────────────────────────────────────────────────────────────
    // F2: `--get-regexp` formats as `key value` (space-delimited) and preserves order
    // ─────────────────────────────────────────────────────────────────────────
    let out_re = run_libra_command(&["config", "--get-regexp", r"\.key$"], &repo);
    assert_cli_success(&out_re, "config --get-regexp");
    let stdout_re = String::from_utf8_lossy(&out_re.stdout);
    let re_lines: Vec<&str> = stdout_re.lines().collect();
    assert_eq!(
        re_lines,
        vec!["zz.key 1", "aa.key 2", "aa.key 4", "mm.key 3"]
    );

    // ─────────────────────────────────────────────────────────────────────────
    // F3: `-z --list` and `-z --get-regexp` output `key\nvalue\0`
    // ─────────────────────────────────────────────────────────────────────────
    let out_z_re = run_libra_command(&["config", "-z", "--get-regexp", r"\.key$"], &repo);
    assert_cli_success(&out_z_re, "-z --get-regexp");
    assert_eq!(
        out_z_re.stdout,
        b"zz.key\n1\0aa.key\n2\0aa.key\n4\0mm.key\n3\0"
    );

    // ─────────────────────────────────────────────────────────────────────────
    // F4: `--name-only` outputs only keys; `-z` outputs `key\0`
    // ─────────────────────────────────────────────────────────────────────────
    let out_name_re =
        run_libra_command(&["config", "--name-only", "--get-regexp", r"\.key$"], &repo);
    assert_cli_success(&out_name_re, "--name-only --get-regexp");
    let name_re_str = String::from_utf8_lossy(&out_name_re.stdout);
    let name_re_lines: Vec<&str> = name_re_str.lines().collect();
    assert_eq!(name_re_lines, vec!["zz.key", "aa.key", "aa.key", "mm.key"]);

    let out_name_z_re = run_libra_command(
        &["config", "-z", "--name-only", "--get-regexp", r"\.key$"],
        &repo,
    );
    assert_cli_success(&out_name_z_re, "-z --name-only --get-regexp");
    assert_eq!(out_name_z_re.stdout, b"zz.key\0aa.key\0aa.key\0mm.key\0");

    let out_name_list = run_libra_command(&["config", "--name-only", "--local", "--list"], &repo);
    assert_cli_success(&out_name_list, "--name-only --local --list");
    let name_list_str = String::from_utf8_lossy(&out_name_list.stdout);
    let name_list_lines: Vec<&str> = name_list_str
        .lines()
        .filter(|l| l.ends_with(".key"))
        .collect();
    assert_eq!(
        name_list_lines,
        vec!["zz.key", "aa.key", "aa.key", "mm.key"]
    );

    // ─────────────────────────────────────────────────────────────────────────
    // F5: Explicit scope `--local --list` outputs only local entries
    // ─────────────────────────────────────────────────────────────────────────
    let out_local_list = run_libra_command(&["config", "--local", "--list"], &repo);
    assert_cli_success(&out_local_list, "--local --list");
    let stdout_local = String::from_utf8_lossy(&out_local_list.stdout);
    assert!(!stdout_local.contains("global.first"));
    assert!(stdout_local.contains("zz.key=1"));

    // ─────────────────────────────────────────────────────────────────────────
    // F6: JSON output has entries with `scope` field matching human order
    // ─────────────────────────────────────────────────────────────────────────
    let out_json_list = run_libra_command(&["--machine", "config", "--list"], &repo);
    assert_cli_success(&out_json_list, "--machine config --list");
    let json_list: serde_json::Value =
        serde_json::from_slice(&out_json_list.stdout).expect("parse JSON list");
    assert_eq!(json_list["ok"], true);
    assert_eq!(json_list["data"]["scope"], "all");
    let entries = json_list["data"]["entries"]
        .as_array()
        .expect("entries array");
    assert!(
        entries
            .iter()
            .any(|e| e["scope"] == "global" && e["key"] == "global.first")
    );
    assert!(
        entries
            .iter()
            .any(|e| e["scope"] == "local" && e["key"] == "zz.key")
    );

    let out_json_re = run_libra_command(&["--machine", "config", "--get-regexp", r"\.key$"], &repo);
    assert_cli_success(&out_json_re, "--machine config --get-regexp");
    let json_re: serde_json::Value =
        serde_json::from_slice(&out_json_re.stdout).expect("parse JSON get-regexp");
    assert_eq!(json_re["ok"], true);
    assert_eq!(json_re["data"]["scope"], "all");
    let re_entries = json_re["data"]["entries"]
        .as_array()
        .expect("re entries array");
    assert_eq!(re_entries.len(), 4);
    assert_eq!(re_entries[0]["key"], "zz.key");
    assert_eq!(re_entries[0]["value"], "1");
    assert_eq!(re_entries[0]["scope"], "local");
}

/// CF-04 (M-FMT F8): Upstream Git t1300 ports covering --get-regexp and --name-only.
#[test]
#[serial(cwd, env)]
fn test_t1300_get_regexp_name_only() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    assert_cli_success(
        &run_libra_command(&["init", "--vault", "false"], &repo),
        "init repo",
    );

    // t1300:580-640
    assert_cli_success(
        &run_libra_command(&["config", "--local", "section.val", "hello"], &repo),
        "set section.val",
    );
    assert_cli_success(
        &run_libra_command(&["config", "--local", "section.empty", ""], &repo),
        "set section.empty",
    );

    let out = run_libra_command(&["config", "--local", "--get-regexp", r"section\."], &repo);
    assert_cli_success(&out, "get-regexp");
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout_str.lines().collect();
    assert_eq!(lines, vec!["section.val hello", "section.empty "]);

    let out_name = run_libra_command(
        &[
            "config",
            "--local",
            "--name-only",
            "--get-regexp",
            r"section\.",
        ],
        &repo,
    );
    assert_cli_success(&out_name, "--name-only --get-regexp");
    let name_str = String::from_utf8_lossy(&out_name.stdout);
    let name_lines: Vec<&str> = name_str.lines().collect();
    assert_eq!(name_lines, vec!["section.val", "section.empty"]);

    // t1300:1266 --null --get-regexp
    let out_null = run_libra_command(
        &["config", "--local", "--null", "--get-regexp", r"section\."],
        &repo,
    );
    assert_cli_success(&out_null, "--null --get-regexp");
    assert_eq!(out_null.stdout, b"section.val\nhello\0section.empty\n\0");

    let out_null_name = run_libra_command(
        &[
            "config",
            "--local",
            "--null",
            "--name-only",
            "--get-regexp",
            r"section\.",
        ],
        &repo,
    );
    assert_cli_success(&out_null_name, "--null --name-only --get-regexp");
    assert_eq!(out_null_name.stdout, b"section.val\0section.empty\0");
}

#[test]
#[serial(cwd)]
fn test_cf_105_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    for (key, value) in [("a.one", "1"), ("b.two", "2")] {
        assert_cli_success(
            &run_libra_command(&["config", "--local", key, value], repo.path()),
            "set",
        );
    }
    let legacy = run_libra_command(&["config", "--local", "--list"], repo.path());
    let sub = run_libra_command(&["config", "list", "--local"], repo.path());
    assert_cli_success(&legacy, "--list");
    assert_cli_success(&sub, "config list");
    assert_eq!(legacy.stdout, sub.stdout, "same order and formatting");
}

#[test]
#[serial(cwd)]
fn test_cf_47_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    assert_cli_success(
        &run_libra_command(&["config", "--local", "alpha.one", "v1"], repo.path()),
        "set",
    );
    let list = run_libra_command(&["config", "--local", "-z", "--list"], repo.path());
    assert_cli_success(&list, "-z --list");
    assert!(
        list.stdout
            .windows(b"alpha.one\nv1\0".len())
            .any(|w| w == b"alpha.one\nv1\0"),
        "NUL list record is key\\nvalue\\0: {:?}",
        list.stdout
    );
    let regexp = run_libra_command(
        &["config", "--local", "-z", "--get-regexp", "^alpha\\."],
        repo.path(),
    );
    assert_cli_success(&regexp, "-z --get-regexp");
    assert_eq!(regexp.stdout, b"alpha.one\nv1\0");
}

#[test]
#[serial(env)]
fn test_cf_51_predicates() {
    const SENTINEL: &str = "cf51-plaintext-sentinel";
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    assert_cli_success(
        &run_libra_command(
            &["config", "--local", "multi.value", "line1\nline2"],
            repo.path(),
        ),
        "multiline",
    );
    assert_cli_success(
        &run_libra_command(
            &[
                "config",
                "set",
                "--local",
                "--encrypt",
                "ordinary.blob",
                SENTINEL,
            ],
            repo.path(),
        ),
        "encrypted",
    );
    let listed = run_libra_command(&["config", "--local", "--list"], repo.path());
    assert_cli_success(&listed, "--list");
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(
        text.contains("multi.value=line1\nline2"),
        "multiline verbatim: {text}"
    );
    assert!(
        text.contains("ordinary.blob=<REDACTED>"),
        "encrypted redacted: {text}"
    );
    assert!(!text.contains(SENTINEL), "plaintext must not leak");
}

#[test]
#[serial(cwd)]
fn test_cf_48_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    for (key, value) in [("name.one", "1"), ("name.two", "2")] {
        assert_cli_success(
            &run_libra_command(&["config", "--local", key, value], repo.path()),
            "set",
        );
    }
    let list = run_libra_command(&["config", "--local", "--list", "--name-only"], repo.path());
    assert_cli_success(&list, "--list --name-only");
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(stdout.lines().any(|line| line == "name.one"));
    assert!(stdout.lines().all(|line| !line.contains('=')));

    let regexp = run_libra_command(
        &[
            "config",
            "--local",
            "--get-regexp",
            "^name\\.",
            "--name-only",
        ],
        repo.path(),
    );
    assert_cli_success(&regexp, "--get-regexp --name-only");
    assert_eq!(
        String::from_utf8_lossy(&regexp.stdout)
            .lines()
            .collect::<Vec<_>>(),
        vec!["name.one", "name.two"]
    );

    let nul = run_libra_command(
        &["config", "--local", "-z", "--list", "--name-only"],
        repo.path(),
    );
    assert_cli_success(&nul, "-z --list --name-only");
    assert!(
        nul.stdout
            .windows(b"name.one\0".len())
            .any(|w| w == b"name.one\0")
    );
}

#[test]
#[serial(cwd, env)]
fn test_cf_49_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    assert_cli_success(&run_libra_command(&["init"], &repo), "init");
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let xdg = home.join("xdg");
    let global = temp.path().join("global.db");
    let system = temp.path().join("system.db");
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global.to_str().unwrap()),
        ("LIBRA_CONFIG_SYSTEM_DB", system.to_str().unwrap()),
    ];
    for (scope, key) in [
        ("--local", "scope.local"),
        ("--global", "scope.global"),
        ("--system", "scope.system"),
    ] {
        assert_cli_success(
            &run_libra_command_with_env(&["config", scope, key, "v"], &repo, &envs),
            scope,
        );
        let listed = run_libra_command_with_env(&["config", scope, "--list"], &repo, &envs);
        assert_cli_success(&listed, scope);
        let text = String::from_utf8_lossy(&listed.stdout);
        assert!(text.contains(&format!("{key}=v")), "{scope}: {text}");
        for (other_scope, other_key) in [
            ("--local", "scope.local"),
            ("--global", "scope.global"),
            ("--system", "scope.system"),
        ] {
            if other_scope != scope {
                assert!(
                    !text.contains(other_key),
                    "{scope} leaks {other_key}: {text}"
                );
            }
        }
    }
}

#[test]
#[serial(cwd)]
fn test_cf_50_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], repo.path()),
        "init",
    );
    for (key, value) in [("json.one", "1"), ("json.two", "2")] {
        assert_cli_success(
            &run_libra_command(&["config", "--local", key, value], repo.path()),
            "set",
        );
    }
    for args in [
        vec!["config", "--local", "--list"],
        vec!["config", "--local", "--get-regexp", "^json\\."],
    ] {
        let human = run_libra_command(&args, repo.path());
        assert_cli_success(&human, "human");
        let human_keys: Vec<String> = String::from_utf8_lossy(&human.stdout)
            .lines()
            .map(|line| line.split(['=', ' ']).next().unwrap_or(line).to_string())
            .collect();
        let mut json_args = vec!["--json"];
        json_args.extend(args.iter().copied());
        let json = run_libra_command(&json_args, repo.path());
        assert_cli_success(&json, "json");
        let parsed: serde_json::Value = serde_json::from_slice(&json.stdout).expect("json");
        let entries = parsed["data"]["entries"].as_array().expect("entries");
        let json_keys: Vec<String> = entries
            .iter()
            .map(|entry| entry["key"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(human_keys, json_keys, "order for {args:?}");
        assert!(
            entries.iter().all(|entry| entry.get("scope").is_some()),
            "every entry has scope: {parsed}"
        );
        assert!(
            entries
                .iter()
                .all(|entry| entry.get("value").is_some() && entry.get("encrypted").is_some()),
            "existing fields remain: {parsed}"
        );
    }
}

#[test]
#[serial(cwd)]
fn test_cf_52_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(
        &run_libra_command(&["init", "--vault=false"], repo.path()),
        "init",
    );
    for (key, value) in [("up.one", "1"), ("up.empty", ""), ("up.two", "2")] {
        assert_cli_success(
            &run_libra_command(&["config", "--local", key, value], repo.path()),
            "set",
        );
    }
    let regexp = run_libra_command(
        &["config", "--local", "--get-regexp", "^up\\."],
        repo.path(),
    );
    assert_cli_success(&regexp, "get-regexp");
    assert_eq!(
        String::from_utf8_lossy(&regexp.stdout).trim_end(),
        "up.one 1\nup.empty \nup.two 2"
    );
    let name_only = run_libra_command(
        &["config", "--local", "--name-only", "--get-regexp", "^up\\."],
        repo.path(),
    );
    assert_cli_success(&name_only, "name-only");
    assert_eq!(
        String::from_utf8_lossy(&name_only.stdout).trim(),
        "up.one\nup.empty\nup.two"
    );
    let null = run_libra_command(
        &["config", "--local", "-z", "--get-regexp", "^up\\."],
        repo.path(),
    );
    assert_cli_success(&null, "null get-regexp");
    assert_eq!(null.stdout, b"up.one\n1\0up.empty\n\0up.two\n2\0");
}

#[test]
#[serial(cwd)]
fn test_cf_106_predicates() {
    let repo = tempdir().unwrap();
    assert_cli_success(&run_libra_command(&["init"], repo.path()), "init");
    for (key, value) in [
        ("zz.key", "1"),
        ("aa.key", "2"),
        ("aa.key", "4"),
        ("mm.key", "3"),
    ] {
        assert_cli_success(
            &run_libra_command(&["config", "--add", key, value], repo.path()),
            "add",
        );
    }
    let out = run_libra_command(&["config", "--get-regexp", "^(zz|aa|mm)\\."], repo.path());
    assert_cli_success(&out, "get-regexp");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim_end(),
        "zz.key 1\naa.key 2\naa.key 4\nmm.key 3"
    );
}

#[test]
#[serial(cwd, env)]
fn test_cf_04_predicates() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let backend_env = [("LIBRA_STORAGE_BACKEND", "sqlite")];
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &repo, &backend_env),
        "init",
    );
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let xdg = home.join("xdg");
    let global = temp.path().join("global-dir").join("config.db");
    let system = temp.path().join("system-dir").join("config.db");
    fs::create_dir_all(global.parent().unwrap()).unwrap();
    fs::create_dir_all(system.parent().unwrap()).unwrap();
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global.to_str().unwrap()),
        ("LIBRA_CONFIG_SYSTEM_DB", system.to_str().unwrap()),
        // Worktree scope is exercised on the SQLite configuration backend.
        ("LIBRA_STORAGE_BACKEND", "sqlite"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["config", "--local", "order.k", "local"], &repo, &envs),
        "local",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "--local", "order.k2", "local2"], &repo, &envs),
        "local2",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "--global", "order.k", "global"], &repo, &envs),
        "global",
    );
    let system_repo = temp.path().join("system-repo");
    fs::create_dir_all(&system_repo).unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &system_repo, &backend_env),
        "system init",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--system", "order.k", "system"],
            &system_repo,
            &envs,
        ),
        "system",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--worktree", "order.k", "worktree"],
            &repo,
            &envs,
        ),
        "worktree",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--worktree", "order.k2", "worktree2"],
            &repo,
            &envs,
        ),
        "worktree2",
    );
    let worktree_only =
        run_libra_command_with_env(&["config", "--worktree", "--list"], &repo, &envs);
    assert_cli_success(&worktree_only, "worktree list");
    let worktree_text = String::from_utf8_lossy(&worktree_only.stdout);
    assert!(
        worktree_text.contains("order.k=worktree"),
        "{worktree_text}"
    );
    assert!(!worktree_text.contains("order.k=local"), "{worktree_text}");
    assert!(!worktree_text.contains("order.k=global"), "{worktree_text}");
    let cascaded_get = run_libra_command_with_env(&["config", "get", "order.k"], &repo, &envs);
    assert_cli_success(&cascaded_get, "cascade get");
    assert_eq!(
        String::from_utf8_lossy(&cascaded_get.stdout).trim(),
        "worktree",
        "worktree must have the highest precedence"
    );
    let local_get =
        run_libra_command_with_env(&["config", "--local", "--get", "order.k"], &repo, &envs);
    assert_cli_success(&local_get, "local get");
    assert_eq!(String::from_utf8_lossy(&local_get.stdout).trim(), "local");

    // A no-scope list from the local repository reads all four stores.
    let list = run_libra_command_with_env(&["config", "--list"], &repo, &envs);
    assert_cli_success(&list, "no-scope list");
    let text = String::from_utf8_lossy(&list.stdout);
    assert!(text.contains("order.k=local"), "{text}");
    assert!(text.contains("order.k=global"), "{text}");
    assert!(text.contains("order.k=system"), "{text}");
    assert!(text.contains("order.k=worktree"), "{text}");
    let system_pos = text.find("order.k=system").unwrap();
    let global_pos = text.find("order.k=global").unwrap();
    let local_pos = text.find("order.k=local").unwrap();
    let cascade_worktree_pos = text.find("order.k=worktree").unwrap();
    assert!(
        system_pos < global_pos && global_pos < local_pos && local_pos < cascade_worktree_pos,
        "scope order: {text}"
    );
    let local2_pos = text.find("order.k2=local2").unwrap();
    assert!(local_pos < local2_pos, "insertion order: {text}");
    let worktree_pos = text.find("order.k=worktree").unwrap();
    let worktree2_pos = text.find("order.k2=worktree2").unwrap();
    assert!(
        worktree_pos < worktree2_pos,
        "worktree insertion order: {text}"
    );
    for line in text.lines().filter(|line| line.contains("order.")) {
        assert!(line.contains('='), "{line}");
    }
}

#[test]
fn test_worktree_scope_is_independent_per_worktree() {
    let temp = tempdir().unwrap();
    let repo = temp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    let home = temp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let xdg = home.join("xdg");
    let global_db = temp.path().join("global.db");
    let system_db = temp.path().join("system.db");
    let envs = [
        ("HOME", home.to_str().unwrap()),
        ("XDG_CONFIG_HOME", xdg.to_str().unwrap()),
        ("LIBRA_CONFIG_GLOBAL_DB", global_db.to_str().unwrap()),
        ("LIBRA_CONFIG_SYSTEM_DB", system_db.to_str().unwrap()),
        ("LIBRA_STORAGE_BACKEND", "sqlite"),
    ];
    assert_cli_success(
        &run_libra_command_with_env(&["init", "--vault=false"], &repo, &envs),
        "init",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.name", "T"], &repo, &envs),
        "name",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["config", "user.email", "t@example.com"], &repo, &envs),
        "email",
    );
    fs::write(repo.join("f.txt"), "x").unwrap();
    assert_cli_success(
        &run_libra_command_with_env(&["add", "f.txt"], &repo, &envs),
        "add",
    );
    assert_cli_success(
        &run_libra_command_with_env(&["commit", "-m", "c"], &repo, &envs),
        "commit",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--worktree", "wt.only", "main-value"],
            &repo,
            &envs,
        ),
        "main worktree config",
    );
    let linked = temp.path().join("linked");
    assert_cli_success(
        &run_libra_command_with_env(
            &[
                "worktree",
                "add",
                "linked",
                "--path",
                linked.to_str().unwrap(),
            ],
            &repo,
            &envs,
        ),
        "worktree add",
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--worktree", "wt.other", "linked-other"],
            &linked,
            &envs,
        ),
        "linked worktree creates its own overlay",
    );
    let linked_list =
        run_libra_command_with_env(&["config", "--worktree", "--list"], &linked, &envs);
    assert_cli_success(&linked_list, "linked worktree list");
    let linked_text = String::from_utf8_lossy(&linked_list.stdout);
    assert!(
        !linked_text.contains("wt.only=main-value"),
        "linked worktree must not see the main worktree overlay: {linked_text}"
    );
    assert!(
        linked_text.contains("wt.other=linked-other"),
        "{linked_text}"
    );
    assert_cli_success(
        &run_libra_command_with_env(
            &["config", "--worktree", "wt.only", "linked-value"],
            &linked,
            &envs,
        ),
        "linked worktree config",
    );
    let main_get =
        run_libra_command_with_env(&["config", "--worktree", "--get", "wt.only"], &repo, &envs);
    assert_cli_success(&main_get, "main get");
    assert_eq!(
        String::from_utf8_lossy(&main_get.stdout).trim(),
        "main-value"
    );
    let linked_get = run_libra_command_with_env(
        &["config", "--worktree", "--get", "wt.only"],
        &linked,
        &envs,
    );
    assert_cli_success(&linked_get, "linked get");
    assert_eq!(
        String::from_utf8_lossy(&linked_get.stdout).trim(),
        "linked-value"
    );
}
