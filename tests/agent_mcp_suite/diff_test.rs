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

// ---------------------------------------------------------------------------
// MC-27: `libra_diff` staged snapshot identity binding
// ---------------------------------------------------------------------------

fn run_mcp_with_env(cwd: &Path, extra_env: &[(&str, &str)], call: &str) -> Output {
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
fn diff_staged_reports_index_tree() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("tracked.txt"), "line-1\nstaged-v2\n").expect("write tracked");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let written = String::from_utf8(run_libra(repo.path(), &["write-tree"]).stdout)
        .expect("utf-8 write-tree")
        .trim()
        .to_string();
    assert_eq!(
        result["structuredContent"]["index_tree"].as_str(),
        Some(written.as_str())
    );
}

#[test]
fn diff_staged_reports_head_ref() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("tracked.txt"), "line-1\nstaged-v2\n").expect("write tracked");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let sym =
        String::from_utf8(run_libra(repo.path(), &["symbolic-ref", "--short", "HEAD"]).stdout)
            .expect("utf-8 symbolic-ref")
            .trim()
            .to_string();
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(
        result["structuredContent"]["head_ref"].as_str(),
        Some(sym.as_str())
    );
}

#[test]
fn diff_staged_snapshot_ignores_concurrent_add() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("tracked.txt"), "line-1\ninitial-staged\n")
        .expect("write tracked");
    run_libra(repo.path(), &["add", "tracked.txt"]);

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_READY_FILE", &ready_str),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_GO_FILE", &go_str),
            ],
            &diff_call(json!({"mode": "staged"})),
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("new.txt"), "concurrent file\n").expect("write new.txt");
    run_libra(repo.path(), &["add", "new.txt"]);
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = handle.join().expect("join mcp");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    assert!(
        !files.iter().any(|entry| entry["path"] == "new.txt"),
        "staged diff snapshot must not contain concurrently added new.txt: {files:?}"
    );
}

#[test]
fn diff_staged_patch_ignores_concurrent_restage() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("a.txt"), "before-pause-content\n").expect("write a.txt");
    run_libra(repo.path(), &["add", "a.txt"]);

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_READY_FILE", &ready_str),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_GO_FILE", &go_str),
            ],
            &diff_call(json!({"mode": "staged"})),
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("a.txt"), "after-pause-restaged\n").expect("rewrite a.txt");
    run_libra(repo.path(), &["add", "a.txt"]);
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = handle.join().expect("join mcp");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    let a = files
        .iter()
        .find(|entry| entry["path"] == "a.txt")
        .expect("a.txt entry");
    let patch = a["patch"].as_str().expect("patch text");
    assert!(
        patch.contains("+before-pause-content"),
        "patch must match pre-pause staged blob: {patch}"
    );
    assert!(
        !patch.contains("after-pause-restaged"),
        "patch must not contain post-pause restaged blob: {patch}"
    );
}

#[test]
fn diff_staged_tree_ignores_concurrent_restage() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("a.txt"), "before-pause-content\n").expect("write a.txt");
    run_libra(repo.path(), &["add", "a.txt"]);
    let expected_tree = String::from_utf8(run_libra(repo.path(), &["write-tree"]).stdout)
        .expect("utf-8 write-tree")
        .trim()
        .to_string();

    let pause_dir = tempfile::tempdir().expect("pause dir");
    let ready = pause_dir.path().join("ready");
    let go = pause_dir.path().join("go");
    let ready_str = ready.display().to_string();
    let go_str = go.display().to_string();

    let repo_path = repo.path().to_path_buf();
    let handle = std::thread::spawn(move || {
        run_mcp_with_env(
            &repo_path,
            &[
                ("LIBRA_TEST", "1"),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_READY_FILE", &ready_str),
                ("LIBRA_MCP_TEST_DIFF_AFTER_INDEX_GO_FILE", &go_str),
            ],
            &diff_call(json!({"mode": "staged"})),
        )
    });

    wait_for_marker(&ready);
    std::fs::write(repo.path().join("a.txt"), "after-pause-restaged\n").expect("rewrite a.txt");
    run_libra(repo.path(), &["add", "a.txt"]);
    std::fs::write(&go, b"go\n").expect("release pause");

    let output = handle.join().expect("join mcp");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(
        result["structuredContent"]["index_tree"].as_str(),
        Some(expected_tree.as_str())
    );
}

#[test]
fn diff_staged_writes_no_objects() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("fresh.txt"), "fresh staged\n").expect("write fresh");
    run_libra(repo.path(), &["add", "fresh.txt"]);
    let before = collect_object_store_files(repo.path());
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let after = collect_object_store_files(repo.path());
    assert_eq!(
        before, after,
        "staged libra_diff must not write loose or packed objects"
    );
}

#[test]
fn diff_staged_snapshot_applies_size_bound() {
    let repo = init_committed_repo();
    let two_mib = "x".repeat(2 * 1024 * 1024);
    std::fs::write(repo.path().join("huge.txt"), two_mib).expect("write 2 MiB file");
    run_libra(repo.path(), &["add", "huge.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    let huge = files
        .iter()
        .find(|entry| entry["path"] == "huge.txt")
        .expect("huge.txt entry");
    assert_eq!(
        huge["patch_omitted"], true,
        "2 MiB blob must omit patch: {huge}"
    );
    assert_eq!(huge["omitted_reason"], "too_large");
}

#[test]
fn diff_staged_snapshot_disables_renames() {
    let repo = init_committed_repo();
    run_libra(repo.path(), &["config", "diff.renames", "true"]);
    let body = "identical line for rename detection\n".repeat(40);
    std::fs::write(repo.path().join("old_name.txt"), &body).expect("write old_name");
    run_libra(repo.path(), &["add", "old_name.txt"]);
    run_libra(repo.path(), &["commit", "-m", "add old_name"]);

    std::fs::remove_file(repo.path().join("old_name.txt")).expect("remove old_name");
    std::fs::write(repo.path().join("new_name.txt"), &body).expect("write new_name");
    run_libra(repo.path(), &["rm", "--cached", "old_name.txt"]);
    run_libra(repo.path(), &["add", "new_name.txt"]);

    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files array");
    assert!(
        files
            .iter()
            .any(|f| f["path"] == "old_name.txt" && f["status"] == "deleted"),
        "expected deleted entry for old_name.txt: {files:?}"
    );
    assert!(
        files
            .iter()
            .any(|f| f["path"] == "new_name.txt" && f["status"] == "added"),
        "expected added entry for new_name.txt: {files:?}"
    );
    assert!(
        !files
            .iter()
            .any(|f| f["status"] == "renamed" || !f["rename_from"].is_null()),
        "staged diff snapshot must not emit rename entries: {files:?}"
    );
}

// ---------------------------------------------------------------------------
// MC-30: `libra_diff` staged `review_complete` flag
// ---------------------------------------------------------------------------

#[test]
fn review_complete_true_for_full_clean_patch() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("tracked.txt"), "line-1\nclean change\n")
        .expect("modify tracked");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["review_complete"], true);
}

#[test]
fn review_complete_false_when_redacted() {
    let repo = init_committed_repo();
    let secret = format!("{}_{}", "ghp", "abcdefghijklmnopqrstuvwxyz0123456789");
    std::fs::write(
        repo.path().join("tracked.txt"),
        format!("line-1\ntoken={secret}\n"),
    )
    .expect("write secret");
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let stdout = String::from_utf8(output.stdout.clone()).expect("utf-8");
    assert!(!stdout.contains(&secret), "secret leaked");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_with_path_filter() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("a.txt"), "a\n").expect("write a");
    std::fs::write(repo.path().join("b.txt"), "b\n").expect("write b");
    run_libra(repo.path(), &["add", "a.txt", "b.txt"]);
    let output = run_mcp(
        repo.path(),
        &diff_call(json!({"mode": "staged", "paths": ["a.txt"]})),
    );
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_when_patch_omitted() {
    let repo = init_committed_repo();
    // Create two staged files whose patches together exceed the 128 KiB
    // per-call patch budget in vcs.rs so the second file sets patch_omitted=true.
    let mut part = String::with_capacity(80 * 1024);
    for i in 0..900 {
        part.push_str(&format!(
            "line-{i:04}-0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        ));
    }
    std::fs::write(repo.path().join("a.txt"), &part).expect("write a");
    std::fs::write(repo.path().join("b.txt"), &part).expect("write b");
    run_libra(repo.path(), &["add", "a.txt", "b.txt"]);

    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files");
    assert!(
        files.iter().any(|f| f["patch_omitted"] == true),
        "expected at least one file with patch_omitted=true: {result}"
    );
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_over_file_limit() {
    let repo = init_committed_repo();
    let dir = repo.path().join("many");
    std::fs::create_dir_all(&dir).expect("create many dir");
    for i in 0..1_005 {
        std::fs::write(dir.join(format!("f{i:04}.txt")), "x\n").expect("write file");
    }
    run_libra(repo.path(), &["add", "many"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert!(
        result["structuredContent"]["files_omitted"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "expected files_omitted > 0 for 1005 staged files: {result}"
    );
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_for_binary() {
    let repo = init_committed_repo();
    std::fs::write(repo.path().join("bin.dat"), b"\x00\x01\x02binary\x00").expect("write bin");
    run_libra(repo.path(), &["add", "bin.dat"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    let files = result["structuredContent"]["files"]
        .as_array()
        .expect("files");
    assert!(
        files
            .iter()
            .any(|f| f["path"] == "bin.dat" && f["binary"] == true),
        "expected binary=true for bin.dat: {files:?}"
    );
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_when_truncated() {
    let repo = repo_with_over_256kib_change();
    run_libra(repo.path(), &["add", "tracked.txt"]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["truncated"], true);
    assert_eq!(result["structuredContent"]["review_complete"], false);
}

#[test]
fn review_complete_false_when_envelope_redacts_path() {
    let repo = init_committed_repo();
    let secret_name = format!("{}_{}.txt", "ghp", "abcdefghijklmnopqrstuvwxyz0123456789");
    // Patch body has no secret; only the file path contains the fixture secret.
    std::fs::write(repo.path().join(&secret_name), "plain body\n").expect("write secret path");
    run_libra(repo.path(), &["add", &secret_name]);
    let output = run_mcp(repo.path(), &diff_call(json!({"mode": "staged"})));
    let stdout = String::from_utf8(output.stdout.clone()).expect("utf-8");
    assert!(!stdout.contains(&secret_name), "secret filename leaked");
    let result = &frames(&output)[1]["result"];
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    assert_eq!(result["structuredContent"]["review_complete"], false);
}
