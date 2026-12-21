//! `libra_commit` MCP write tool gates (plan-20261019 MC-08, AC-1..23).
//!
//! Runs against the real `libra` binary in isolated temporary repositories so
//! every test passes under both SQLite and `--features storage-redb` without
//! requiring `#[serial]`.

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
#[cfg(unix)]
use std::{
    path::PathBuf,
    time::{Duration, Instant},
};

#[cfg(unix)]
use libra::internal::ai::mcp_server::session::inspect_mcp_store;
use serde_json::{Value, json};
#[cfg(unix)]
use sha2::{Digest, Sha256};

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    fs::create_dir_all(&config_home).expect("isolated config dir");
    let mut command = Command::new(env!("CARGO_BIN_EXE_libra"));
    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_CONFIG_HOME", &config_home)
        .env(
            "LIBRA_CONFIG_GLOBAL_DB",
            home.join(".libra").join("config.db"),
        )
        .env(
            "LIBRA_CONFIG_SYSTEM_DB",
            home.join(".libra").join("system-config.db"),
        )
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("LIBRA_TEST", "1");
    command
}

fn run_libra(cwd: &Path, args: &[&str]) -> Output {
    let output = isolated_command(args, cwd).output().expect("run libra");
    assert!(
        output.status.success(),
        "libra {:?} failed: stdout={} stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_unborn_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init", "-b", "main"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write .libraignore");
    repo
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = init_unborn_repo();
    fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

#[cfg(unix)]
fn rev_parse(cwd: &Path, spec: &str) -> String {
    let out = run_libra(cwd, &["rev-parse", spec]);
    String::from_utf8(out.stdout)
        .expect("utf8 rev-parse")
        .trim()
        .to_string()
}

#[cfg(unix)]
fn commit_parents(cwd: &Path, oid: &str) -> Vec<String> {
    let out = run_libra(cwd, &["--json", "log", "-n", "1", oid]);
    let parsed: Value = serde_json::from_slice(&out.stdout).expect("parse log json");
    parsed["data"]["commits"][0]["parents"]
        .as_array()
        .expect("parents array")
        .iter()
        .map(|v| v.as_str().expect("parent str").to_string())
        .collect()
}

fn init_prefix() -> &'static str {
    concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    )
}

#[cfg(unix)]
fn write_mcp_args(actor: &str) -> Vec<String> {
    vec![
        "agent".to_string(),
        "mcp".to_string(),
        "--stdio".to_string(),
        "--allow-write".to_string(),
        "--actor".to_string(),
        actor.to_string(),
    ]
}

fn run_mcp_raw(cwd: &Path, args: &[&str], extra_env: &[(&str, &str)], body: &str) -> Output {
    let mut cmd = isolated_command(args, cwd);
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra agent mcp");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes());
    }
    child.wait_with_output().expect("wait for mcp")
}

fn frames(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .expect("utf8 stdout")
        .lines()
        .map(|line| serde_json::from_str(line).expect("jsonrpc frame"))
        .collect()
}

fn run_mcp_calls(
    cwd: &Path,
    args: &[&str],
    extra_env: &[(&str, &str)],
    calls: &[Value],
) -> Vec<Value> {
    let mut body = String::from(init_prefix());
    for call in calls {
        body.push_str(&call.to_string());
        body.push('\n');
    }
    let output = run_mcp_raw(cwd, args, extra_env, &body);
    assert!(
        output.status.success(),
        "mcp exited {:?}: stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    frames(&output)
}

#[cfg(unix)]
fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments
        }
    })
}

#[cfg(unix)]
fn status_snapshot(cwd: &Path) -> Value {
    let res = run_mcp_calls(
        cwd,
        &["agent", "mcp", "--stdio"],
        &[],
        &[tool_call(2, "libra_status", json!({}))],
    );
    let result = &res[1]["result"];
    assert_eq!(result["isError"], false, "libra_status failed: {result}");
    result["structuredContent"].clone()
}

#[cfg(unix)]
fn staged_diff_snapshot(cwd: &Path) -> Value {
    let res = run_mcp_calls(
        cwd,
        &["agent", "mcp", "--stdio"],
        &[],
        &[tool_call(2, "libra_diff", json!({"mode": "staged"}))],
    );
    let result = &res[1]["result"];
    assert_eq!(result["isError"], false, "libra_diff failed: {result}");
    result["structuredContent"].clone()
}

#[cfg(unix)]
fn install_marker_hook(repo: &Path, hook_name: &str, marker_rel: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let hooks_dir = repo.join(".libra").join("hooks");
    fs::create_dir_all(&hooks_dir).expect("create hooks dir");
    let hook_path = hooks_dir.join(hook_name);
    let script = format!("#!/bin/sh\necho ran > {marker_rel}\nexit 0\n");
    fs::write(&hook_path, script).expect("write custom hook");
    fs::set_permissions(&hook_path, fs::Permissions::from_mode(0o755)).expect("chmod +x hook");
    repo.join(marker_rel)
}

#[cfg(unix)]
fn wait_for_file(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !path.exists() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pause marker {}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

// AC-1
#[test]
fn commit_hidden_without_allow_write() {
    let repo = init_committed_repo();
    let res = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = res[1]["result"]["tools"].as_array().expect("tools array");
    assert!(
        !tools.iter().any(|t| t["name"] == "libra_commit"),
        "libra_commit must be hidden without --allow-write: {tools:?}"
    );
}

// AC-2
#[cfg(unix)]
#[test]
fn commit_annotations() {
    let repo = init_committed_repo();
    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = res[1]["result"]["tools"].as_array().expect("tools array");
    let tool = tools
        .iter()
        .find(|t| t["name"] == "libra_commit")
        .expect("libra_commit must be listed with --allow-write");
    assert_eq!(
        tool["annotations"],
        json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true
        })
    );
}

// AC-3
#[cfg(unix)]
#[test]
fn commit_parent_is_expected_head() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "v2\n").expect("write v2");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());
    let expected_head = snap["head"].as_str().expect("head").to_string();

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "mcp commit v2",
                "expected_head": expected_head,
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-commit-1"
            }),
        )],
    );
    let result = &res[1]["result"];
    assert_eq!(result["isError"], false, "commit failed: {result}");
    let new_oid = result["structuredContent"]["commit"]
        .as_str()
        .expect("commit oid");
    assert_eq!(rev_parse(repo.path(), "HEAD"), new_oid);
    assert_eq!(
        commit_parents(repo.path(), new_oid),
        vec![expected_head],
        "new HEAD parent must equal expected_head"
    );
}

// AC-4
#[cfg(unix)]
#[test]
fn commit_replay_returns_original() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "v2\n").expect("write v2");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());
    let commit_args = json!({
        "message": "idempotent commit",
        "expected_head": snap["head"],
        "expected_head_ref": snap["head_ref"],
        "expected_tree": snap["index_tree"],
        "operation_id": "op-replay-1"
    });

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[
            tool_call(2, "libra_commit", commit_args.clone()),
            tool_call(3, "libra_commit", commit_args),
        ],
    );
    assert_eq!(res[1]["result"]["isError"], false, "first call failed");
    assert_eq!(res[2]["result"]["isError"], false, "replay call failed");
    assert_eq!(
        res[1]["result"]["structuredContent"]["commit"],
        res[2]["result"]["structuredContent"]["commit"]
    );
}

// AC-5
#[cfg(unix)]
#[test]
fn commit_digest_conflict() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "v2\n").expect("write v2");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[
            tool_call(
                2,
                "libra_commit",
                json!({
                    "message": "first message",
                    "expected_head": snap["head"],
                    "expected_head_ref": snap["head_ref"],
                    "expected_tree": snap["index_tree"],
                    "operation_id": "op-conflict-1"
                }),
            ),
            tool_call(
                3,
                "libra_commit",
                json!({
                    "message": "different message",
                    "expected_head": snap["head"],
                    "expected_head_ref": snap["head_ref"],
                    "expected_tree": snap["index_tree"],
                    "operation_id": "op-conflict-1"
                }),
            ),
        ],
    );
    assert_eq!(res[1]["result"]["isError"], false);
    assert_eq!(res[2]["result"]["isError"], true);
    assert_eq!(
        res[2]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-033"
    );
}

// AC-6
#[cfg(unix)]
#[test]
fn commit_refuses_changed_index() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("a.txt"), "a\n").expect("write a");
    run_libra(repo.path(), &["add", "a.txt"]);
    let snap = status_snapshot(repo.path());

    // Another process stages an extra file after reading status.
    fs::write(repo.path().join("extra.txt"), "extra\n").expect("write extra");
    run_libra(repo.path(), &["add", "extra.txt"]);

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "stale index",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-stale-tree-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-038"
    );
}

// AC-7
#[cfg(unix)]
#[test]
fn commit_refuses_branch_switched_after_status() {
    let repo = init_committed_repo();
    let snap = status_snapshot(repo.path());
    assert_eq!(snap["head_ref"], "main");

    // Switch to a new branch at the same commit OID and tree.
    run_libra(repo.path(), &["switch", "-c", "other"]);

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "wrong branch",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "allow_empty": true,
                "operation_id": "op-branch-switch-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-038"
    );
}

// AC-8
#[cfg(unix)]
#[test]
fn commit_branch_switch_keeps_other_ref() {
    let repo = init_committed_repo();
    let snap = status_snapshot(repo.path());
    let base_oid = snap["head"].as_str().expect("head").to_string();

    run_libra(repo.path(), &["switch", "-c", "other"]);

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "wrong branch",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "allow_empty": true,
                "operation_id": "op-branch-switch-keep-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(rev_parse(repo.path(), "refs/heads/other"), base_oid);
}

// AC-9
#[cfg(unix)]
#[test]
fn commit_first_commit_on_unborn_branch() {
    let repo = init_unborn_repo();
    fs::write(repo.path().join("a.txt"), "hello unborn\n").expect("write a");
    run_libra(repo.path(), &["add", "a.txt"]);
    let snap = status_snapshot(repo.path());
    assert_eq!(snap["head"], Value::Null);
    assert_eq!(snap["head_ref"], "main");

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "root commit",
                "expected_head": Value::Null,
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-unborn-1"
            }),
        )],
    );
    let result = &res[1]["result"];
    assert_eq!(result["isError"], false, "unborn commit failed: {result}");
    let oid = result["structuredContent"]["commit"]
        .as_str()
        .expect("commit oid");
    assert_eq!(result["structuredContent"]["root_commit"], true);
    assert!(
        commit_parents(repo.path(), oid).is_empty(),
        "root commit must have no parents"
    );
}

#[cfg(unix)]
fn run_unborn_race(repo: &Path, op_id: &str) -> (Value, String) {
    fs::write(repo.join("a.txt"), "unborn race\n").expect("write a");
    run_libra(repo, &["add", "a.txt"]);
    let snap = status_snapshot(repo);
    assert_eq!(snap["head"], Value::Null);

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_commit",
            json!({
                "message": "mcp unborn root",
                "expected_head": Value::Null,
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": op_id
            }),
        )
    );
    let mut child = isolated_command(&args, repo)
        .env("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready)
        .env("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp for unborn race");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes()).expect("write stdin");
    }

    wait_for_file(&ready);
    run_libra(repo, &["commit", "-m", "first"]);
    let cli_first_oid = rev_parse(repo, "HEAD");
    fs::write(&go, b"go\n").expect("release pause");

    let output = child.wait_with_output().expect("wait mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = frames(&output);
    (parsed[1]["result"].clone(), cli_first_oid)
}

// AC-10
#[cfg(unix)]
#[test]
fn commit_unborn_race_is_fenced() {
    let repo = init_unborn_repo();
    let (result, _cli_first_oid) = run_unborn_race(repo.path(), "op-unborn-race-1");
    assert_eq!(result["isError"], true, "expected fence refusal: {result}");
    assert_eq!(result["structuredContent"]["stable_code"], "LBR-AGENT-038");
}

// AC-11
#[cfg(unix)]
#[test]
fn commit_unborn_race_keeps_other_ref() {
    let repo = init_unborn_repo();
    let (result, cli_first_oid) = run_unborn_race(repo.path(), "op-unborn-race-keep-1");
    assert_eq!(result["isError"], true, "expected fence refusal: {result}");
    assert_eq!(rev_parse(repo.path(), "refs/heads/main"), cli_first_oid);
}

// AC-12
#[cfg(unix)]
#[test]
fn commit_rejects_restaged_same_path_after_review() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("a.txt"), "reviewed content\n").expect("write v1");
    run_libra(repo.path(), &["add", "a.txt"]);
    let diff = staged_diff_snapshot(repo.path());
    assert_eq!(diff["review_complete"], true);

    // Replace same path's staged content after review.
    fs::write(repo.path().join("a.txt"), "unreviewed replacement\n").expect("write v2");
    run_libra(repo.path(), &["add", "a.txt"]);

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "reviewed commit",
                "expected_head": diff["head"],
                "expected_head_ref": diff["head_ref"],
                "expected_tree": diff["index_tree"],
                "operation_id": "op-restage-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-038"
    );
}

// AC-13
#[cfg(unix)]
#[test]
fn commit_race_with_cli_is_fenced() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "mcp change\n").expect("write change");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_commit",
            json!({
                "message": "mcp raced commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-cli-race-1"
            }),
        )
    );
    let mut child = isolated_command(&args, repo.path())
        .env("LIBRA_TEST_COMMIT_PAUSE_READY_FILE", &ready)
        .env("LIBRA_TEST_COMMIT_PAUSE_GO_FILE", &go)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp for cli race");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes()).expect("write stdin");
    }

    wait_for_file(&ready);
    run_libra(repo.path(), &["commit", "--allow-empty", "-m", "race"]);
    fs::write(&go, b"go\n").expect("release pause");

    let output = child.wait_with_output().expect("wait mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = frames(&output);
    assert_eq!(parsed[1]["result"]["isError"], true);
    assert_eq!(
        parsed[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-038"
    );
}

// AC-14
#[cfg(unix)]
#[tokio::test]
async fn commit_records_operator_approval() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "approved\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("alice");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "approved commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-approval-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], false, "commit failed: {res:?}");

    let store = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    let op = store
        .operations
        .iter()
        .find(|o| o.method == "commit.create")
        .expect("commit.create operation row");
    let intent = store
        .intents
        .iter()
        .find(|i| i.operation_id == op.operation_id)
        .expect("commit intent row");
    let intent_json: Value =
        serde_json::from_str(&intent.request_json).expect("parse intent request_json");
    let bridge_params = &intent_json["bridge_params"];
    assert_eq!(
        bridge_params["approval"],
        json!({
            "decision": "approved",
            "approver": "operator:--allow-write:alice"
        })
    );
    assert_eq!(bridge_params["session_id"], "mcp~alice");
    let expected_digest = sha256_hex(
        serde_json::to_string(bridge_params)
            .expect("serialize")
            .as_bytes(),
    );
    assert_eq!(op.params_digest, expected_digest);
}

// AC-15
#[cfg(unix)]
#[test]
fn commit_crash_after_effect_replay_quarantined() {
    let repo = init_committed_repo();
    fs::write(repo.path().join("tracked.txt"), "crash after effect\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());
    let base_head = snap["head"].as_str().expect("head").to_string();

    let commit_args = json!({
        "message": "crash commit",
        "expected_head": snap["head"],
        "expected_head_ref": snap["head_ref"],
        "expected_tree": snap["index_tree"],
        "operation_id": "op-crash-1"
    });
    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(2, "libra_commit", commit_args.clone())
    );
    let crashed = run_mcp_raw(
        repo.path(),
        &args,
        &[("LIBRA_MCP_TEST_CRASH_POINT", "after_commit_effect")],
        &body,
    );
    assert_eq!(
        crashed.status.code(),
        Some(99),
        "expected crash failpoint exit 99, got {:?}",
        crashed.status.code()
    );
    // Commit effect landed on HEAD before crash.
    assert_ne!(rev_parse(repo.path(), "HEAD"), base_head);

    // Restart and replay the same operation_id -> quarantined -> LBR-AGENT-035.
    let replayed = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(2, "libra_commit", commit_args)],
    );
    assert_eq!(replayed[1]["result"]["isError"], true);
    assert_eq!(
        replayed[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
}

// AC-16
#[cfg(unix)]
#[test]
fn commit_refused_when_pre_commit_hook_present() {
    let repo = init_committed_repo();
    let _marker = install_marker_hook(repo.path(), "pre-commit", "pre-commit-ran.flag");
    fs::write(repo.path().join("tracked.txt"), "hook test\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "blocked by pre-commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-hook-pre-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(
        res[1]["result"]["structuredContent"]["reason"],
        "hooks_present"
    );
}

// AC-17
#[cfg(unix)]
#[test]
fn commit_refused_hook_not_executed() {
    let repo = init_committed_repo();
    let marker = install_marker_hook(repo.path(), "pre-commit", "pre-commit-ran.flag");
    fs::write(repo.path().join("tracked.txt"), "hook test\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "blocked by pre-commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-hook-noexec-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert!(
        !marker.exists(),
        "pre-commit hook must not execute when MCP refuses commit"
    );
}

// AC-18
#[cfg(unix)]
#[test]
fn commit_refused_hook_head_unchanged() {
    let repo = init_committed_repo();
    let _marker = install_marker_hook(repo.path(), "pre-commit", "pre-commit-ran.flag");
    fs::write(repo.path().join("tracked.txt"), "hook test\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());
    let before_head = snap["head"].as_str().expect("head").to_string();

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "blocked by pre-commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-hook-head-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(rev_parse(repo.path(), "HEAD"), before_head);
}

// AC-19
#[cfg(unix)]
#[test]
fn commit_refused_when_post_commit_hook_present() {
    let repo = init_committed_repo();
    let marker = install_marker_hook(repo.path(), "post-commit", "post-commit-ran.flag");
    fs::write(repo.path().join("tracked.txt"), "hook test\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "blocked by post-commit",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-hook-post-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(
        res[1]["result"]["structuredContent"]["reason"],
        "hooks_present"
    );
    assert!(!marker.exists());
}

// AC-20
#[cfg(unix)]
#[test]
fn commit_refused_when_commit_msg_hook_present() {
    let repo = init_committed_repo();
    let marker = install_marker_hook(repo.path(), "commit-msg", "commit-msg-ran.flag");
    fs::write(repo.path().join("tracked.txt"), "hook test\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "blocked by commit-msg",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-hook-msg-1"
            }),
        )],
    );
    assert_eq!(res[1]["result"]["isError"], true);
    assert_eq!(
        res[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(
        res[1]["result"]["structuredContent"]["reason"],
        "hooks_present"
    );
    assert!(!marker.exists());
}

// AC-21
#[cfg(unix)]
#[test]
fn commit_allowed_with_shipped_noop_pre_commit() {
    let repo = init_committed_repo();
    // `libra init` ships the default no-op pre-commit hook (`pre-commit.sh`).
    assert!(
        repo.path().join(".libra/hooks/pre-commit.sh").exists(),
        "expected shipped no-op pre-commit.sh hook from libra init"
    );
    fs::write(repo.path().join("tracked.txt"), "noop hook ok\n").expect("write");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let snap = status_snapshot(repo.path());
    let expected_head = snap["head"].as_str().expect("head").to_string();

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let res = run_mcp_calls(
        repo.path(),
        &args,
        &[],
        &[tool_call(
            2,
            "libra_commit",
            json!({
                "message": "allowed with noop pre-commit",
                "expected_head": expected_head,
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": "op-noop-hook-1"
            }),
        )],
    );
    let result = &res[1]["result"];
    assert_eq!(result["isError"], false, "commit failed: {result}");
    let new_oid = result["structuredContent"]["commit"]
        .as_str()
        .expect("commit oid");
    assert_eq!(commit_parents(repo.path(), new_oid), vec![expected_head]);
    assert_eq!(result["structuredContent"]["post_commit_skipped"], false);
}

#[cfg(unix)]
fn run_late_post_commit_race(repo: &Path, op_id: &str) -> (Value, PathBuf) {
    fs::write(repo.join("tracked.txt"), "late post-commit\n").expect("write");
    run_libra(repo, &["add", "tracked.txt"]);
    let snap = status_snapshot(repo);

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");

    let args_owned = write_mcp_args("tester");
    let args: Vec<&str> = args_owned.iter().map(String::as_str).collect();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_commit",
            json!({
                "message": "commit with late post-commit hook",
                "expected_head": snap["head"],
                "expected_head_ref": snap["head_ref"],
                "expected_tree": snap["index_tree"],
                "operation_id": op_id
            }),
        )
    );
    let mut child = isolated_command(&args, repo)
        .env(
            "LIBRA_MCP_TEST_COMMIT_AFTER_HOOK_PRECHECK_READY_FILE",
            &ready,
        )
        .env("LIBRA_MCP_TEST_COMMIT_AFTER_HOOK_PRECHECK_GO_FILE", &go)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp for late post-commit race");
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes()).expect("write stdin");
    }

    wait_for_file(&ready);
    let marker = install_marker_hook(repo, "post-commit", "late-post-commit-ran.flag");
    fs::write(&go, b"go\n").expect("release pause");

    let output = child.wait_with_output().expect("wait mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed = frames(&output);
    (parsed[1]["result"].clone(), marker)
}

// AC-22
#[cfg(unix)]
#[test]
fn late_post_commit_reported_skipped() {
    let repo = init_committed_repo();
    let (result, _marker) = run_late_post_commit_race(repo.path(), "op-late-post-1");
    assert_eq!(result["isError"], false, "commit failed: {result}");
    assert_eq!(result["structuredContent"]["post_commit_skipped"], true);
}

// AC-23
#[cfg(unix)]
#[test]
fn late_post_commit_not_executed() {
    let repo = init_committed_repo();
    let (result, marker) = run_late_post_commit_race(repo.path(), "op-late-post-2");
    assert_eq!(result["isError"], false, "commit failed: {result}");
    assert!(
        !marker.exists(),
        "late post-commit hook must not execute under HookPolicy::Refuse"
    );
}
