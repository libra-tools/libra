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

// ---------------------------------------------------------------------------
// MC-25: `libra_status` snapshot identity fields (zero object writes)
// ---------------------------------------------------------------------------

fn run_mcp_with_env(cwd: &Path, extra_env: &[(&str, &str)], calls: &str) -> Output {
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
    let mut cmd = isolated_command(&["agent", "mcp", "--stdio"], cwd);
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    let mut child = cmd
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

fn status_call_structured(cwd: &Path) -> Value {
    let output = run_mcp(
        cwd,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    result["structuredContent"].clone()
}

fn collect_object_store_files(repo: &Path) -> std::collections::BTreeSet<std::path::PathBuf> {
    let mut files = std::collections::BTreeSet::new();
    let objects_dir = repo.join(".libra").join("objects");
    let mut stack = vec![objects_dir];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                files.insert(path);
            }
        }
    }
    files
}

fn wait_for_marker(path: &Path) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !path.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for pause marker {}",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[test]
fn status_head_matches_rev_parse() {
    let repo = init_committed_repo();
    let rev = String::from_utf8(run_libra(repo.path(), &["rev-parse", "HEAD"]).stdout)
        .expect("utf-8 rev-parse")
        .trim()
        .to_string();
    let structured = status_call_structured(repo.path());
    assert_eq!(structured["head"].as_str(), Some(rev.as_str()));
}

#[test]
fn status_head_ref_matches_symbolic_ref() {
    let repo = init_committed_repo();
    let sym =
        String::from_utf8(run_libra(repo.path(), &["symbolic-ref", "--short", "HEAD"]).stdout)
            .expect("utf-8 symbolic-ref")
            .trim()
            .to_string();
    let structured = status_call_structured(repo.path());
    assert_eq!(structured["head_ref"].as_str(), Some(sym.as_str()));
}

#[test]
fn status_detached_head_ref_is_null() {
    let repo = init_repo();
    run_libra(repo.path(), &["config", "user.name", "Test User"]);
    run_libra(repo.path(), &["config", "user.email", "test@example.com"]);
    std::fs::write(repo.path().join("tracked.txt"), "v1\n").expect("write tracked");
    run_libra(repo.path(), &["add", ".libraignore", "tracked.txt"]);
    run_libra(repo.path(), &["commit", "-m", "initial commit"]);
    run_libra(repo.path(), &["switch", "--detach", "HEAD"]);
    let structured = status_call_structured(repo.path());
    assert!(
        structured["head_ref"].is_null(),
        "detached HEAD must report head_ref = null, got: {structured}"
    );
    assert!(
        structured["head"].is_string(),
        "detached HEAD must still report commit OID: {structured}"
    );
}

#[test]
fn status_reports_index_tree() {
    let repo = init_committed_repo();
    let structured = status_call_structured(repo.path());
    let written = String::from_utf8(run_libra(repo.path(), &["write-tree"]).stdout)
        .expect("utf-8 write-tree")
        .trim()
        .to_string();
    assert_eq!(structured["index_tree"].as_str(), Some(written.as_str()));
}

#[test]
fn status_index_tree_skips_intent_to_add() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("new.txt"), "intent content\n").expect("write new.txt");
    run_libra(repo.path(), &["add", "-N", "new.txt"]);
    let structured = status_call_structured(repo.path());
    let written = String::from_utf8(run_libra(repo.path(), &["write-tree"]).stdout)
        .expect("utf-8 write-tree")
        .trim()
        .to_string();
    assert_eq!(structured["index_tree"].as_str(), Some(written.as_str()));
}

#[test]
fn status_writes_no_objects() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("fresh.txt"), "fresh staged content\n").expect("write fresh");
    run_libra(repo.path(), &["add", "fresh.txt"]);
    let before = collect_object_store_files(repo.path());
    let _structured = status_call_structured(repo.path());
    let after = collect_object_store_files(repo.path());
    assert_eq!(
        before, after,
        "libra_status must not write any loose or packed objects"
    );
}

#[test]
fn status_unborn_head_is_null() {
    let repo = init_repo();
    let structured = status_call_structured(repo.path());
    assert!(
        structured["head"].is_null(),
        "unborn HEAD must report head = null, got: {structured}"
    );
}

#[test]
fn status_unborn_head_ref_is_branch() {
    let repo = init_repo();
    let sym =
        String::from_utf8(run_libra(repo.path(), &["symbolic-ref", "--short", "HEAD"]).stdout)
            .expect("utf-8 symbolic-ref")
            .trim()
            .to_string();
    let structured = status_call_structured(repo.path());
    assert_eq!(structured["head_ref"].as_str(), Some(sym.as_str()));
}

// ---------------------------------------------------------------------------
// MC-26: `libra_status` `staged_changes` & `head_index_unchanged`
// ---------------------------------------------------------------------------

#[test]
fn status_staged_changes_match_tree_diff() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("del.txt"), "to delete\n").expect("write del");
    std::fs::write(repo.path().join("mod.txt"), "before\n").expect("write mod");
    run_libra(repo.path(), &["add", "del.txt", "mod.txt"]);
    run_libra(repo.path(), &["commit", "-m", "second"]);

    // Stage one add, one modify, one delete.
    std::fs::write(repo.path().join("added.txt"), "added\n").expect("write added");
    std::fs::write(repo.path().join("mod.txt"), "after\n").expect("modify mod");
    run_libra(repo.path(), &["add", "added.txt", "mod.txt"]);
    run_libra(repo.path(), &["rm", "--cached", "del.txt"]);

    let structured = status_call_structured(repo.path());
    let head = structured["head"].as_str().expect("head oid");
    let index_tree = structured["index_tree"].as_str().expect("index_tree oid");
    let written = String::from_utf8(run_libra(repo.path(), &["write-tree"]).stdout)
        .expect("utf-8 write-tree")
        .trim()
        .to_string();
    assert_eq!(index_tree, written);

    let dt_out = run_libra(repo.path(), &["--json", "diff-tree", head, index_tree]);
    let dt_json: Value = serde_json::from_slice(&dt_out.stdout).expect("parse diff-tree json");
    let mut expected: Vec<Value> = dt_json["data"]["files"]
        .as_array()
        .expect("diff-tree files")
        .iter()
        .map(|entry| {
            let status = match entry["status"].as_str().expect("status") {
                "added" => "A",
                "modified" => "M",
                "deleted" => "D",
                other => panic!("unexpected diff-tree status: {other}"),
            };
            json!({
                "path": entry["path"].as_str().expect("path"),
                "status": status,
            })
        })
        .collect();
    expected.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));

    assert_eq!(structured["staged_changes"], Value::Array(expected));
}

#[test]
fn status_snapshot_ignores_concurrent_add() {
    let repo = init_committed_repo();
    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let mcp_handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_MCP_TEST_STATUS_AFTER_INDEX_READY_FILE", &ready_str),
                ("LIBRA_MCP_TEST_STATUS_AFTER_INDEX_GO_FILE", &go_str),
            ],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("new.txt"), "concurrent\n").expect("write new.txt");
    run_libra(repo.path(), &["add", "new.txt"]);
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = mcp_handle.join().expect("join mcp thread");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let staged = result["structuredContent"]["staged_changes"]
        .as_array()
        .expect("staged_changes array");
    assert!(
        !staged.iter().any(|entry| entry["path"] == "new.txt"),
        "snapshot staged_changes must not include concurrently added new.txt: {staged:?}"
    );
}

#[test]
fn status_intent_to_add_new_path_not_staged() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("new.txt"), "intent\n").expect("write new.txt");
    run_libra(repo.path(), &["add", "-N", "new.txt"]);
    let structured = status_call_structured(repo.path());
    let staged = structured["staged_changes"]
        .as_array()
        .expect("staged_changes array");
    assert!(
        !staged.iter().any(|entry| entry["path"] == "new.txt"),
        "intent-to-add new.txt must not appear in staged_changes: {staged:?}"
    );
}

#[test]
fn status_intent_to_add_tracked_path_is_deleted() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("f"), "tracked content\n").expect("write f");
    run_libra(repo.path(), &["add", "f"]);
    run_libra(repo.path(), &["commit", "-m", "add f"]);

    run_libra(repo.path(), &["rm", "--cached", "f"]);
    run_libra(repo.path(), &["add", "-N", "f"]);
    let structured = status_call_structured(repo.path());
    let staged = structured["staged_changes"]
        .as_array()
        .expect("staged_changes array");
    assert!(
        staged
            .iter()
            .any(|entry| entry == &json!({"path": "f", "status": "D"})),
        "expected {{\"path\":\"f\",\"status\":\"D\"}} in staged_changes, got: {staged:?}"
    );
}

#[test]
fn status_mode_only_change_is_modified() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("script.sh"), "#!/bin/sh\necho hi\n").expect("write script");
    run_libra(repo.path(), &["add", "script.sh"]);
    run_libra(repo.path(), &["commit", "-m", "add script"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(
            repo.path().join("script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod +x");
        run_libra(repo.path(), &["add", "script.sh"]);
    }
    #[cfg(not(unix))]
    {
        run_libra(repo.path(), &["add", "--chmod=+x", "script.sh"]);
    }

    let structured = status_call_structured(repo.path());
    let staged = structured["staged_changes"]
        .as_array()
        .expect("staged_changes array");
    assert!(
        staged
            .iter()
            .any(|entry| entry == &json!({"path": "script.sh", "status": "M"})),
        "mode-only staged change must report status M, got: {staged:?}"
    );
}

#[test]
fn status_unborn_staged_file_is_added() {
    let repo = init_repo();
    std::fs::write(repo.path().join("a.txt"), "hello\n").expect("write a.txt");
    run_libra(repo.path(), &["add", "a.txt"]);
    let structured = status_call_structured(repo.path());
    assert_eq!(
        structured["staged_changes"],
        json!([{"path": "a.txt", "status": "A"}])
    );
}

#[test]
fn status_inconsistent_when_add_between_snapshot_and_summary() {
    let repo = init_committed_repo();
    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let mcp_handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_READY_FILE",
                    &ready_str,
                ),
                ("LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_GO_FILE", &go_str),
            ],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("new.txt"), "added in gap\n").expect("write new.txt");
    run_libra(repo.path(), &["add", "new.txt"]);
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = mcp_handle.join().expect("join mcp thread");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(
        result["structuredContent"]["head_index_unchanged"], false,
        "concurrent add between snapshot and summary must set head_index_unchanged=false: {result}"
    );
}

#[test]
fn status_head_index_unchanged_ignores_worktree_only_change() {
    let repo = init_committed_repo();
    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let mcp_handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                (
                    "LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_READY_FILE",
                    &ready_str,
                ),
                ("LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_GO_FILE", &go_str),
            ],
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"libra_status","arguments":{}}}"#,
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("tracked.txt"), "worktree only edit\n")
        .expect("modify worktree only");
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = mcp_handle.join().expect("join mcp thread");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(
        result["structuredContent"]["head_index_unchanged"], true,
        "worktree-only change without add must keep head_index_unchanged=true: {result}"
    );
}
