//! `libra_diff` production read-only MCP tool gates (plan-20261019 MC-05).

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
    std::fs::write(repo.path().join("tracked.txt"), "line-1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    repo
}

fn run_mcp(cwd: &Path, call: &str) -> Output {
    let body = format!(
        concat!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":"test","version":"0"}}}}}}"#,
            "\n",
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#,
            "\n",
            "{}\n"
        ),
        call
    );
    let mut child = isolated_command(&["agent", "mcp", "--stdio"], cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn libra agent mcp");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(body.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for mcp");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn frames(output: &Output) -> Vec<Value> {
    String::from_utf8(output.stdout.clone())
        .expect("stdout utf-8")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json frame"))
        .collect()
}

fn diff_call(arguments: Value) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "libra_diff",
            "arguments": arguments
        }
    })
    .to_string()
}

fn repo_with_over_256kib_change() -> tempfile::TempDir {
    let repo = init_committed_repo();
    // Write ~300 KiB of distinct lines (under the 1 MiB / 10 000 line per-file
    // cap, exceeding the 256 KiB response budget).
    let mut big = String::with_capacity(310 * 1024);
    for i in 0..3_200 {
        big.push_str(&format!(
            "row-{i:05}-payload-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        ));
    }
    assert!(big.len() > 256 * 1024);
    std::fs::write(repo.path().join("tracked.txt"), big).expect("write large change");
    repo
}

#[test]
fn diff_tool_is_read_only() {
    let repo = init_committed_repo();
    let output = run_mcp(
        repo.path(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
    );
    let tools = frames(&output)[1]["result"]["tools"]
        .as_array()
        .expect("tools array")
        .clone();
    let diff = tools
        .iter()
        .find(|tool| tool["name"] == "libra_diff")
        .expect("libra_diff must be listed");
    assert_eq!(diff["annotations"]["readOnlyHint"], true);
}

#[test]
fn diff_worktree_shows_change() {
    let repo = init_committed_repo();
    std::fs::write(
        repo.path().join("tracked.txt"),
        "line-1\nworktree-added-line\n",
    )
    .expect("modify tracked");
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "worktree"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    let tracked = files
        .iter()
        .find(|f| f["path"] == "tracked.txt")
        .expect("tracked.txt diff entry");
    let patch = tracked["patch"].as_str().expect("patch text");
    assert!(
        patch.contains("+worktree-added-line"),
        "worktree diff missing added line: {patch}"
    );
}

#[test]
fn diff_staged_shows_change() {
    let repo = init_committed_repo();
    std::fs::write(
        repo.path().join("tracked.txt"),
        "line-1\nstaged-added-line\n",
    )
    .expect("modify tracked");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    let tracked = files
        .iter()
        .find(|f| f["path"] == "tracked.txt")
        .expect("tracked.txt diff entry");
    let patch = tracked["patch"].as_str().expect("patch text");
    assert!(
        patch.contains("+staged-added-line"),
        "staged diff missing added line: {patch}"
    );
}

#[test]
fn diff_invalid_mode_is_tool_error() {
    let repo = init_committed_repo();
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "bogus"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], true, "expected tool error: {result}");
    assert_eq!(result["structuredContent"]["stable_code"], "LBR-AGENT-027");
}

#[test]
fn diff_escaping_path_is_tool_error() {
    let repo = init_committed_repo();
    let output = run_mcp(
        repo.path(),
        &diff_call(json!({"mode": "worktree", "paths": ["../x"]})),
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], true, "expected tool error: {result}");
    assert_eq!(result["structuredContent"]["stable_code"], "LBR-AGENT-027");
}

#[test]
fn diff_redacts_secret() {
    let repo = init_committed_repo();
    let secret = format!("{}_{}", "ghp", "abcdefghijklmnopqrstuvwxyz0123456789");
    std::fs::write(
        repo.path().join("tracked.txt"),
        format!("line-1\ntoken={secret}\n"),
    )
    .expect("write secret change");
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "worktree"})));
    let stdout = String::from_utf8(output.stdout.clone()).expect("stdout utf-8");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert!(
        !stdout.contains(&secret),
        "libra_diff response leaked raw secret literal"
    );
}

#[test]
fn diff_marks_truncated() {
    let repo = repo_with_over_256kib_change();
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "worktree"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(
        result["structuredContent"]["truncated"], true,
        "over-256-KiB diff must mark truncated=true: {result}"
    );
}

#[test]
fn diff_result_within_cap() {
    let repo = repo_with_over_256kib_change();
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "worktree"})));
    let stdout = String::from_utf8(output.stdout).expect("stdout utf-8");
    let line = stdout
        .lines()
        .find(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .is_some_and(|v| v["id"] == 2)
        })
        .expect("diff response line");
    let parsed: Value = serde_json::from_str(line).expect("json");
    assert_eq!(
        parsed["result"]["isError"], false,
        "unexpected error: {line}"
    );
    assert!(
        line.len() <= 262_144,
        "libra_diff JSON-RPC line exceeded 262144 bytes: {} bytes",
        line.len()
    );
}
