//! Transactional, replayable workspace lease MCP write tool gates:
//! - `libra_workspace_claim` (MC-11, AC-1..15)
//! - `libra_workspace_renew` (MC-38, AC-1..15)
//! - `libra_workspace_release` (MC-41, AC-1..13)
//!
//! Runs against the real `libra` binary in isolated temporary repositories so
//! every test passes under both SQLite and `--features storage-redb` without
//! `#[serial]`.

#![cfg(unix)]

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use libra::internal::ai::mcp_server::session::inspect_mcp_store;
use serde_json::{Value, json};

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

fn init_committed_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init", "-b", "main"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write .libraignore");
    fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

fn add_linked_worktree(main_repo: &Path, branch: &str) -> (tempfile::TempDir, PathBuf) {
    let holder = tempfile::tempdir().expect("worktree holder");
    let wt_path = holder.path().join("linked-wt");
    let wt_str = wt_path.to_str().expect("utf8 wt path");
    run_libra(main_repo, &["worktree", "add", branch, "--path", wt_str]);
    (holder, wt_path)
}

fn init_prefix() -> &'static str {
    concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    )
}

fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": name,
            "arguments": arguments,
        }
    })
}

fn run_write_mcp_raw(
    cwd: &Path,
    actor: &str,
    extra_env: &[(&str, &str)],
    calls: &[Value],
) -> Output {
    let mut body = String::from(init_prefix());
    for call in calls {
        body.push_str(&call.to_string());
        body.push('\n');
    }
    let mut cmd = isolated_command(
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", actor],
        cwd,
    );
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn write mcp");
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(body.as_bytes());
    }
    child.wait_with_output().expect("wait write mcp")
}

fn frames(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .expect("utf8 stdout")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("jsonrpc frame"))
        .collect()
}

fn run_write_mcp_calls(
    cwd: &Path,
    actor: &str,
    extra_env: &[(&str, &str)],
    calls: &[Value],
) -> Vec<Value> {
    let output = run_write_mcp_raw(cwd, actor, extra_env, calls);
    assert!(
        output.status.success(),
        "write mcp exited {:?}: stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    frames(&output)
}

fn call_write_tool(cwd: &Path, actor: &str, extra_env: &[(&str, &str)], call: Value) -> Value {
    let responses = run_write_mcp_calls(cwd, actor, extra_env, &[call]);
    responses[1]["result"].clone()
}

fn cli_workspace_list(cwd: &Path, extra_args: &[&str]) -> Value {
    let mut args = vec!["--json", "agent", "workspace", "list"];
    args.extend_from_slice(extra_args);
    let out = run_libra(cwd, &args);
    serde_json::from_slice(&out.stdout).expect("parse workspace list json")
}

fn cli_workspace_show(cwd: &Path, workspace_id: &str) -> Value {
    let out = run_libra(cwd, &["--json", "agent", "workspace", "show", workspace_id]);
    serde_json::from_slice(&out.stdout).expect("parse workspace show json")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

// ===========================================================================
// MC-11: libra_workspace_claim (AC-1..15)
// ===========================================================================

#[test]
fn claim_path_is_current_worktree() {
    let repo = init_committed_repo();
    let res = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", json!({"operation_id": "op-c1"})),
    );
    assert_eq!(res["isError"], false, "{res}");
    let ws_id = res["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");
    let shown = cli_workspace_show(repo.path(), ws_id);
    let expected_path = fs::canonicalize(repo.path())
        .expect("canonical repo")
        .to_string_lossy()
        .into_owned();
    assert_eq!(shown["data"]["workspace"]["path"], expected_path);
}

#[test]
fn claim_owner_is_mcp_actor() {
    let repo = init_committed_repo();
    let res = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", json!({"operation_id": "op-c2"})),
    );
    assert_eq!(res["isError"], false, "{res}");
    let ws_id = res["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");
    let shown = cli_workspace_show(repo.path(), ws_id);
    assert_eq!(shown["data"]["workspace"]["lease_owner"], "mcp:mcp~alice");
}

#[test]
fn claim_held_by_other_owner_is_022() {
    let repo = init_committed_repo();
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c3a"}),
        ),
    );
    assert_eq!(first["isError"], false, "{first}");

    let second = call_write_tool(
        repo.path(),
        "bob",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c3b"}),
        ),
    );
    assert_eq!(second["isError"], true, "{second}");
    assert_eq!(second["structuredContent"]["stable_code"], "LBR-AGENT-022");
}

#[test]
fn claim_replay_returns_same_workspace_id() {
    let repo = init_committed_repo();
    let args = json!({"operation_id": "op-c4", "lease_ttl_ms": 600_000});
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");
    let second = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(second["isError"], false, "{second}");
    assert_eq!(
        second["structuredContent"]["workspace_id"],
        first["structuredContent"]["workspace_id"]
    );
}

#[test]
fn claim_replay_returns_same_fence() {
    let repo = init_committed_repo();
    let args = json!({"operation_id": "op-c5"});
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");
    let second = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(second["isError"], false, "{second}");
    assert_eq!(
        second["structuredContent"]["lease_fence"],
        first["structuredContent"]["lease_fence"]
    );
}

#[test]
fn claim_replay_keeps_single_lease() {
    let repo = init_committed_repo();
    let args = json!({"operation_id": "op-c6"});
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");
    let second = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(second["isError"], false, "{second}");

    let listed = cli_workspace_list(repo.path(), &["--state", "active"]);
    assert_eq!(
        listed["data"]["workspaces"]
            .as_array()
            .expect("workspaces")
            .len(),
        1
    );
}

#[test]
fn claim_crash_before_commit_leaves_no_lease() {
    let repo = init_committed_repo();
    let out = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c7"}),
        )],
    );
    assert!(!out.status.success(), "crash failpoint must terminate");

    // Restart server cleanly and check registry has zero leases.
    let listed = cli_workspace_list(repo.path(), &[]);
    assert_eq!(
        listed["data"]["workspaces"]
            .as_array()
            .expect("workspaces")
            .len(),
        0
    );
}

#[tokio::test]
async fn claim_crash_rolls_back_intent_and_operation() {
    let repo = init_committed_repo();
    let out = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c8"}),
        )],
    );
    assert!(!out.status.success(), "crash failpoint must terminate");

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    assert!(
        !snap.intents.iter().any(|r| r.operation_id == "alice~op-c8"),
        "intent must be rolled back: {:?}",
        snap.intents
    );
    assert!(
        !snap
            .operations
            .iter()
            .any(|r| r.operation_id == "alice~op-c8"),
        "operation must be rolled back: {:?}",
        snap.operations
    );
}

#[tokio::test]
async fn claim_crash_rolls_back_lease_metadata() {
    let repo = init_committed_repo();
    let out = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c9"}),
        )],
    );
    assert!(!out.status.success(), "crash failpoint must terminate");

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    assert!(
        !snap
            .leases
            .iter()
            .any(|r| r.claim_operation_id == "alice~op-c9"),
        "agent_mcp_lease must be rolled back: {:?}",
        snap.leases
    );
}

#[test]
fn claim_retry_after_crash_succeeds() {
    let repo = init_committed_repo();
    let args = json!({"operation_id": "op-c10"});
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(2, "libra_workspace_claim", args.clone())],
    );
    assert!(!crashed.status.success());

    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    let ws_id = retry["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");
    let shown = cli_workspace_show(repo.path(), ws_id);
    assert_eq!(shown["data"]["workspace"]["state"], "active");
    assert_eq!(shown["data"]["workspace"]["lease_owner"], "mcp:mcp~alice");
}

#[tokio::test]
async fn claim_retry_leaves_single_lease_metadata() {
    let repo = init_committed_repo();
    let args = json!({"operation_id": "op-c11"});
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(2, "libra_workspace_claim", args.clone())],
    );
    assert!(!crashed.status.success());

    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    let ws_id = retry["structuredContent"]["workspace_id"]
        .as_str()
        .expect("workspace_id");

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    let matching: Vec<_> = snap
        .leases
        .iter()
        .filter(|r| r.claim_operation_id == "alice~op-c11")
        .collect();
    assert_eq!(matching.len(), 1, "{matching:?}");
    assert_eq!(matching[0].workspace_id, ws_id);
}

#[test]
fn claim_crash_keeps_preexisting_lease() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-preexist");

    let lease_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c12-b"}),
        ),
    );
    assert_eq!(lease_b["isError"], false, "{lease_b}");
    let ws_b_id = lease_b["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_b_id");
    let before = cli_workspace_show(repo.path(), ws_b_id);

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_claim_commit")],
        &[tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c12-main"}),
        )],
    );
    assert!(!crashed.status.success());

    let after = cli_workspace_show(repo.path(), ws_b_id);
    assert_eq!(after["data"]["workspace"], before["data"]["workspace"]);
}

#[test]
fn claim_replay_in_other_worktree_is_032() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-cross-claim");
    let args = json!({"operation_id": "op-c13"});

    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");

    let replay_in_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(replay_in_b["isError"], true, "{replay_in_b}");
    assert_eq!(
        replay_in_b["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[test]
fn claim_release_cycles_hit_group_quota() {
    let repo = init_committed_repo();
    let quota_env = [("LIBRA_MCP_TEST_MAX_GROUPS", "3")];
    for cycle in 1..=3 {
        let claim = call_write_tool(
            repo.path(),
            "alice",
            &quota_env,
            tool_call(
                2,
                "libra_workspace_claim",
                json!({"operation_id": format!("op-c14-claim-{cycle}")}),
            ),
        );
        assert_eq!(claim["isError"], false, "cycle {cycle} claim: {claim}");
        let ws_id = claim["structuredContent"]["workspace_id"]
            .as_str()
            .expect("ws_id");
        let fence = claim["structuredContent"]["lease_fence"]
            .as_i64()
            .expect("fence");
        let rel = call_write_tool(
            repo.path(),
            "alice",
            &quota_env,
            tool_call(
                2,
                "libra_workspace_release",
                json!({
                    "operation_id": format!("op-c14-rel-{cycle}"),
                    "workspace_id": ws_id,
                    "lease_fence": fence,
                }),
            ),
        );
        assert_eq!(rel["isError"], false, "cycle {cycle} release: {rel}");
    }

    let fourth = call_write_tool(
        repo.path(),
        "alice",
        &quota_env,
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c14-claim-4"}),
        ),
    );
    assert_eq!(fourth["isError"], true, "{fourth}");
    assert_eq!(fourth["structuredContent"]["stable_code"], "LBR-AGENT-035");
    assert_eq!(fourth["structuredContent"]["reason"], "write_quota");
}

#[test]
fn claim_release_cycles_registry_rows_bounded() {
    let repo = init_committed_repo();
    let quota_env = [("LIBRA_MCP_TEST_MAX_GROUPS", "3")];
    for cycle in 1..=3 {
        let claim = call_write_tool(
            repo.path(),
            "alice",
            &quota_env,
            tool_call(
                2,
                "libra_workspace_claim",
                json!({"operation_id": format!("op-c15-claim-{cycle}")}),
            ),
        );
        assert_eq!(claim["isError"], false, "{claim}");
        let ws_id = claim["structuredContent"]["workspace_id"]
            .as_str()
            .expect("ws_id");
        let fence = claim["structuredContent"]["lease_fence"]
            .as_i64()
            .expect("fence");
        let rel = call_write_tool(
            repo.path(),
            "alice",
            &quota_env,
            tool_call(
                2,
                "libra_workspace_release",
                json!({
                    "operation_id": format!("op-c15-rel-{cycle}"),
                    "workspace_id": ws_id,
                    "lease_fence": fence,
                }),
            ),
        );
        assert_eq!(rel["isError"], false, "{rel}");
    }
    let fourth = call_write_tool(
        repo.path(),
        "alice",
        &quota_env,
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-c15-claim-4"}),
        ),
    );
    assert_eq!(fourth["isError"], true);

    let listed = cli_workspace_list(repo.path(), &[]);
    assert_eq!(
        listed["data"]["workspaces"]
            .as_array()
            .expect("workspaces")
            .len(),
        3
    );
}

// ===========================================================================
// MC-38: libra_workspace_renew (AC-1..15)
// ===========================================================================

#[test]
fn renew_extends_expiry() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r1c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp");

    thread::sleep(Duration::from_millis(25));
    let renew = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r1r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");
    let exp_after = renew["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(exp_after > exp_before, "{exp_after} <= {exp_before}");
}

#[test]
fn renew_other_worktree_is_032() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-r2");
    let claim_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r2c"}),
        ),
    );
    assert_eq!(claim_b["isError"], false, "{claim_b}");
    let ws_b = claim_b["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_b");
    let fence_b = claim_b["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew_from_a = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r2r",
                "workspace_id": ws_b,
                "lease_fence": fence_b,
            }),
        ),
    );
    assert_eq!(renew_from_a["isError"], true, "{renew_from_a}");
    assert_eq!(
        renew_from_a["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[test]
fn renew_other_actor_is_032() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r3c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew_bob = call_write_tool(
        repo.path(),
        "bob",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r3r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew_bob["isError"], true, "{renew_bob}");
    assert_eq!(
        renew_bob["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[test]
fn renew_replay_returns_original_expiry() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r4c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    thread::sleep(Duration::from_millis(20));
    let renew_args = json!({
        "operation_id": "op-r4r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");

    thread::sleep(Duration::from_millis(25));
    let replay = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(
        replay["structuredContent"]["lease_expires_at"],
        first["structuredContent"]["lease_expires_at"]
    );
}

#[test]
fn renew_in_main_worktree() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r5c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");

    thread::sleep(Duration::from_millis(20));
    let renew = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r5r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");
    let exp_after = renew["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(exp_after > exp_before);
}

#[test]
fn renew_default_uses_claim_ttl() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r6c", "lease_ttl_ms": 3_600_000}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    thread::sleep(Duration::from_secs(2));
    let renew_start = now_ms();
    let renew = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r6r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");
    let exp_after = renew["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(
        exp_after >= renew_start + 3_600_000,
        "expected {exp_after} >= {} (claim TTL 3600000)",
        renew_start + 3_600_000
    );
}

#[test]
fn renew_explicit_shorter_ttl_never_shortens() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r7c", "lease_ttl_ms": 3_600_000}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");

    let renew = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r7r",
                "workspace_id": ws_id,
                "lease_fence": fence,
                "lease_ttl_ms": 1000,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");
    let exp_after = renew["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(
        exp_after >= exp_before,
        "shorter explicit TTL must never shorten expiry: {exp_after} < {exp_before}"
    );
}

#[test]
fn renew_crash_before_commit_keeps_expiry() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r8c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");

    thread::sleep(Duration::from_millis(20));
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_renew_commit")],
        &[tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r8r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        )],
    );
    assert!(!crashed.status.success());

    let shown = cli_workspace_show(repo.path(), ws_id);
    assert_eq!(shown["data"]["workspace"]["lease_expires_at"], exp_before);
}

#[tokio::test]
async fn renew_crash_rolls_back_intent_and_operation() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r9c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_renew_commit")],
        &[tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r9r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        )],
    );
    assert!(!crashed.status.success());

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    assert!(
        !snap
            .intents
            .iter()
            .any(|r| r.operation_id == "alice~op-r9r"),
        "renew intent must be rolled back"
    );
    assert!(
        !snap
            .operations
            .iter()
            .any(|r| r.operation_id == "alice~op-r9r"),
        "renew operation must be rolled back"
    );
}

#[test]
fn renew_retry_after_crash_succeeds() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r10c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");

    thread::sleep(Duration::from_millis(20));
    let renew_args = json!({
        "operation_id": "op-r10r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_renew_commit")],
        &[tool_call(2, "libra_workspace_renew", renew_args.clone())],
    );
    assert!(!crashed.status.success());

    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    let exp_after = retry["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(exp_after > exp_before);
}

#[test]
fn renew_replay_in_other_worktree_is_032() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-r11");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r11c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew_args = json!({
        "operation_id": "op-r11r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");

    let replay_in_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args),
    );
    assert_eq!(replay_in_b["isError"], true, "{replay_in_b}");
    assert_eq!(
        replay_in_b["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[tokio::test]
async fn renew_allowed_at_quota() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r12c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    let usage = snap.usage.expect("usage present");
    let bytes_str = usage.payload_bytes.to_string();
    let full_quota = [
        ("LIBRA_MCP_TEST_MAX_GROUPS", "1"),
        ("LIBRA_MCP_TEST_MAX_PAYLOAD_BYTES", bytes_str.as_str()),
    ];

    let renew = call_write_tool(
        repo.path(),
        "alice",
        &full_quota,
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r12r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");
}

#[test]
fn seventeenth_renew_is_renew_limit() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r13c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id")
        .to_string();
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let mut calls = Vec::new();
    for i in 1..=17 {
        calls.push(tool_call(
            i + 1,
            "libra_workspace_renew",
            json!({
                "operation_id": format!("op-r13-ren-{i:02}"),
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ));
    }
    let responses = run_write_mcp_calls(repo.path(), "alice", &[], &calls);
    for (i, resp) in responses.iter().enumerate().take(17).skip(1) {
        assert_eq!(
            resp["result"]["isError"], false,
            "renew {i} must succeed: {resp}"
        );
    }
    let seventeenth = &responses[17]["result"];
    assert_eq!(seventeenth["isError"], true, "{seventeenth}");
    assert_eq!(
        seventeenth["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
    assert_eq!(seventeenth["structuredContent"]["reason"], "renew_limit");
}

#[tokio::test]
async fn repeated_denied_renews_add_no_rows() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-r14c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id")
        .to_string();
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let mut initial_renews = Vec::new();
    for i in 1..=16 {
        initial_renews.push(tool_call(
            i + 1,
            "libra_workspace_renew",
            json!({
                "operation_id": format!("op-r14-ren-{i:02}"),
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ));
    }
    let ok_res = run_write_mcp_calls(repo.path(), "alice", &[], &initial_renews);
    for resp in ok_res.iter().take(17).skip(1) {
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    let before = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect before");
    let bytes_str = before
        .usage
        .as_ref()
        .expect("usage")
        .payload_bytes
        .to_string();
    let full_quota = [
        ("LIBRA_MCP_TEST_MAX_GROUPS", "1"),
        ("LIBRA_MCP_TEST_MAX_PAYLOAD_BYTES", bytes_str.as_str()),
    ];

    // Send 20 denied 17th-renew calls across 2 batches (staying under rate burst 20).
    for batch in 0..2 {
        let mut denied_calls = Vec::new();
        for j in 0..10 {
            let idx = batch * 10 + j + 1;
            denied_calls.push(tool_call(
                j as i64 + 2,
                "libra_workspace_renew",
                json!({
                    "operation_id": format!("op-r14-denied-{idx:02}"),
                    "workspace_id": ws_id,
                    "lease_fence": fence,
                }),
            ));
        }
        let responses = run_write_mcp_calls(repo.path(), "alice", &full_quota, &denied_calls);
        for resp in &responses[1..] {
            assert_eq!(resp["result"]["isError"], true, "{resp}");
            assert_eq!(
                resp["result"]["structuredContent"]["stable_code"],
                "LBR-AGENT-035"
            );
            assert_eq!(resp["result"]["structuredContent"]["reason"], "renew_limit");
        }
    }

    let after = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect after");
    assert_eq!(after.sessions.len(), before.sessions.len());
    assert_eq!(after.operations.len(), before.operations.len());
    assert_eq!(after.intents.len(), before.intents.len());
    assert_eq!(after.leases.len(), before.leases.len());
    assert_eq!(after.usage, before.usage);
}

#[tokio::test]
async fn renew_oversized_request_is_027() {
    let repo = init_committed_repo();
    let huge_ws_id = "w".repeat(1200);
    let res = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-r15-big",
                "workspace_id": huge_ws_id,
                "lease_fence": 1,
            }),
        ),
    );
    assert_eq!(res["isError"], true, "{res}");
    assert_eq!(res["structuredContent"]["stable_code"], "LBR-AGENT-027");

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    assert!(
        snap.intents.is_empty(),
        "oversized renew must write no intent"
    );
    assert!(
        snap.operations.is_empty(),
        "oversized renew must write no operation"
    );
}

// ===========================================================================
// MC-41: libra_workspace_release (AC-1..13)
// ===========================================================================

#[test]
fn release_other_worktree_is_032() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-rel1");
    let claim_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel1c"}),
        ),
    );
    let ws_b = claim_b["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_b");
    let fence_b = claim_b["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let rel_from_a = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel1r",
                "workspace_id": ws_b,
                "lease_fence": fence_b,
            }),
        ),
    );
    assert_eq!(rel_from_a["isError"], true, "{rel_from_a}");
    assert_eq!(
        rel_from_a["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[test]
fn release_other_actor_is_032() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel2c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let rel_bob = call_write_tool(
        repo.path(),
        "bob",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel2r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(rel_bob["isError"], true, "{rel_bob}");
    assert_eq!(rel_bob["structuredContent"]["stable_code"], "LBR-AGENT-032");
}

#[test]
fn release_replay_returns_original_result() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel3c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let rel_args = json!({
        "operation_id": "op-rel3r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });

    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");
    assert_eq!(first["structuredContent"]["released"], true);

    let replay = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(replay["structuredContent"], first["structuredContent"]);
}

#[test]
fn release_crash_before_commit_keeps_lease() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel4c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_release_commit")],
        &[tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel4r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        )],
    );
    assert!(!crashed.status.success());

    let shown = cli_workspace_show(repo.path(), ws_id);
    assert_eq!(shown["data"]["workspace"]["state"], "active");
}

#[tokio::test]
async fn release_crash_rolls_back_intent_and_operation() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel5c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_release_commit")],
        &[tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel5r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        )],
    );
    assert!(!crashed.status.success());

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect mcp store");
    assert!(
        !snap
            .intents
            .iter()
            .any(|r| r.operation_id == "alice~op-rel5r"),
        "release intent must be rolled back"
    );
    assert!(
        !snap
            .operations
            .iter()
            .any(|r| r.operation_id == "alice~op-rel5r"),
        "release operation must be rolled back"
    );
}

#[test]
fn release_retry_after_crash_succeeds() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel6c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let rel_args = json!({
        "operation_id": "op-rel6r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_lease_release_commit")],
        &[tool_call(2, "libra_workspace_release", rel_args.clone())],
    );
    assert!(!crashed.status.success());

    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    assert_eq!(retry["structuredContent"]["released"], true);

    let shown = cli_workspace_show(repo.path(), ws_id);
    assert_eq!(shown["data"]["workspace"]["state"], "released");
}

#[test]
fn release_replay_in_other_worktree_is_032() {
    let repo = init_committed_repo();
    let (_holder_b, wt_b) = add_linked_worktree(repo.path(), "wt-rel7");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel7c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let rel_args = json!({
        "operation_id": "op-rel7r",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });

    let first = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args.clone()),
    );
    assert_eq!(first["isError"], false, "{first}");

    let replay_in_b = call_write_tool(
        &wt_b,
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args),
    );
    assert_eq!(replay_in_b["isError"], true, "{replay_in_b}");
    assert_eq!(
        replay_in_b["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[tokio::test]
async fn release_allowed_at_quota() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel8c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id")
        .to_string();
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    // Exhaust all 16 renews too, proving renew_limit never blocks release.
    let mut renews = Vec::new();
    for i in 1..=16 {
        renews.push(tool_call(
            i + 1,
            "libra_workspace_renew",
            json!({
                "operation_id": format!("op-rel8-ren-{i:02}"),
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ));
    }
    let renew_res = run_write_mcp_calls(repo.path(), "alice", &[], &renews);
    for resp in &renew_res[1..] {
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    let snap = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect");
    let bytes_str = snap.usage.expect("usage").payload_bytes.to_string();
    let full_quota = [
        ("LIBRA_MCP_TEST_MAX_GROUPS", "1"),
        ("LIBRA_MCP_TEST_MAX_PAYLOAD_BYTES", bytes_str.as_str()),
    ];

    let rel = call_write_tool(
        repo.path(),
        "alice",
        &full_quota,
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel8r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(rel["isError"], false, "{rel}");
    assert_eq!(rel["structuredContent"]["released"], true);
}

#[tokio::test]
async fn repeated_denied_releases_add_no_rows() {
    let repo = init_committed_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-rel9c"}),
        ),
    );
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id")
        .to_string();
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let first_rel = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-rel9-first",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(first_rel["isError"], false, "{first_rel}");

    let before = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect before");

    for batch in 0..2 {
        let mut denied_calls = Vec::new();
        for j in 0..10 {
            let idx = batch * 10 + j + 1;
            denied_calls.push(tool_call(
                j as i64 + 2,
                "libra_workspace_release",
                json!({
                    "operation_id": format!("op-rel9-denied-{idx:02}"),
                    "workspace_id": ws_id,
                    "lease_fence": fence,
                }),
            ));
        }
        let responses = run_write_mcp_calls(repo.path(), "alice", &[], &denied_calls);
        for resp in &responses[1..] {
            assert_eq!(resp["result"]["isError"], true, "{resp}");
            assert_eq!(
                resp["result"]["structuredContent"]["stable_code"],
                "LBR-AGENT-023"
            );
        }
    }

    let after = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect after");
    assert_eq!(after.sessions.len(), before.sessions.len());
    assert_eq!(after.operations.len(), before.operations.len());
    assert_eq!(after.intents.len(), before.intents.len());
    assert_eq!(after.leases.len(), before.leases.len());
    assert_eq!(after.usage, before.usage);
}

#[tokio::test]
async fn max_size_settlement_fits_reservation() {
    let repo = init_committed_repo();
    let max_actor = "a".repeat(64);
    let claim_op = format!("claim-{}", "x".repeat(122)); // 128 bytes
    let claim = call_write_tool(
        repo.path(),
        &max_actor,
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": claim_op, "lease_ttl_ms": 3_600_000}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id")
        .to_string();
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let snap_after_claim = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect after claim");
    let usage_after_claim = snap_after_claim.usage.expect("usage after claim");

    // 16 max-length-operation_id renews + 1 max-length-operation_id release.
    let mut calls = Vec::new();
    for i in 1..=16 {
        let op = format!("ren-{i:02}-{}", "y".repeat(121)); // 128 bytes
        calls.push(tool_call(
            i + 1,
            "libra_workspace_renew",
            json!({
                "operation_id": op,
                "workspace_id": ws_id,
                "lease_fence": fence,
                "lease_ttl_ms": 3_600_000,
            }),
        ));
    }
    let rel_op = format!("rel-00-{}", "z".repeat(121)); // 128 bytes
    calls.push(tool_call(
        18,
        "libra_workspace_release",
        json!({
            "operation_id": rel_op,
            "workspace_id": ws_id,
            "lease_fence": fence,
        }),
    ));
    let responses = run_write_mcp_calls(repo.path(), &max_actor, &[], &calls);
    for resp in &responses[1..] {
        assert_eq!(resp["result"]["isError"], false, "{resp}");
    }

    let snap_after_settlement = inspect_mcp_store(&repo.path().join(".libra"))
        .await
        .expect("inspect after settlement");
    let usage_after_settlement = snap_after_settlement.usage.expect("usage after settlement");
    assert_eq!(
        usage_after_settlement.payload_bytes, usage_after_claim.payload_bytes,
        "settlement must fit inside claim's reservation without increasing payload_bytes"
    );
    assert_eq!(usage_after_settlement.groups, usage_after_claim.groups);
}

#[test]
fn long_worktree_path_settles() {
    let repo = init_committed_repo();
    let holder = tempfile::tempdir().expect("long path holder");
    let mut deep = holder.path().to_path_buf();
    // Build a nested path whose canonical root is ~3000 bytes (within Linux PATH_MAX 4096).
    let seg = "d".repeat(190);
    while deep.to_string_lossy().len() < 2850 {
        deep.push(&seg);
    }
    fs::create_dir_all(&deep).expect("create nested parent dirs");
    let wt_path = deep.join("linked-long-wt");
    run_libra(
        repo.path(),
        &[
            "worktree",
            "add",
            "wt-long-path",
            "--path",
            wt_path.to_str().expect("utf8"),
        ],
    );
    let canonical = fs::canonicalize(&wt_path).expect("canonical deep wt");
    assert!(
        canonical.to_string_lossy().len() >= 2850,
        "expected ~3000-byte canonical path, got {}",
        canonical.to_string_lossy().len()
    );

    let claim = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-long-p-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-long-p-r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");

    let rel = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-long-p-x",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(rel["isError"], false, "{rel}");
}

#[test]
fn long_metadata_worktree_id_settles() {
    let repo = init_committed_repo();
    let (_holder, wt_path) = add_linked_worktree(repo.path(), "wt-long-meta");
    let long_id = "w".repeat(4000);
    fs::write(
        wt_path.join(".libra").join("worktree_id"),
        format!("{long_id}\n"),
    )
    .expect("overwrite worktree_id metadata");

    let claim = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-long-m-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let wt_id = claim["structuredContent"]["worktree_id"]
        .as_str()
        .expect("worktree_id");
    assert!(wt_id.starts_with("wt-") && wt_id.len() == 67, "{wt_id}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-long-m-r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");

    let rel = call_write_tool(
        &wt_path,
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-long-m-x",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(rel["isError"], false, "{rel}");
}

#[test]
fn long_repository_id_settles() {
    let repo = init_committed_repo();
    let long_repoid = "r".repeat(3000);
    run_libra(repo.path(), &["config", "libra.repoid", &long_repoid]);

    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-long-repo-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let wt_id = claim["structuredContent"]["worktree_id"]
        .as_str()
        .expect("worktree_id");
    assert!(wt_id.starts_with("main:") && wt_id.len() == 69, "{wt_id}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let renew = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_renew",
            json!({
                "operation_id": "op-long-repo-r",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(renew["isError"], false, "{renew}");

    let rel = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_release",
            json!({
                "operation_id": "op-long-repo-x",
                "workspace_id": ws_id,
                "lease_fence": fence,
            }),
        ),
    );
    assert_eq!(rel["isError"], false, "{rel}");
}

// ============================================================================
// Redb Two-Phase Lease WAL Atomicity & Recovery Tests (Finding #7)
// ============================================================================

#[cfg(feature = "storage-redb")]
fn init_committed_redb_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let out = isolated_command(&["init", "-b", "main"], repo.path())
        .env("LIBRA_STORAGE_BACKEND", "redb")
        .output()
        .expect("init redb");
    assert!(
        out.status.success(),
        "init redb failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n").expect("write .libraignore");
    fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    assert_eq!(
        libra::storage::runtime::detect_repo_backend(&repo.path().join(".libra"))
            .expect("detect backend"),
        libra::storage::StorageBackendKind::Redb
    );
    repo
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_claim_crash_before_git_write_aborts_pending_and_releases_usage() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let args = json!({"operation_id": "op-wal-c-pre"});

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "before_redb_lease_claim_git_write",
        )],
        &[tool_call(2, "libra_workspace_claim", args.clone())],
    );
    assert!(!crashed.status.success(), "crash point must terminate");

    // Durable Pending intent + reserved quota MUST exist in mcp/store.redb
    // while git_store has zero workspaces.
    let snap_crashed = inspect_mcp_store(&storage).await.expect("inspect crashed");
    let op = snap_crashed
        .operations
        .iter()
        .find(|r| r.operation_id == "alice~op-wal-c-pre")
        .expect("pending claim op must be durable before git_store write");
    assert_eq!(op.status, "pending");
    let usage_crashed = snap_crashed.usage.expect("reserved usage present");
    assert_eq!(usage_crashed.groups, 1);
    assert!(usage_crashed.payload_bytes > 0);
    assert!(snap_crashed.leases.is_empty());
    let listed = cli_workspace_list(repo.path(), &[]);
    assert_eq!(listed["data"]["workspaces"].as_array().unwrap().len(), 0);

    // Restarting MCP session with zero tool calls reconciles Pending -> aborted
    // and releases the reserved group & payload bytes.
    let _ = run_write_mcp_calls(repo.path(), "alice", &[], &[]);
    let snap_recovered = inspect_mcp_store(&storage)
        .await
        .expect("inspect recovered");
    assert!(
        !snap_recovered
            .operations
            .iter()
            .any(|r| r.operation_id == "alice~op-wal-c-pre"),
        "aborted claim op must be removed: {:?}",
        snap_recovered.operations
    );
    assert!(
        !snap_recovered
            .intents
            .iter()
            .any(|r| r.operation_id == "alice~op-wal-c-pre"),
        "aborted claim intent must be removed"
    );
    let usage_recovered = snap_recovered.usage.expect("usage record");
    assert_eq!(usage_recovered.groups, 0, "reserved group must be released");
    assert_eq!(
        usage_recovered.payload_bytes, 0,
        "reserved bytes must be released"
    );

    // Retrying the exact same operation_id now succeeds cleanly.
    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    let ws_id = retry["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["state"],
        "active"
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_claim_crash_after_git_write_reconciles_and_replays_idempotently() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let args = json!({"operation_id": "op-wal-c-post"});

    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "after_redb_lease_claim_git_write",
        )],
        &[tool_call(2, "libra_workspace_claim", args.clone())],
    );
    assert!(!crashed.status.success(), "crash point must terminate");

    // git_store ALREADY committed the active lease while mcp/store.redb is still Pending.
    let listed = cli_workspace_list(repo.path(), &[]);
    let workspaces = listed["data"]["workspaces"].as_array().expect("workspaces");
    assert_eq!(workspaces.len(), 1);
    let git_ws_id = workspaces[0]["workspace_id"]
        .as_str()
        .expect("git ws_id")
        .to_string();
    let git_expires = workspaces[0]["lease_expires_at"]
        .as_i64()
        .expect("git expires");

    let snap_crashed = inspect_mcp_store(&storage).await.expect("inspect crashed");
    assert_eq!(
        snap_crashed
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-c-post")
            .expect("pending op")
            .status,
        "pending"
    );
    assert!(snap_crashed.leases.is_empty());

    // Retrying the same operation_id reconciles Pending -> applied and replays
    // the exact authoritative lease result.
    let replay = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_claim", args),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(replay["structuredContent"]["workspace_id"], git_ws_id);
    assert_eq!(replay["structuredContent"]["lease_fence"], 1);
    assert_eq!(replay["structuredContent"]["lease_expires_at"], git_expires);

    let snap_settled = inspect_mcp_store(&storage).await.expect("inspect settled");
    let settled_op = snap_settled
        .operations
        .iter()
        .find(|r| r.operation_id == "alice~op-wal-c-post")
        .expect("settled op");
    assert_eq!(settled_op.status, "applied");
    assert_eq!(snap_settled.leases.len(), 1);
    assert_eq!(snap_settled.leases[0].workspace_id, git_ws_id);
    assert_eq!(snap_settled.usage.expect("usage").groups, 1);
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_claim_sync_settle_failure_surfaces_error_and_replays_same_session() {
    let repo = init_committed_redb_repo();
    let args = json!({"operation_id": "op-wal-c-sync"});

    let responses = run_write_mcp_calls(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_FAIL_LEASE_SETTLE_ONCE", "claim")],
        &[
            tool_call(2, "libra_workspace_claim", args.clone()),
            tool_call(3, "libra_workspace_claim", args),
        ],
    );
    assert_eq!(
        responses[1]["result"]["isError"], true,
        "synchronous settlement error must be surfaced, never swallowed: {}",
        responses[1]
    );
    assert_eq!(
        responses[2]["result"]["isError"], false,
        "same-session retry must reconcile WAL and replay: {}",
        responses[2]
    );
    let ws_id = responses[2]["result"]["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let listed = cli_workspace_list(repo.path(), &[]);
    let workspaces = listed["data"]["workspaces"].as_array().expect("workspaces");
    assert_eq!(workspaces.len(), 1);
    assert_eq!(workspaces[0]["workspace_id"], ws_id);
    assert_eq!(workspaces[0]["state"], "active");
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_renew_crash_before_git_write_aborts_pending_and_retry_succeeds() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-r-pre-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");
    let usage_before = inspect_mcp_store(&storage)
        .await
        .expect("inspect")
        .usage
        .expect("usage");

    thread::sleep(Duration::from_millis(20));
    let renew_args = json!({
        "operation_id": "op-wal-r-pre",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "before_redb_lease_renew_git_write",
        )],
        &[tool_call(2, "libra_workspace_renew", renew_args.clone())],
    );
    assert!(!crashed.status.success());

    // Pending WAL exists while git_store expiry is still untouched.
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-r-pre")
            .expect("pending renew op")
            .status,
        "pending"
    );
    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["lease_expires_at"],
        exp_before
    );

    // Restart + retry aborts stale Pending op and cleanly executes renew.
    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    let exp_after = retry["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_after");
    assert!(exp_after > exp_before);
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .usage
            .expect("usage"),
        usage_before
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_renew_crash_after_git_write_reconciles_and_replays_exact_expiry() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-r-post-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");
    let exp_before = claim["structuredContent"]["lease_expires_at"]
        .as_i64()
        .expect("exp_before");

    thread::sleep(Duration::from_millis(20));
    let renew_args = json!({
        "operation_id": "op-wal-r-post",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "after_redb_lease_renew_git_write",
        )],
        &[tool_call(2, "libra_workspace_renew", renew_args.clone())],
    );
    assert!(!crashed.status.success());

    let git_exp = cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["lease_expires_at"]
        .as_i64()
        .expect("git exp");
    assert!(
        git_exp > exp_before,
        "git_store must already reflect renewed expiry"
    );
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-r-post")
            .expect("pending renew op")
            .status,
        "pending"
    );

    thread::sleep(Duration::from_millis(20));
    let replay = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_renew", renew_args),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(
        replay["structuredContent"]["lease_expires_at"], git_exp,
        "reconciled replay must return exact committed expiry rather than re-renewing"
    );
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-r-post")
            .expect("applied renew op")
            .status,
        "applied"
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_renew_sync_settle_failure_surfaces_error_and_replays_same_session() {
    let repo = init_committed_redb_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-r-sync-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    thread::sleep(Duration::from_millis(20));
    let renew_args = json!({
        "operation_id": "op-wal-r-sync",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let responses = run_write_mcp_calls(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_FAIL_LEASE_SETTLE_ONCE", "renew")],
        &[
            tool_call(2, "libra_workspace_renew", renew_args.clone()),
            tool_call(3, "libra_workspace_renew", renew_args),
        ],
    );
    assert_eq!(responses[1]["result"]["isError"], true, "{}", responses[1]);
    assert_eq!(responses[2]["result"]["isError"], false, "{}", responses[2]);
    let git_exp = cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["lease_expires_at"]
        .as_i64()
        .expect("git exp");
    assert_eq!(
        responses[2]["result"]["structuredContent"]["lease_expires_at"],
        git_exp
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_release_crash_before_git_write_aborts_pending_and_retry_succeeds() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-rel-pre-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let rel_args = json!({
        "operation_id": "op-wal-rel-pre",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "before_redb_lease_release_git_write",
        )],
        &[tool_call(2, "libra_workspace_release", rel_args.clone())],
    );
    assert!(!crashed.status.success());

    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-rel-pre")
            .expect("pending release op")
            .status,
        "pending"
    );
    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["state"],
        "active"
    );

    let retry = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args),
    );
    assert_eq!(retry["isError"], false, "{retry}");
    assert_eq!(retry["structuredContent"]["released"], true);
    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["state"],
        "released"
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_release_crash_after_git_write_reconciles_and_replays_released() {
    let repo = init_committed_redb_repo();
    let storage = repo.path().join(".libra");
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-rel-post-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let rel_args = json!({
        "operation_id": "op-wal-rel-post",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let crashed = run_write_mcp_raw(
        repo.path(),
        "alice",
        &[(
            "LIBRA_MCP_TEST_CRASH_POINT",
            "after_redb_lease_release_git_write",
        )],
        &[tool_call(2, "libra_workspace_release", rel_args.clone())],
    );
    assert!(!crashed.status.success());

    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["state"],
        "released"
    );
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-rel-post")
            .expect("pending release op")
            .status,
        "pending"
    );

    let replay = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(2, "libra_workspace_release", rel_args),
    );
    assert_eq!(replay["isError"], false, "{replay}");
    assert_eq!(replay["structuredContent"]["released"], true);
    assert_eq!(replay["structuredContent"]["workspace_id"], ws_id);
    assert_eq!(replay["structuredContent"]["lease_fence"], fence);
    assert_eq!(
        inspect_mcp_store(&storage)
            .await
            .expect("inspect")
            .operations
            .iter()
            .find(|r| r.operation_id == "alice~op-wal-rel-post")
            .expect("applied release op")
            .status,
        "applied"
    );
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_release_sync_settle_failure_surfaces_error_and_replays_same_session() {
    let repo = init_committed_redb_repo();
    let claim = call_write_tool(
        repo.path(),
        "alice",
        &[],
        tool_call(
            2,
            "libra_workspace_claim",
            json!({"operation_id": "op-wal-rel-sync-c"}),
        ),
    );
    assert_eq!(claim["isError"], false, "{claim}");
    let ws_id = claim["structuredContent"]["workspace_id"]
        .as_str()
        .expect("ws_id");
    let fence = claim["structuredContent"]["lease_fence"]
        .as_i64()
        .expect("fence");

    let rel_args = json!({
        "operation_id": "op-wal-rel-sync",
        "workspace_id": ws_id,
        "lease_fence": fence,
    });
    let responses = run_write_mcp_calls(
        repo.path(),
        "alice",
        &[("LIBRA_MCP_TEST_FAIL_LEASE_SETTLE_ONCE", "release")],
        &[
            tool_call(2, "libra_workspace_release", rel_args.clone()),
            tool_call(3, "libra_workspace_release", rel_args),
        ],
    );
    assert_eq!(responses[1]["result"]["isError"], true, "{}", responses[1]);
    assert_eq!(responses[2]["result"]["isError"], false, "{}", responses[2]);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["released"],
        true
    );
    assert_eq!(
        cli_workspace_show(repo.path(), ws_id)["data"]["workspace"]["state"],
        "released"
    );
}
