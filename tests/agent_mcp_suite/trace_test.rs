//! `libra_trace_session_list` and `libra_trace_session_show` MCP read tool gates
//! (plan-20261019 MC-12, AC-3..12).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

const TRANSCRIPT_MARKER: &str = "MC12_TRANSCRIPT_BODY_SENTINEL_NEVER_EXPOSED_7719";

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

async fn seed_sessions(repo: &Path, count: usize) {
    let storage = repo.join(".libra");
    // Write an on-disk fixture transcript file containing the sentinel marker.
    let transcript_file = repo.join("fixture-transcript.jsonl");
    fs::write(
        &transcript_file,
        format!("{{\"role\":\"user\",\"content\":\"{TRANSCRIPT_MARKER}\"}}\n"),
    )
    .expect("write fixture transcript");
    let metadata_json = json!({
        "transcript_path": transcript_file.to_string_lossy(),
        "note": "catalog metadata only"
    })
    .to_string();

    match libra::storage::runtime::detect_repo_backend(&storage).expect("detect backend") {
        libra::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                use libra::storage::{
                    AgentSessionRecord, CaptureAgentKind, CaptureScopeState, CaptureSessionState,
                    opener::RedbRepairContext,
                };
                let store = libra::storage::runtime::open_capture_store_read_write(
                    &storage,
                    RedbRepairContext::WriteCommand,
                )
                .await
                .expect("open redb capture store");
                for i in 0..count {
                    store
                        .upsert_session(&AgentSessionRecord {
                            session_id: format!("sess-mc12-{i:03}"),
                            agent_kind: if i % 2 == 0 {
                                CaptureAgentKind::Cursor
                            } else {
                                CaptureAgentKind::Gemini
                            },
                            provider_session_id: format!("prov-mc12-{i:03}"),
                            thread_id: None,
                            state: CaptureSessionState::Stopped,
                            working_dir: repo.to_string_lossy().into_owned(),
                            worktree_id: None,
                            parent_commit: None,
                            parent_session_id: None,
                            metadata_json: metadata_json.clone(),
                            redaction_report: "{}".to_string(),
                            started_at: 1_700_000_000 + (i as i64 * 10),
                            last_event_at: 1_700_000_005 + (i as i64 * 10),
                            stopped_at: Some(1_700_000_009 + (i as i64 * 10)),
                            schema_version: 1,
                            sync_revision: 1,
                            repo_id: None,
                            workspace_id: None,
                            workspace_fence: None,
                            scope_state: CaptureScopeState::LegacyUnknown,
                        })
                        .await
                        .expect("upsert redb session");
                }
            }
        }
        libra::storage::StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use sea_orm::{ConnectionTrait, Statement};
                let conn = libra::internal::ai::capture::store::open(
                    &storage,
                    libra::internal::ai::capture::store::COMMAND_BUSY_TIMEOUT,
                )
                .await
                .expect("open capture.db");
                let backend = conn.get_database_backend();
                for i in 0..count {
                    let kind = if i % 2 == 0 { "cursor" } else { "gemini" };
                    let started = 1_700_000_000i64 + (i as i64 * 10);
                    conn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO agent_session (
                            session_id, agent_kind, provider_session_id, state, working_dir,
                            metadata_json, redaction_report, started_at, last_event_at, stopped_at
                         ) VALUES (?, ?, ?, 'stopped', ?, ?, '{}', ?, ?, ?)",
                        [
                            format!("sess-mc12-{i:03}").into(),
                            kind.into(),
                            format!("prov-mc12-{i:03}").into(),
                            repo.to_string_lossy().into_owned().into(),
                            metadata_json.clone().into(),
                            started.into(),
                            (started + 5).into(),
                            (started + 9).into(),
                        ],
                    ))
                    .await
                    .expect("insert sqlite session");
                }
            }
        }
    }
}

#[tokio::test]
async fn trace_session_list_matches_cli() {
    let repo = init_repo();
    seed_sessions(repo.path(), 4).await;

    let cli = isolated_command(
        &[
            "--json", "agent", "session", "list", "--agent", "cursor", "--state", "stopped",
        ],
        repo.path(),
    )
    .output()
    .expect("cli session list");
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
                "name": "libra_trace_session_list",
                "arguments": {"agent": "cursor", "state": "stopped"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"], cli_json["data"]);
}

#[tokio::test]
async fn trace_session_limit_matches_cli() {
    let repo = init_repo();
    seed_sessions(repo.path(), 3).await;

    let cli = isolated_command(
        &["--json", "agent", "session", "list", "--limit", "1000"],
        repo.path(),
    )
    .output()
    .expect("cli session list limit 1000");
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
                "name": "libra_trace_session_list",
                "arguments": {"limit": 1000}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"], cli_json["data"]);
}

#[tokio::test]
async fn trace_session_cursor_paging() {
    let repo = init_repo();
    seed_sessions(repo.path(), 4).await;

    let page1_frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_list",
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
                "name": "libra_trace_session_list",
                "arguments": {"limit": 2, "cursor": cursor}
            }
        })],
    );
    let page2 = &page2_frames[1]["result"];
    assert_eq!(page2["isError"], false, "{page2}");

    let cli_page2 = isolated_command(
        &[
            "--json", "agent", "session", "list", "--limit", "2", "--cursor", &cursor,
        ],
        repo.path(),
    )
    .output()
    .expect("cli session list page 2");
    assert!(
        cli_page2.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_page2.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli_page2.stdout).expect("cli json");
    assert_eq!(page2["structuredContent"], cli_json["data"]);
}

#[test]
fn trace_invalid_cursor_is_tool_error() {
    let repo = init_repo();
    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_list",
                "arguments": {"cursor": "not-valid-base64!!!"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["stable_code"], "LBR-AGENT-027");
}

#[test]
fn trace_session_show_missing() {
    let repo = init_repo();
    let cli = isolated_command(
        &["--json", "agent", "session", "show", "missing-session-id"],
        repo.path(),
    )
    .output()
    .expect("cli session show missing");
    assert!(!cli.status.success());
    let cli_err: Value = serde_json::from_slice(&cli.stderr)
        .or_else(|_| serde_json::from_slice(&cli.stdout))
        .expect("parse cli error json");
    let cli_code = cli_err["error_code"]
        .as_str()
        .or_else(|| cli_err["code"].as_str())
        .expect("cli error code");

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_show",
                "arguments": {"session_id": "missing-session-id"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["stable_code"], cli_code);
}

#[tokio::test]
async fn session_list_excludes_transcript_body() {
    let repo = init_repo();
    seed_sessions(repo.path(), 2).await;

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_list",
                "arguments": {}
            }
        })],
    );
    let response_text = frames[1].to_string();
    assert_eq!(frames[1]["result"]["isError"], false, "{response_text}");
    assert!(!response_text.contains(TRANSCRIPT_MARKER));
}

#[tokio::test]
async fn session_show_excludes_transcript_body() {
    let repo = init_repo();
    seed_sessions(repo.path(), 2).await;

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_show",
                "arguments": {"session_id": "sess-mc12-000"}
            }
        })],
    );
    let response_text = frames[1].to_string();
    assert_eq!(frames[1]["result"]["isError"], false, "{response_text}");
    assert!(!response_text.contains(TRANSCRIPT_MARKER));
}

#[tokio::test]
async fn trace_session_list_empty_store() {
    let repo = init_repo();
    let storage = repo.path().join(".libra");

    // Explicitly ensure no capture store / no agent_session table exists.
    let _ = fs::remove_file(storage.join("private").join("capture.db"));
    #[cfg(feature = "storage-redb")]
    if let Ok(path) = libra::storage::runtime::resolve_repo_capture_redb_path(&storage) {
        let _ = fs::remove_file(path);
    }
    #[cfg(feature = "storage-sqlite")]
    if libra::storage::runtime::detect_repo_backend(&storage).ok()
        == Some(libra::storage::StorageBackendKind::Sqlite)
    {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};
        let db_path = storage.join("libra.db");
        let mut opts = ConnectOptions::new(format!("sqlite://{}", db_path.display()));
        opts.sqlx_logging(false);
        if let Ok(conn) = Database::connect(opts).await {
            let _ = conn
                .execute_raw(Statement::from_string(
                    conn.get_database_backend(),
                    "DROP TABLE IF EXISTS agent_session",
                ))
                .await;
        }
    }

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_session_list",
                "arguments": {}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        result["structuredContent"],
        json!({"schema_version": 1, "sessions": [], "next_cursor": null})
    );
}

#[test]
fn trace_session_list_read_only() {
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
        .find(|t| t["name"] == "libra_trace_session_list")
        .expect("libra_trace_session_list registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[test]
fn trace_session_show_read_only() {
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
        .find(|t| t["name"] == "libra_trace_session_show")
        .expect("libra_trace_session_show registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_session_bounded_pagination_ties_filters_and_sqlite_parity() {
    use libra::storage::{
        AgentSessionRecord, CaptureAgentKind, CaptureScopeState, CaptureSessionState,
        opener::RedbRepairContext,
    };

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

    let redb_repo = init_with_backend("redb");
    let fixtures: Vec<(&str, CaptureAgentKind, CaptureSessionState, i64)> = vec![
        (
            "sess-z-01",
            CaptureAgentKind::ClaudeCode,
            CaptureSessionState::Stopped,
            1_700_000_500,
        ),
        (
            "sess-a-02",
            CaptureAgentKind::ClaudeCode,
            CaptureSessionState::Stopped,
            1_700_000_500,
        ),
        (
            "sess-m-03",
            CaptureAgentKind::Cursor,
            CaptureSessionState::Active,
            1_700_000_500,
        ),
        (
            "sess-b-04",
            CaptureAgentKind::ClaudeCode,
            CaptureSessionState::Active,
            1_700_000_400,
        ),
        (
            "sess-c-05",
            CaptureAgentKind::ClaudeCode,
            CaptureSessionState::Stopped,
            1_700_000_400,
        ),
        (
            "sess-d-06",
            CaptureAgentKind::Gemini,
            CaptureSessionState::Stopped,
            1_700_000_300,
        ),
        (
            "sess-e-07",
            CaptureAgentKind::ClaudeCode,
            CaptureSessionState::Stopped,
            1_700_000_200,
        ),
    ];

    {
        let store = libra::storage::runtime::open_capture_store_read_write(
            &redb_repo.path().join(".libra"),
            RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open redb capture store");
        for (id, kind, state, started_at) in &fixtures {
            store
                .upsert_session(&AgentSessionRecord {
                    session_id: (*id).to_string(),
                    agent_kind: *kind,
                    provider_session_id: format!("prov-{id}"),
                    thread_id: None,
                    state: *state,
                    working_dir: "/repo".to_string(),
                    worktree_id: None,
                    parent_commit: None,
                    parent_session_id: None,
                    metadata_json: "{}".to_string(),
                    redaction_report: "{}".to_string(),
                    started_at: *started_at,
                    last_event_at: *started_at + 5,
                    stopped_at: Some(*started_at + 9),
                    schema_version: 1,
                    sync_revision: 1,
                    repo_id: None,
                    workspace_id: None,
                    workspace_fence: None,
                    scope_state: CaptureScopeState::LegacyUnknown,
                })
                .await
                .expect("upsert redb session");
        }
    }

    let walk_pages = |repo_path: &Path, agent: Option<&str>, state: Option<&str>, limit: u64| {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = json!({"limit": limit});
            if let Some(a) = agent {
                args["agent"] = json!(a);
            }
            if let Some(s) = state {
                args["state"] = json!(s);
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
                        "name": "libra_trace_session_list",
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

    let redb_all = walk_pages(redb_repo.path(), None, None, 2);
    let all_ids: Vec<String> = redb_all
        .iter()
        .flat_map(|p| {
            p["sessions"]
                .as_array()
                .expect("sessions")
                .iter()
                .map(|s| s["session_id"].as_str().expect("id").to_string())
        })
        .collect();
    assert_eq!(
        all_ids,
        vec![
            "sess-a-02",
            "sess-m-03",
            "sess-z-01",
            "sess-b-04",
            "sess-c-05",
            "sess-d-06",
            "sess-e-07",
        ]
    );
    assert_eq!(redb_all.len(), 4);

    let redb_filtered = walk_pages(redb_repo.path(), Some("claude-code"), Some("stopped"), 2);
    let filtered_ids: Vec<String> = redb_filtered
        .iter()
        .flat_map(|p| {
            p["sessions"]
                .as_array()
                .expect("sessions")
                .iter()
                .map(|s| s["session_id"].as_str().expect("id").to_string())
        })
        .collect();
    assert_eq!(
        filtered_ids,
        vec!["sess-a-02", "sess-z-01", "sess-c-05", "sess-e-07"]
    );
    assert_eq!(redb_filtered.len(), 2);

    #[cfg(feature = "storage-sqlite")]
    {
        use sea_orm::{ConnectionTrait, Statement};
        let sqlite_repo = init_with_backend("sqlite");
        let conn = libra::internal::ai::capture::store::open(
            &sqlite_repo.path().join(".libra"),
            libra::internal::ai::capture::store::COMMAND_BUSY_TIMEOUT,
        )
        .await
        .expect("open capture.db");
        let backend = conn.get_database_backend();
        for (id, kind, state, started_at) in &fixtures {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_session (
                    session_id, agent_kind, provider_session_id, state, working_dir,
                    metadata_json, redaction_report, started_at, last_event_at, stopped_at
                 ) VALUES (?, ?, ?, ?, '/repo', '{}', '{}', ?, ?, ?)",
                [
                    (*id).into(),
                    kind.as_str().into(),
                    format!("prov-{id}").into(),
                    state.as_str().into(),
                    (*started_at).into(),
                    (*started_at + 5).into(),
                    (*started_at + 9).into(),
                ],
            ))
            .await
            .expect("insert sqlite session");
        }
        let sqlite_all = walk_pages(sqlite_repo.path(), None, None, 2);
        let sqlite_filtered =
            walk_pages(sqlite_repo.path(), Some("claude-code"), Some("stopped"), 2);
        assert_eq!(redb_all, sqlite_all, "unfiltered Redb/SQLite page parity");
        assert_eq!(
            redb_filtered, sqlite_filtered,
            "filtered Redb/SQLite page parity"
        );
    }
}
