//! MCP recoverable write session and `libra_checkpoint_create` gates
//! (plan-20261019 MC-06, AC-1..28, AC-31..46, AC-54).
//!
//! Runs against the real `libra` binary in isolated temporary repositories so
//! every test passes under both SQLite and `--features storage-redb` without
//! requiring `#[serial]`.

use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
    time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::Child,
};

#[cfg(unix)]
use libra::internal::ai::mcp_server::session::seed_pending_operation_for_test;
use libra::internal::ai::mcp_server::session::{McpStoreSnapshot, inspect_mcp_store};
use serde_json::{Value, json};

fn isolated_command(args: &[&str], cwd: &Path) -> Command {
    let home = cwd.join(".libra-test-home");
    let config_home = home.join(".config");
    std::fs::create_dir_all(&config_home).expect("isolated config dir");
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
    run_libra(repo.path(), &["init"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n")
        .expect("write .libraignore");
    repo
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = init_unborn_repo();
    std::fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

fn head_oid(cwd: &Path) -> String {
    let out = run_libra(cwd, &["rev-parse", "HEAD"]);
    String::from_utf8(out.stdout)
        .expect("utf8 head")
        .trim()
        .to_string()
}

#[cfg(unix)]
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

fn frames(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .expect("stdout utf-8")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json frame"))
        .collect()
}

fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
}

fn snapshot(storage: &Path) -> McpStoreSnapshot {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio rt");
    rt.block_on(inspect_mcp_store(storage))
        .expect("inspect MCP store")
}

#[cfg(unix)]
fn spawn_live_writer(
    cwd: &Path,
    actor: &str,
) -> (
    Child,
    std::process::ChildStdin,
    BufReader<std::process::ChildStdout>,
) {
    let mut child = isolated_command(
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", actor],
        cwd,
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .expect("spawn live writer");
    let mut stdin = child.stdin.take().expect("stdin");
    let stdout = child.stdout.take().expect("stdout");
    let mut reader = BufReader::new(stdout);
    stdin
        .write_all(init_prefix().as_bytes())
        .expect("write init");
    stdin.flush().expect("flush init");
    let mut line = String::new();
    let n = reader.read_line(&mut line).expect("read init response");
    assert!(n > 0, "live writer did not answer initialize");
    (child, stdin, reader)
}

#[test]
fn checkpoint_create_hidden_without_allow_write() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(
        !tools.iter().any(|t| t["name"] == "libra_checkpoint_create"),
        "libra_checkpoint_create must be hidden without --allow-write: {tools:?}"
    );
}

#[test]
fn checkpoint_create_call_without_allow_write() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-1"}),
        )],
    );
    assert_eq!(frames[1]["error"]["code"], -32602);
}

#[test]
fn no_rows_without_allow_write() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-1"}),
        )],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    assert_eq!(snap.operations.len(), 0);
}

#[cfg(unix)]
#[test]
fn checkpoint_create_annotations() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "workbuddy",
        ],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tool = tools
        .iter()
        .find(|t| t["name"] == "libra_checkpoint_create")
        .expect("libra_checkpoint_create listed with --allow-write");
    assert_eq!(
        tool["annotations"],
        json!({
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": true
        })
    );
}

#[cfg(unix)]
#[test]
fn write_opens_stable_actor_session() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "workbuddy",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-session"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    let snap = snapshot(&repo.path().join(".libra"));
    assert!(
        snap.sessions
            .iter()
            .any(|s| s.bridge_session_id == "mcp~workbuddy"),
        "missing session mcp~workbuddy: {:?}",
        snap.sessions
    );
}

#[cfg(unix)]
#[test]
fn session_agent_id_is_actor() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "workbuddy",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-agent"}),
        )],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let sess = snap
        .sessions
        .iter()
        .find(|s| s.bridge_session_id == "mcp~workbuddy")
        .expect("session row");
    assert_eq!(sess.agent_id.as_deref(), Some("workbuddy"));
}

#[cfg(unix)]
#[test]
fn session_is_repository_scoped() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "workbuddy",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-scope"}),
        )],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let sess = snap
        .sessions
        .iter()
        .find(|s| s.bridge_session_id == "mcp~workbuddy")
        .expect("session row");
    assert_eq!(sess.worktree_id, None);
}

#[cfg(unix)]
#[test]
fn sequential_worktrees_use_own_head() {
    let repo = init_committed_repo();
    let (_wt_holder, wt_b) = add_linked_worktree(repo.path(), "wt-branch");
    std::fs::write(wt_b.join("wt_only.txt"), "wt-b\n").expect("write wt file");
    run_libra(&wt_b, &["add", "wt_only.txt"]);
    run_libra(&wt_b, &["commit", "-m", "commit in worktree B"]);
    let head_a = head_oid(repo.path());
    let head_b = head_oid(&wt_b);
    assert_ne!(head_a, head_b);

    let frames_a = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-a"}),
        )],
    );
    assert_eq!(frames_a[1]["result"]["isError"], false);

    let frames_b = run_mcp_calls(
        &wt_b,
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-b"}),
        )],
    );
    assert_eq!(frames_b[1]["result"]["isError"], false);
    assert_eq!(
        frames_b[1]["result"]["structuredContent"]["target_oid"],
        head_b
    );
}

#[cfg(unix)]
#[test]
fn replay_across_worktrees_returns_original() {
    let repo = init_committed_repo();
    let (_wt_holder, wt_b) = add_linked_worktree(repo.path(), "wt-replay");
    std::fs::write(wt_b.join("b.txt"), "b\n").expect("write b");
    run_libra(&wt_b, &["add", "b.txt"]);
    run_libra(&wt_b, &["commit", "-m", "b commit"]);

    let frames_a = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-shared"}),
        )],
    );
    let ck_a = frames_a[1]["result"]["structuredContent"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id A")
        .to_string();

    let frames_b = run_mcp_calls(
        &wt_b,
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-shared"}),
        )],
    );
    assert_eq!(frames_b[1]["result"]["isError"], false);
    assert_eq!(
        frames_b[1]["result"]["structuredContent"]["checkpoint_id"],
        ck_a
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_targets_current_head() {
    let repo = init_committed_repo();
    let head = head_oid(repo.path());
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-head"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false);
    let ck_id = frames[1]["result"]["structuredContent"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id");
    let snap = snapshot(&repo.path().join(".libra"));
    let ck = snap
        .checkpoints
        .iter()
        .find(|c| c.checkpoint_id == ck_id)
        .expect("checkpoint row");
    assert_eq!(ck.target_oid.as_deref(), Some(head.as_str()));
}

#[cfg(unix)]
#[test]
fn checkpoint_unborn_head_denied() {
    let repo = init_unborn_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-unborn"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
}

#[cfg(unix)]
#[test]
fn missing_operation_id_is_tool_error() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(2, "libra_checkpoint_create", json!({}))],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-027"
    );
}

#[cfg(unix)]
#[test]
fn invalid_operation_id_is_tool_error() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "bad~op"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-027"
    );
}

#[cfg(unix)]
#[test]
fn operation_id_colon_accepted() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op:1"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["checkpoint_id"],
        "wb~ck~op:1"
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_same_id() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[
            tool_call(
                2,
                "libra_checkpoint_create",
                json!({"operation_id": "op-r"}),
            ),
            tool_call(
                3,
                "libra_checkpoint_create",
                json!({"operation_id": "op-r"}),
            ),
        ],
    );
    assert_eq!(frames[1]["result"]["isError"], false);
    assert_eq!(frames[2]["result"]["isError"], false);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["checkpoint_id"],
        frames[2]["result"]["structuredContent"]["checkpoint_id"]
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_no_new_row() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[
            tool_call(
                2,
                "libra_checkpoint_create",
                json!({"operation_id": "op-r2"}),
            ),
            tool_call(
                3,
                "libra_checkpoint_create",
                json!({"operation_id": "op-r2"}),
            ),
        ],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    assert_eq!(snap.checkpoints.len(), 1);
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_after_restart() {
    let repo = init_committed_repo();
    let f1 = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-restart"}),
        )],
    );
    let f2 = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-restart"}),
        )],
    );
    assert_eq!(
        f1[1]["result"]["structuredContent"]["checkpoint_id"],
        f2[1]["result"]["structuredContent"]["checkpoint_id"]
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_after_head_moves() {
    let repo = init_committed_repo();
    let f1 = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-move"}),
        )],
    );
    run_libra(repo.path(), &["commit", "--allow-empty", "-m", "advance"]);
    let f2 = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-move"}),
        )],
    );
    assert_eq!(
        f1[1]["result"]["structuredContent"]["checkpoint_id"],
        f2[1]["result"]["structuredContent"]["checkpoint_id"]
    );
    assert_eq!(
        f1[1]["result"]["structuredContent"]["target_oid"],
        f2[1]["result"]["structuredContent"]["target_oid"]
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_with_extra_args_is_rejected() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[
            tool_call(
                2,
                "libra_checkpoint_create",
                json!({"operation_id": "op-ex"}),
            ),
            tool_call(
                3,
                "libra_checkpoint_create",
                json!({"operation_id": "op-ex", "approval": {"decision": "approved"}}),
            ),
        ],
    );
    assert_eq!(frames[1]["result"]["isError"], false);
    assert_eq!(frames[2]["result"]["isError"], true);
    assert_eq!(
        frames[2]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-027"
    );
}

#[cfg(unix)]
#[test]
fn checkpoint_replay_rejection_keeps_intent() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-keep"}),
        )],
    );
    let before = snapshot(&repo.path().join(".libra"))
        .intents
        .into_iter()
        .find(|i| i.operation_id == "wb~op-keep")
        .expect("intent before")
        .request_json;

    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-keep", "extra": 1}),
        )],
    );
    let after = snapshot(&repo.path().join(".libra"))
        .intents
        .into_iter()
        .find(|i| i.operation_id == "wb~op-keep")
        .expect("intent after")
        .request_json;
    assert_eq!(before, after);
}

#[cfg(unix)]
#[test]
fn same_client_operation_id_two_actors() {
    let repo = init_committed_repo();
    let f1 = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "actor-a",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "same-op"}),
        )],
    );
    let f2 = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "actor-b",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "same-op"}),
        )],
    );
    assert_eq!(f1[1]["result"]["isError"], false);
    assert_eq!(f2[1]["result"]["isError"], false);
    assert_ne!(
        f1[1]["result"]["structuredContent"]["checkpoint_id"],
        f2[1]["result"]["structuredContent"]["checkpoint_id"]
    );
}

#[cfg(unix)]
#[test]
fn second_writer_same_worktree_refused() {
    let repo = init_committed_repo();
    let (mut child, stdin, _reader) = spawn_live_writer(repo.path(), "wb");
    let second = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        init_prefix(),
    );
    drop(stdin);
    let _ = child.wait();
    assert_eq!(
        second.status.code(),
        Some(129),
        "stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );
}

#[cfg(unix)]
#[test]
fn second_writer_other_worktree_refused() {
    let repo = init_committed_repo();
    let (_wt_holder, wt_b) = add_linked_worktree(repo.path(), "wt-lock");
    let (mut child, stdin, _reader) = spawn_live_writer(repo.path(), "wb");
    let second = run_mcp_raw(
        &wt_b,
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        init_prefix(),
    );
    drop(stdin);
    let _ = child.wait();
    assert_eq!(
        second.status.code(),
        Some(129),
        "stderr={}",
        String::from_utf8_lossy(&second.stderr)
    );
}

#[test]
fn invalid_actor_is_usage_error() {
    let repo = init_committed_repo();
    let output = run_mcp_raw(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "bad/actor",
        ],
        &[],
        init_prefix(),
    );
    assert_eq!(output.status.code(), Some(129));
}

#[cfg(unix)]
fn run_concurrent_cross_actor_writes(repo: &Path) -> (Value, Value) {
    let expected_head = head_oid(repo);
    let repo_a = repo.to_path_buf();
    let repo_b = repo.to_path_buf();
    let head_a = expected_head.clone();
    let head_b = expected_head;

    let t1 = std::thread::spawn(move || {
        let f = run_mcp_calls(
            &repo_a,
            &[
                "agent",
                "mcp",
                "--stdio",
                "--allow-write",
                "--actor",
                "actor-1",
            ],
            &[],
            &[tool_call(
                2,
                "libra_test_repo_write",
                json!({"operation_id": "race-1", "expected_head": head_a}),
            )],
        );
        f[1]["result"].clone()
    });
    let t2 = std::thread::spawn(move || {
        let f = run_mcp_calls(
            &repo_b,
            &[
                "agent",
                "mcp",
                "--stdio",
                "--allow-write",
                "--actor",
                "actor-2",
            ],
            &[],
            &[tool_call(
                2,
                "libra_test_repo_write",
                json!({"operation_id": "race-2", "expected_head": head_b}),
            )],
        );
        f[1]["result"].clone()
    });
    (t1.join().expect("thread 1"), t2.join().expect("thread 2"))
}

#[cfg(unix)]
#[test]
fn cross_actor_writes_one_succeeds() {
    let repo = init_committed_repo();
    let (r1, r2) = run_concurrent_cross_actor_writes(repo.path());
    let successes = [&r1, &r2].iter().filter(|r| r["isError"] == false).count();
    assert_eq!(successes, 1, "r1={r1}\nr2={r2}");
}

#[cfg(unix)]
#[test]
fn cross_actor_writes_other_is_stale() {
    let repo = init_committed_repo();
    let (r1, r2) = run_concurrent_cross_actor_writes(repo.path());
    let stale_errors = [&r1, &r2]
        .iter()
        .filter(|r| {
            r["isError"] == true && r["structuredContent"]["stable_code"] == "LBR-AGENT-038"
        })
        .count();
    assert_eq!(stale_errors, 1, "r1={r1}\nr2={r2}");
}

fn run_stalled_write(repo: &Path) -> (Output, Duration) {
    let head = head_oid(repo);
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_test_repo_write",
            json!({"operation_id": "op-stall", "expected_head": head, "stall": true}),
        )
    );
    let started = Instant::now();
    let output = run_mcp_raw(
        repo,
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "staller",
        ],
        &[("LIBRA_MCP_TEST_WRITE_DEADLINE_MS", "2000")],
        &body,
    );
    (output, started.elapsed())
}

#[test]
fn stalled_write_terminates_process() {
    let repo = init_committed_repo();
    let (_output, elapsed) = run_stalled_write(repo.path());
    assert!(
        elapsed < Duration::from_secs(10),
        "stalled write took {elapsed:?}, expected < 10 s"
    );
}

#[test]
fn stalled_write_exit_code_nonzero() {
    let repo = init_committed_repo();
    let (output, _elapsed) = run_stalled_write(repo.path());
    assert!(
        !output.status.success(),
        "stalled write must exit non-zero, got {:?}",
        output.status.code()
    );
}

#[cfg(unix)]
#[test]
fn stalled_write_releases_locks() {
    let repo = init_committed_repo();
    let (output, _elapsed) = run_stalled_write(repo.path());
    assert!(!output.status.success());

    let head = head_oid(repo.path());
    let frames = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "staller",
        ],
        &[],
        &[tool_call(
            2,
            "libra_test_repo_write",
            json!({"operation_id": "op-after-stall", "expected_head": head}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
}

#[cfg(unix)]
#[test]
fn stalled_write_is_quarantined() {
    let repo = init_committed_repo();
    let (output, _elapsed) = run_stalled_write(repo.path());
    assert!(!output.status.success());

    // Start a fresh writer for the same actor to trigger startup reconciliation.
    let _ = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "staller",
        ],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let op = snap
        .operations
        .iter()
        .find(|o| o.operation_id == "staller~op-stall")
        .expect("stalled op row");
    assert_eq!(op.status, "quarantined");
}

#[cfg(unix)]
#[test]
fn crash_before_links_reconciles_applied() {
    let repo = init_committed_repo();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-crash-links"}),
        )
    );
    let crashed = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_checkpoint_links")],
        &body,
    );
    assert!(!crashed.status.success(), "crash point must exit non-zero");

    // Restart to run startup reconciliation.
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let op = snap
        .operations
        .iter()
        .find(|o| o.operation_id == "wb~op-crash-links")
        .expect("reconciled op");
    assert_eq!(op.status, "applied");
}

#[cfg(unix)]
#[test]
fn crash_before_links_restores_links() {
    let clean_repo = init_committed_repo();
    let _ = run_mcp_calls(
        clean_repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-link-set"}),
        )],
    );
    let expected_links = snapshot(&clean_repo.path().join(".libra")).links;
    assert!(!expected_links.is_empty());

    let crash_repo = init_committed_repo();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-link-set"}),
        )
    );
    let crashed = run_mcp_raw(
        crash_repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_checkpoint_links")],
        &body,
    );
    assert!(!crashed.status.success());

    let _ = run_mcp_calls(
        crash_repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})],
    );
    let restored_links = snapshot(&crash_repo.path().join(".libra")).links;
    assert_eq!(restored_links, expected_links);
}

#[cfg(unix)]
#[test]
fn crash_before_insert_reconciles_failed() {
    let repo = init_committed_repo();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-crash-ins"}),
        )
    );
    let crashed = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_checkpoint_insert")],
        &body,
    );
    assert!(!crashed.status.success());

    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let op = snap
        .operations
        .iter()
        .find(|o| o.operation_id == "wb~op-crash-ins")
        .expect("op row");
    assert_eq!(op.status, "failed");
}

#[cfg(unix)]
#[test]
fn crash_before_insert_replay_creates() {
    let repo = init_committed_repo();
    let body = format!(
        "{}{}\n",
        init_prefix(),
        tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-crash-replay"}),
        )
    );
    let crashed = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[("LIBRA_MCP_TEST_CRASH_POINT", "before_checkpoint_insert")],
        &body,
    );
    assert!(!crashed.status.success());

    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-crash-replay"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    let snap = snapshot(&repo.path().join(".libra"));
    assert!(
        snap.checkpoints
            .iter()
            .any(|c| c.checkpoint_id == "wb~ck~op-crash-replay")
    );
}

#[cfg(unix)]
#[test]
fn pending_commit_becomes_quarantined() {
    let repo = init_committed_repo();
    let storage = repo.path().join(".libra");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(seed_pending_operation_for_test(
        &storage,
        "wb",
        "op-commit-1",
        "commit.create",
        "libra_commit",
    ))
    .expect("seed pending commit");

    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})],
    );
    let snap = snapshot(&storage);
    let op = snap
        .operations
        .iter()
        .find(|o| o.operation_id == "wb~op-commit-1")
        .expect("op row");
    assert_eq!(op.status, "quarantined");
}

#[cfg(unix)]
#[test]
fn quarantined_replay_is_tool_error() {
    let repo = init_committed_repo();
    let storage = repo.path().join(".libra");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(seed_pending_operation_for_test(
        &storage,
        "wb",
        "op-q-replay",
        "commit.create",
        "libra_commit",
    ))
    .expect("seed pending commit");

    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-q-replay"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-035"
    );
}

#[test]
fn allow_write_requires_explicit_actor() {
    let repo = init_committed_repo();
    let output = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write"],
        &[],
        init_prefix(),
    );
    assert_eq!(output.status.code(), Some(129));
}

#[cfg(unix)]
#[test]
fn shared_lock_dir_refused() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_committed_repo();
    let mcp_dir = repo.path().join(".libra").join("mcp");
    std::fs::create_dir_all(&mcp_dir).expect("create mcp dir");
    std::fs::set_permissions(&mcp_dir, std::fs::Permissions::from_mode(0o777)).expect("chmod 0777");
    let output = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        init_prefix(),
    );
    assert!(
        !output.status.success(),
        "0777 mcp dir must refuse --allow-write"
    );
}

#[cfg(unix)]
#[test]
fn actor_lock_symlink_refused() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_committed_repo();
    let mcp_dir = repo.path().join(".libra").join("mcp");
    let actors_dir = mcp_dir.join("actors");
    std::fs::create_dir_all(&actors_dir).expect("create actors dir");
    std::fs::set_permissions(&mcp_dir, std::fs::Permissions::from_mode(0o700)).expect("0700");
    std::fs::set_permissions(&actors_dir, std::fs::Permissions::from_mode(0o700)).expect("0700");
    let target = repo.path().join("victim.txt");
    std::fs::write(&target, "secret-victim-content\n").expect("write target");
    std::os::unix::fs::symlink(&target, actors_dir.join("wb.write.lock")).expect("symlink");

    let output = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        init_prefix(),
    );
    assert!(
        !output.status.success(),
        "symlink actor lock must refuse --allow-write"
    );
}

#[cfg(unix)]
#[test]
fn actor_lock_symlink_target_untouched() {
    use std::os::unix::fs::PermissionsExt;

    let repo = init_committed_repo();
    let mcp_dir = repo.path().join(".libra").join("mcp");
    let actors_dir = mcp_dir.join("actors");
    std::fs::create_dir_all(&actors_dir).expect("create actors dir");
    std::fs::set_permissions(&mcp_dir, std::fs::Permissions::from_mode(0o700)).expect("0700");
    std::fs::set_permissions(&actors_dir, std::fs::Permissions::from_mode(0o700)).expect("0700");
    let target = repo.path().join("victim.txt");
    std::fs::write(&target, "untouched-target-data\n").expect("write target");
    std::os::unix::fs::symlink(&target, actors_dir.join("wb.write.lock")).expect("symlink");

    let _ = run_mcp_raw(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        init_prefix(),
    );
    let content = std::fs::read_to_string(&target).expect("read target");
    assert_eq!(content, "untouched-target-data\n");
}

#[cfg(unix)]
#[test]
fn actor_named_repo_does_not_collide() {
    let repo = init_committed_repo();
    let frames = run_mcp_calls(
        repo.path(),
        &[
            "agent",
            "mcp",
            "--stdio",
            "--allow-write",
            "--actor",
            "repo",
        ],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": "op-repo-actor"}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["checkpoint_id"],
        "repo~ck~op-repo-actor"
    );
}

#[cfg(unix)]
#[test]
fn operation_id_too_long_is_027() {
    let repo = init_committed_repo();
    let long_id = "a".repeat(129);
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": long_id}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-027"
    );
}

#[cfg(unix)]
#[test]
fn usage_counts_groups_from_first_write() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[
            tool_call(2, "libra_checkpoint_create", json!({"operation_id": "u-1"})),
            tool_call(3, "libra_checkpoint_create", json!({"operation_id": "u-2"})),
        ],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let usage = snap.usage.expect("usage row must exist");
    assert_eq!(usage.groups, 2);
}

#[cfg(unix)]
#[test]
fn usage_counts_actual_payload_bytes() {
    let repo = init_committed_repo();
    let _ = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[
            tool_call(2, "libra_checkpoint_create", json!({"operation_id": "b-1"})),
            tool_call(3, "libra_checkpoint_create", json!({"operation_id": "b-2"})),
        ],
    );
    let snap = snapshot(&repo.path().join(".libra"));
    let usage = snap.usage.expect("usage row must exist");
    let expected_bytes: i64 = snap
        .intents
        .iter()
        .map(|i| i.request_json.len() as i64 + i.result_json.as_ref().map_or(0, |r| r.len() as i64))
        .sum();
    assert_eq!(usage.payload_bytes, expected_bytes);
}

#[cfg(unix)]
#[test]
fn multibyte_request_over_byte_limit_is_034() {
    let repo = init_committed_repo();
    let head = head_oid(repo.path());
    // 87,320 CJK characters = 87,320 chars (< 262,144) and 261,960 UTF-8 bytes.
    // The JSON-RPC wire frame stays within the 262,144-byte stdin line cap,
    // while canonicalizing into `agent_mcp_intent.request_json` (which wraps
    // both `bridge_params` and `client_args`) pushes UTF-8 bytes > 262,144
    // while keeping total char count well under 262,144.
    let multibyte_msg = "中".repeat(50_000);
    assert!(multibyte_msg.chars().count() < 262_144);
    assert!(multibyte_msg.len() * 2 > 262_144);
    let call = tool_call(
        2,
        "libra_test_repo_write",
        json!({
            "operation_id": "op-mb",
            "expected_head": head,
            "message": multibyte_msg
        }),
    );
    assert!(
        call.to_string().len() <= 262_144,
        "wire line must fit within 256 KiB frame cap"
    );
    let frames = run_mcp_calls(
        repo.path(),
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
        &[],
        &[call],
    );
    assert_eq!(frames[1]["result"]["isError"], true, "resp={}", frames[1]);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-034"
    );
    let snap = snapshot(&repo.path().join(".libra"));
    assert_eq!(snap.operations.len(), 0);
    assert_eq!(snap.intents.len(), 0);
}

#[cfg(unix)]
#[test]
fn preexisting_group_or_other_readable_lock_and_dir_refused() {
    use std::os::unix::fs::PermissionsExt;

    // Group/other readable/traversable MCP directory (0755, 0750) must refuse --allow-write.
    for dir_mode in [0o755u32, 0o750u32] {
        let repo = init_committed_repo();
        let mcp_dir = repo.path().join(".libra").join("mcp");
        std::fs::create_dir_all(&mcp_dir).expect("create mcp dir");
        std::fs::set_permissions(&mcp_dir, std::fs::Permissions::from_mode(dir_mode))
            .expect("chmod mcp dir");
        let output = run_mcp_raw(
            repo.path(),
            &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
            &[],
            init_prefix(),
        );
        assert!(
            !output.status.success(),
            "mcp dir mode {dir_mode:04o} must refuse --allow-write"
        );
    }

    // Group/other readable pre-existing lock file (0644, 0640) must refuse --allow-write.
    for file_mode in [0o644u32, 0o640u32] {
        let repo = init_committed_repo();
        let mcp_dir = repo.path().join(".libra").join("mcp");
        let actors_dir = mcp_dir.join("actors");
        std::fs::create_dir_all(&actors_dir).expect("create actors dir");
        std::fs::set_permissions(&mcp_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod mcp 0700");
        std::fs::set_permissions(&actors_dir, std::fs::Permissions::from_mode(0o700))
            .expect("chmod actors 0700");
        let lock_file = actors_dir.join("wb.write.lock");
        std::fs::write(&lock_file, b"").expect("create lock file");
        std::fs::set_permissions(&lock_file, std::fs::Permissions::from_mode(file_mode))
            .expect("chmod lock file");
        let output = run_mcp_raw(
            repo.path(),
            &["agent", "mcp", "--stdio", "--allow-write", "--actor", "wb"],
            &[],
            init_prefix(),
        );
        assert!(
            !output.status.success(),
            "lock file mode {file_mode:04o} must refuse --allow-write"
        );
    }
}
