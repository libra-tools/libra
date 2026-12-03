//! `libra_status` production read-only MCP tool gates (plan-20261019 MC-02).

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

fn init_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    run_libra(repo.path(), &["init"]);
    // Exclude the isolated test home directory so status focuses on repo files.
    std::fs::write(repo.path().join(".libraignore"), ".libra-test-home/\n")
        .expect("write .libraignore");
    repo
}

fn init_committed_repo() -> tempfile::TempDir {
    let repo = init_repo();
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    // Create a mix of staged, unstaged, and untracked changes.
    std::fs::write(repo.path().join("staged.txt"), "staged\n").expect("write staged");
    run_libra(repo.path(), &["add", "staged.txt"]);
    std::fs::write(repo.path().join("tracked.txt"), "v2\n").expect("modify tracked");
    std::fs::write(repo.path().join("untracked.txt"), "new\n").expect("write untracked");
    repo
}

fn run_mcp(cwd: &Path, calls: &str) -> Output {
    let body = format!(
        concat!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"protocolVersion":"2025-11-25","capabilities":{{}},"clientInfo":{{"name":"test","version":"0"}}}}}}"#,
            "\n",
            r#"{{"jsonrpc":"2.0","method":"notifications/initialized"}}"#,
            "\n",
            "{}\n"
        ),
        calls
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

fn status_tool_entry(cwd: &Path) -> Value {
    let output = run_mcp(cwd, r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let list = frames(&output);
    let tools = list[1]["result"]["tools"].as_array().expect("tools array");
    tools
        .iter()
        .find(|tool| tool["name"] == "libra_status")
        .cloned()
        .expect("libra_status must be registered in tools/list")
}

fn cli_status_data(cwd: &Path) -> Value {
    let output = run_libra(cwd, &["--json", "status"]);
    let envelope: Value =
        serde_json::from_slice(&output.stdout).expect("libra --json status output");
    envelope["data"].clone()
}

fn create_large_untracked_repo(count: usize) -> tempfile::TempDir {
    let repo = init_repo();
    for i in 0..count {
        std::fs::write(repo.path().join(format!("u{i:05}.txt")), b"")
            .expect("create untracked file");
    }
    repo
}

#[test]
fn status_tool_annotations() {
    let repo = init_repo();
    let tool = status_tool_entry(repo.path());
    assert_eq!(
        tool["annotations"],
        json!({
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true
        })
    );
}

#[test]
fn status_tool_input_schema() {
    let repo = init_repo();
    let tool = status_tool_entry(repo.path());
    assert_eq!(
        tool["inputSchema"],
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    );
}

#[test]
fn status_tool_matches_status_json() {
    let repo = init_committed_repo();
    let expected = cli_status_data(repo.path());
    let output = run_mcp(
        repo.path(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["status"], expected);
}

#[test]
fn status_text_mirrors_structured() {
    let repo = init_committed_repo();
    let output = run_mcp(
        repo.path(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let text = result["content"][0]["text"]
        .as_str()
        .expect("content[0].text string");
    let decoded: Value = serde_json::from_str(text).expect("content[0].text must be valid JSON");
    assert_eq!(decoded, result["structuredContent"]);
}

#[test]
fn status_extra_argument_is_tool_error() {
    let repo = init_repo();
    let output = run_mcp(
        repo.path(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{"unexpected":true}}}"#,
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], true, "expected tool error: {result}");
    assert_eq!(
        result["structuredContent"]["stable_code"], "LBR-AGENT-027",
        "unexpected error code: {result}"
    );
}

#[test]
fn status_tool_works_on_unborn_head() {
    let repo = init_repo();
    let expected = cli_status_data(repo.path());
    let output = run_mcp(
        repo.path(),
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["status"], expected);
}

#[test]
fn status_concurrent_large_repo_succeeds() {
    let repo = create_large_untracked_repo(20_000);
    let calls = [2, 3, 4, 5]
        .iter()
        .map(|id| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"libra_status","arguments":{{}}}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let output = run_mcp(repo.path(), &calls);
    let all = frames(&output);
    for id in 2..=5 {
        let frame = all
            .iter()
            .find(|f| f["id"] == id)
            .unwrap_or_else(|| panic!("missing response for id {id}"));
        assert_eq!(
            frame["result"]["isError"], false,
            "concurrent libra_status id={id} failed: {frame}"
        );
        let untracked = frame["result"]["structuredContent"]["status"]["untracked"]
            .as_array()
            .expect("untracked array");
        assert!(
            untracked.len() <= 1000,
            "untracked array exceeded 1000 bound: {}",
            untracked.len()
        );
        assert!(
            frame["result"]["structuredContent"]["status"]
                .get("omitted_count")
                .is_some(),
            "20k untracked repo must record omitted_count"
        );
    }
}

#[test]
fn status_concurrent_large_repo_response_bounded() {
    let repo = create_large_untracked_repo(20_000);
    let calls = [2, 3, 4, 5]
        .iter()
        .map(|id| {
            format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"libra_status","arguments":{{}}}}}}"#
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let output = run_mcp(repo.path(), &calls);
    let stdout = String::from_utf8(output.stdout).expect("stdout utf-8");
    let mut checked = 0usize;
    for line in stdout.lines().filter(|line| !line.is_empty()) {
        let parsed: Value = serde_json::from_str(line).expect("valid json");
        if parsed["id"]
            .as_i64()
            .is_some_and(|id| (2..=5).contains(&id))
        {
            assert_eq!(
                parsed["result"]["isError"], false,
                "unexpected error: {line}"
            );
            assert!(
                line.len() <= 262_144,
                "response line {} exceeded 262144 bytes: {} bytes",
                parsed["id"],
                line.len()
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 4, "expected 4 status response lines");
}
