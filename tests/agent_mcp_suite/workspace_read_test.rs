//! `libra_workspace_list` and `libra_workspace_show` MCP read tool gates
//! (plan-20261019 MC-10, AC-3..7).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use libra::internal::ai::mcp_server::session::seed_workspace_record_for_fixture;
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

fn init_repo() -> tempfile::TempDir {
    let repo = tempfile::tempdir().expect("tempdir");
    let out = isolated_command(&["init", "-b", "main"], repo.path())
        .output()
        .expect("init");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    repo
}

fn run_mcp(cwd: &Path, calls: &[Value]) -> Vec<Value> {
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
    let mut child = isolated_command(&["agent", "mcp", "--stdio"], cwd)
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
        .expect("write");
    let output: Output = child.wait_with_output().expect("wait");
    assert!(
        output.status.success(),
        "mcp failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8 stdout")
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).expect("json frame"))
        .collect()
}

fn seed_three_workspaces(repo: &Path) {
    let storage = repo.join(".libra");
    for (idx, released) in [(1, false), (2, false), (3, true)] {
        let dir = repo.join(format!("ws-dir-{idx}"));
        fs::create_dir_all(&dir).expect("ws dir");
        let canonical = fs::canonicalize(&dir).expect("canonical ws dir");
        seed_workspace_record_for_fixture(
            &storage,
            &format!("ws-mc10-{idx:03}"),
            &canonical,
            &format!("wt-mc10-{idx:03}"),
            released,
            Some("mcp:mcp~reader"),
            Some(600_000),
        )
        .expect("seed workspace");
    }
}

#[test]
fn workspace_list_matches_cli() {
    let repo = init_repo();
    seed_three_workspaces(repo.path());

    let cli = isolated_command(
        &["--json", "agent", "workspace", "list", "--state", "active"],
        repo.path(),
    )
    .output()
    .expect("cli workspace list");
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli.stdout).expect("cli json");

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_workspace_list",
                "arguments": {"state": "active"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"], cli_json["data"]);
}

#[test]
fn workspace_list_cursor_paging() {
    let repo = init_repo();
    seed_three_workspaces(repo.path());

    let page1_frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_workspace_list",
                "arguments": {"limit": 2}
            }
        })],
    );
    let page1 = &page1_frames[1]["result"];
    assert_eq!(page1["isError"], false, "{page1}");
    let cursor = page1["structuredContent"]["next_cursor"]
        .as_str()
        .expect("next_cursor present")
        .to_string();

    let page2_frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_workspace_list",
                "arguments": {"limit": 2, "cursor": cursor}
            }
        })],
    );
    let page2 = &page2_frames[1]["result"];
    assert_eq!(page2["isError"], false, "{page2}");

    let cli_page2 = isolated_command(
        &[
            "--json",
            "agent",
            "workspace",
            "list",
            "--limit",
            "2",
            "--cursor",
            &cursor,
        ],
        repo.path(),
    )
    .output()
    .expect("cli workspace list page 2");
    assert!(
        cli_page2.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_page2.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli_page2.stdout).expect("cli page2 json");
    assert_eq!(page2["structuredContent"], cli_json["data"]);
}

#[test]
fn workspace_show_missing_matches_cli_error() {
    let repo = init_repo();

    let cli = isolated_command(
        &[
            "--json",
            "agent",
            "workspace",
            "show",
            "missing-workspace-id",
        ],
        repo.path(),
    )
    .output()
    .expect("cli workspace show missing");
    assert!(!cli.status.success());
    let cli_err: Value = serde_json::from_slice(&cli.stderr)
        .or_else(|_| serde_json::from_slice(&cli.stdout))
        .expect("parse cli error json");
    let cli_code = cli_err["error_code"]
        .as_str()
        .or_else(|| cli_err["code"].as_str())
        .expect("cli stable error code");

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_workspace_show",
                "arguments": {"workspace_id": "missing-workspace-id"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["stable_code"], cli_code);
}

#[test]
fn workspace_list_is_read_only() {
    let repo = init_repo();
    let frames = run_mcp(
        repo.path(),
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tool = tools
        .iter()
        .find(|t| t["name"] == "libra_workspace_list")
        .expect("libra_workspace_list registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[test]
fn workspace_show_is_read_only() {
    let repo = init_repo();
    let frames = run_mcp(
        repo.path(),
        &[json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})],
    );
    let tools = frames[1]["result"]["tools"]
        .as_array()
        .expect("tools array");
    let tool = tools
        .iter()
        .find(|t| t["name"] == "libra_workspace_show")
        .expect("libra_workspace_show registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[cfg(feature = "storage-redb")]
#[test]
fn redb_workspace_bounded_pagination_states_cursor_and_sqlite_parity() {
    let init_with_backend = |backend: &str| {
        let repo = tempfile::tempdir().expect("tempdir");
        let out = isolated_command(&["init", "-b", "main"], repo.path())
            .env("LIBRA_STORAGE_BACKEND", backend)
            .output()
            .expect("init");
        assert!(
            out.status.success(),
            "init {backend} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        repo
    };

    let fixtures = [
        ("ws-pag-01", false),
        ("ws-pag-02", true),
        ("ws-pag-03", false),
        ("ws-pag-04", false),
        ("ws-pag-05", true),
        ("ws-pag-06", false),
        ("ws-pag-07", true),
    ];

    let seed = |repo: &Path| {
        let storage = repo.join(".libra");
        for (ws_id, released) in &fixtures {
            let dir = repo.join(ws_id);
            fs::create_dir_all(&dir).expect("ws dir");
            let canonical = fs::canonicalize(&dir).expect("canonical ws dir");
            seed_workspace_record_for_fixture(
                &storage,
                ws_id,
                &canonical,
                &format!("wt-{ws_id}"),
                *released,
                Some("mcp:mcp~reader"),
                Some(600_000),
            )
            .expect("seed workspace");
        }
    };

    let walk_pages = |repo_path: &Path, state: Option<&str>, limit: u64| {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = json!({"limit": limit});
            if let Some(st) = state {
                args["state"] = json!(st);
            }
            if let Some(ref c) = cursor {
                args["cursor"] = json!(c);
            }
            let frames = run_mcp(
                repo_path,
                &[json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "libra_workspace_list",
                        "arguments": args
                    }
                })],
            );
            let res = &frames[1]["result"];
            assert_eq!(res["isError"], false, "{res}");
            let sc = res["structuredContent"].clone();
            let next = sc["next_cursor"].as_str().map(ToString::to_string);
            pages.push(sc);
            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        pages
    };

    let extract_ids = |pages: &[Value]| -> Vec<(Vec<String>, Option<String>)> {
        pages
            .iter()
            .map(|p| {
                let ids = p["workspaces"]
                    .as_array()
                    .expect("workspaces")
                    .iter()
                    .map(|w| w["workspace_id"].as_str().expect("id").to_string())
                    .collect();
                let next = p["next_cursor"].as_str().map(ToString::to_string);
                (ids, next)
            })
            .collect()
    };

    let redb_repo = init_with_backend("redb");
    seed(redb_repo.path());

    let redb_all = walk_pages(redb_repo.path(), None, 2);
    assert_eq!(
        extract_ids(&redb_all),
        vec![
            (
                vec!["ws-pag-01".into(), "ws-pag-02".into()],
                Some("ws-pag-02".into())
            ),
            (
                vec!["ws-pag-03".into(), "ws-pag-04".into()],
                Some("ws-pag-04".into())
            ),
            (
                vec!["ws-pag-05".into(), "ws-pag-06".into()],
                Some("ws-pag-06".into())
            ),
            (vec!["ws-pag-07".into()], None),
        ]
    );

    let redb_active = walk_pages(redb_repo.path(), Some("active"), 2);
    assert_eq!(
        extract_ids(&redb_active),
        vec![
            (
                vec!["ws-pag-01".into(), "ws-pag-03".into()],
                Some("ws-pag-03".into())
            ),
            (vec!["ws-pag-04".into(), "ws-pag-06".into()], None),
        ]
    );

    let redb_released = walk_pages(redb_repo.path(), Some("released"), 2);
    assert_eq!(
        extract_ids(&redb_released),
        vec![
            (
                vec!["ws-pag-02".into(), "ws-pag-05".into()],
                Some("ws-pag-05".into())
            ),
            (vec!["ws-pag-07".into()], None),
        ]
    );

    #[cfg(feature = "storage-sqlite")]
    {
        let sqlite_repo = init_with_backend("sqlite");
        seed(sqlite_repo.path());
        assert_eq!(
            extract_ids(&redb_all),
            extract_ids(&walk_pages(sqlite_repo.path(), None, 2)),
            "unfiltered workspace page parity"
        );
        assert_eq!(
            extract_ids(&redb_active),
            extract_ids(&walk_pages(sqlite_repo.path(), Some("active"), 2)),
            "active workspace page parity"
        );
        assert_eq!(
            extract_ids(&redb_released),
            extract_ids(&walk_pages(sqlite_repo.path(), Some("released"), 2)),
            "released workspace page parity"
        );
    }
}
