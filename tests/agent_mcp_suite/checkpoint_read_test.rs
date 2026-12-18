//! Actor-scoped MCP checkpoint read tools and `libra_diff` checkpoint mode gates
//! (plan-20261019 MC-07 AC-1..8).

#[cfg(unix)]
use std::collections::BTreeSet;
use std::{
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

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
        .env("LC_ALL", "C");
    command
}

fn run_libra(cwd: &Path, args: &[&str]) -> Output {
    let output = isolated_command(args, cwd).output().expect("run libra");
    assert!(
        output.status.success(),
        "libra {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init"]);
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n")
        .expect("write .libraignore");
    std::fs::write(repo.path().join("tracked.txt"), "base-line\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

#[cfg(unix)]
fn head_oid(cwd: &Path) -> String {
    let out = run_libra(cwd, &["rev-parse", "HEAD"]);
    String::from_utf8(out.stdout)
        .expect("utf8 head")
        .trim()
        .to_string()
}

fn run_mcp(cwd: &Path, args: &[&str], calls: &[Value]) -> Vec<Value> {
    let mut body = String::from(concat!(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        "\n",
    ));
    for call in calls {
        body.push_str(&call.to_string());
        body.push('\n');
    }
    let mut child = isolated_command(args, cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn mcp");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(body.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8 stdout")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json"))
        .collect()
}

#[cfg(unix)]
fn tool_call(id: i64, name: &str, arguments: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {"name": name, "arguments": arguments}
    })
}

#[cfg(unix)]
fn create_checkpoint(repo: &Path, actor: &str, op_id: &str) -> String {
    let frames = run_mcp(
        repo,
        &["agent", "mcp", "--stdio", "--allow-write", "--actor", actor],
        &[tool_call(
            2,
            "libra_checkpoint_create",
            json!({"operation_id": op_id}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    frames[1]["result"]["structuredContent"]["checkpoint_id"]
        .as_str()
        .expect("checkpoint_id")
        .to_string()
}

#[cfg(unix)]
#[test]
fn list_returns_actor_checkpoints() {
    let repo = init_committed_repo();
    let ck1 = create_checkpoint(repo.path(), "alice", "op-1");
    let ck2 = create_checkpoint(repo.path(), "alice", "op-2");
    let expected: BTreeSet<String> = [ck1, ck2].into_iter().collect();

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(2, "libra_checkpoint_list", json!({}))],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    let actual: BTreeSet<String> = frames[1]["result"]["structuredContent"]["checkpoints"]
        .as_array()
        .expect("checkpoints array")
        .iter()
        .map(|entry| {
            entry["checkpoint_id"]
                .as_str()
                .expect("checkpoint_id")
                .to_string()
        })
        .collect();
    assert_eq!(actual, expected);
}

#[cfg(unix)]
#[test]
fn list_excludes_other_actor_checkpoints() {
    let repo = init_committed_repo();
    let alice_ck = create_checkpoint(repo.path(), "alice", "op-a");
    let bob_ck = create_checkpoint(repo.path(), "bob", "op-b");

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(2, "libra_checkpoint_list", json!({}))],
    );
    assert_eq!(frames[1]["result"]["isError"], false);
    let ids: BTreeSet<String> = frames[1]["result"]["structuredContent"]["checkpoints"]
        .as_array()
        .expect("checkpoints array")
        .iter()
        .map(|entry| {
            entry["checkpoint_id"]
                .as_str()
                .expect("checkpoint_id")
                .to_string()
        })
        .collect();
    assert!(ids.contains(&alice_ck));
    assert!(
        !ids.contains(&bob_ck),
        "alice list must exclude bob's checkpoint: {ids:?}"
    );
}

#[cfg(unix)]
#[test]
fn show_returns_target() {
    let repo = init_committed_repo();
    let head = head_oid(repo.path());
    let ck = create_checkpoint(repo.path(), "alice", "op-show");

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(
            2,
            "libra_checkpoint_show",
            json!({"checkpoint_id": ck}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    assert_eq!(frames[1]["result"]["structuredContent"]["target_oid"], head);
}

#[cfg(unix)]
#[test]
fn show_foreign_actor_refused() {
    let repo = init_committed_repo();
    let bob_ck = create_checkpoint(repo.path(), "bob", "op-foreign");

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(
            2,
            "libra_checkpoint_show",
            json!({"checkpoint_id": bob_ck}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true, "resp={}", frames[1]);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}

#[test]
fn list_is_read_only() {
    let repo = init_committed_repo();
    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tool = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|t| t["name"] == "libra_checkpoint_list")
        .expect("libra_checkpoint_list listed");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[test]
fn show_is_read_only() {
    let repo = init_committed_repo();
    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio"],
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tool = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .find(|t| t["name"] == "libra_checkpoint_show")
        .expect("libra_checkpoint_show listed");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[cfg(unix)]
#[test]
fn diff_checkpoint_mode_shows_change() {
    let repo = init_committed_repo();
    let ck = create_checkpoint(repo.path(), "alice", "op-diff");

    std::fs::write(
        repo.path().join("tracked.txt"),
        "base-line\ncheckpoint-diff-added-line\n",
    )
    .expect("modify tracked");

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(
            2,
            "libra_diff",
            json!({"mode": "checkpoint", "checkpoint_id": ck}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], false, "resp={}", frames[1]);
    let files = frames[1]["result"]["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    let tracked = files
        .iter()
        .find(|f| f["path"] == "tracked.txt")
        .expect("tracked.txt entry");
    let patch = tracked["patch"].as_str().expect("patch text");
    assert!(
        patch.contains("+checkpoint-diff-added-line"),
        "checkpoint diff missing added line: {patch}"
    );
}

#[cfg(unix)]
#[test]
fn diff_checkpoint_foreign_actor_refused() {
    let repo = init_committed_repo();
    let bob_ck = create_checkpoint(repo.path(), "bob", "op-diff-foreign");

    let frames = run_mcp(
        repo.path(),
        &["agent", "mcp", "--stdio", "--actor", "alice"],
        &[tool_call(
            2,
            "libra_diff",
            json!({"mode": "checkpoint", "checkpoint_id": bob_ck}),
        )],
    );
    assert_eq!(frames[1]["result"]["isError"], true, "resp={}", frames[1]);
    assert_eq!(
        frames[1]["result"]["structuredContent"]["stable_code"],
        "LBR-AGENT-032"
    );
}
