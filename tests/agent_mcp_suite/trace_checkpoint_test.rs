//! `libra_trace_checkpoint_list` and `libra_trace_checkpoint_show` MCP read tool
//! gates (plan-20261019 MC-20, AC-3..11).

use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use serde_json::{Value, json};

const TRANSCRIPT_MARKER: &str = "MC20_CHECKPOINT_TRANSCRIPT_BODY_SENTINEL_9941";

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

async fn seed_checkpoints(repo: &Path, count: usize) {
    let storage = repo.join(".libra");
    // Write a real git blob containing the transcript sentinel so the object
    // store genuinely holds the transcript body and MCP must never read it.
    let transcript_path = repo.join("cp-transcript.jsonl");
    fs::write(
        &transcript_path,
        format!("{{\"type\":\"thinking\",\"text\":\"{TRANSCRIPT_MARKER}\"}}\n"),
    )
    .expect("write transcript file");
    let hash_out = isolated_command(
        &["hash-object", "-w", transcript_path.to_str().expect("utf8")],
        repo,
    )
    .output()
    .expect("hash-object");
    let transcript_blob_oid = if hash_out.status.success() {
        String::from_utf8(hash_out.stdout)
            .expect("utf8 oid")
            .trim()
            .to_string()
    } else {
        "3333333333333333333333333333333333333333".to_string()
    };

    match libra::storage::runtime::detect_repo_backend(&storage).expect("detect backend") {
        libra::storage::StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                use libra::storage::{
                    AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind,
                    CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
                    opener::RedbRepairContext,
                };
                let store = libra::storage::runtime::open_capture_store_read_write(
                    &storage,
                    RedbRepairContext::WriteCommand,
                )
                .await
                .expect("open redb capture store");
                for sess_idx in 0..2 {
                    store
                        .upsert_session(&AgentSessionRecord {
                            session_id: format!("sess-mc20-{sess_idx}"),
                            agent_kind: CaptureAgentKind::Cursor,
                            provider_session_id: format!("prov-mc20-{sess_idx}"),
                            thread_id: None,
                            state: CaptureSessionState::Stopped,
                            working_dir: repo.to_string_lossy().into_owned(),
                            worktree_id: None,
                            parent_commit: None,
                            parent_session_id: None,
                            metadata_json: "{}".to_string(),
                            redaction_report: "{}".to_string(),
                            started_at: 1_700_000_000 + sess_idx as i64,
                            last_event_at: 1_700_000_010 + sess_idx as i64,
                            stopped_at: Some(1_700_000_020 + sess_idx as i64),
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
                for i in 0..count {
                    store
                        .upsert_checkpoint(&AgentCheckpointRecord {
                            checkpoint_id: format!("cp-mc20-{i:03}"),
                            session_id: format!("sess-mc20-{}", i % 2),
                            parent_checkpoint_id: None,
                            scope: CaptureCheckpointScope::Committed,
                            parent_commit: Some(
                                "1111111111111111111111111111111111111111".to_string(),
                            ),
                            tree_oid: "2222222222222222222222222222222222222222".to_string(),
                            metadata_blob_oid: transcript_blob_oid.clone(),
                            traces_commit: "4444444444444444444444444444444444444444".to_string(),
                            tool_use_id: None,
                            subagent_session_id: None,
                            description: Some(format!("checkpoint {i}")),
                            created_at: 1_700_001_000 + (i as i64 * 10),
                            sync_revision: 1,
                        })
                        .await
                        .expect("upsert redb checkpoint");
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
                for sess_idx in 0..2 {
                    conn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO agent_session (
                            session_id, agent_kind, provider_session_id, state, working_dir,
                            metadata_json, redaction_report, started_at, last_event_at, stopped_at
                         ) VALUES (?, 'cursor', ?, 'stopped', ?, '{}', '{}', ?, ?, ?)",
                        [
                            format!("sess-mc20-{sess_idx}").into(),
                            format!("prov-mc20-{sess_idx}").into(),
                            repo.to_string_lossy().into_owned().into(),
                            (1_700_000_000i64 + sess_idx as i64).into(),
                            (1_700_000_010i64 + sess_idx as i64).into(),
                            (1_700_000_020i64 + sess_idx as i64).into(),
                        ],
                    ))
                    .await
                    .expect("insert sqlite session");
                }
                for i in 0..count {
                    conn.execute_raw(Statement::from_sql_and_values(
                        backend,
                        "INSERT INTO agent_checkpoint (
                            checkpoint_id, session_id, scope, parent_commit, tree_oid,
                            metadata_blob_oid, traces_commit, created_at
                         ) VALUES (?, ?, 'committed', '1111111111111111111111111111111111111111',
                                   '2222222222222222222222222222222222222222', ?,
                                   '4444444444444444444444444444444444444444', ?)",
                        [
                            format!("cp-mc20-{i:03}").into(),
                            format!("sess-mc20-{}", i % 2).into(),
                            transcript_blob_oid.clone().into(),
                            (1_700_001_000i64 + (i as i64 * 10)).into(),
                        ],
                    ))
                    .await
                    .expect("insert sqlite checkpoint");
                }
            }
        }
    }
}

#[tokio::test]
async fn trace_checkpoint_list_matches_cli() {
    let repo = init_repo();
    seed_checkpoints(repo.path(), 4).await;

    let cli = isolated_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "list",
            "--session",
            "sess-mc20-0",
        ],
        repo.path(),
    )
    .output()
    .expect("cli checkpoint list");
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
                "name": "libra_trace_checkpoint_list",
                "arguments": {"session": "sess-mc20-0"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"], cli_json["data"]);
}

#[tokio::test]
async fn trace_checkpoint_limit_matches_cli() {
    let repo = init_repo();
    seed_checkpoints(repo.path(), 3).await;

    let cli = isolated_command(
        &["--json", "agent", "checkpoint", "list", "--limit", "1000"],
        repo.path(),
    )
    .output()
    .expect("cli checkpoint list limit 1000");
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
                "name": "libra_trace_checkpoint_list",
                "arguments": {"limit": 1000}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(result["structuredContent"], cli_json["data"]);
}

#[tokio::test]
async fn trace_checkpoint_cursor_paging() {
    let repo = init_repo();
    seed_checkpoints(repo.path(), 4).await;

    let page1_frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_checkpoint_list",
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
                "name": "libra_trace_checkpoint_list",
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
            "checkpoint",
            "list",
            "--limit",
            "2",
            "--cursor",
            &cursor,
        ],
        repo.path(),
    )
    .output()
    .expect("cli checkpoint list page 2");
    assert!(
        cli_page2.status.success(),
        "{}",
        String::from_utf8_lossy(&cli_page2.stderr)
    );
    let cli_json: Value = serde_json::from_slice(&cli_page2.stdout).expect("cli json");
    assert_eq!(page2["structuredContent"], cli_json["data"]);
}

#[test]
fn trace_checkpoint_show_missing() {
    let repo = init_repo();
    let cli = isolated_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "show",
            "missing-checkpoint-id",
        ],
        repo.path(),
    )
    .output()
    .expect("cli checkpoint show missing");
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
                "name": "libra_trace_checkpoint_show",
                "arguments": {"checkpoint_id": "missing-checkpoint-id"}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], true, "{result}");
    assert_eq!(result["structuredContent"]["stable_code"], cli_code);
}

#[tokio::test]
async fn checkpoint_list_excludes_transcript_body() {
    let repo = init_repo();
    seed_checkpoints(repo.path(), 2).await;

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_checkpoint_list",
                "arguments": {}
            }
        })],
    );
    let response_text = frames[1].to_string();
    assert_eq!(frames[1]["result"]["isError"], false, "{response_text}");
    assert!(!response_text.contains(TRANSCRIPT_MARKER));
}

#[tokio::test]
async fn checkpoint_show_excludes_transcript_body() {
    let repo = init_repo();
    seed_checkpoints(repo.path(), 2).await;

    let frames = run_mcp(
        repo.path(),
        &[json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "libra_trace_checkpoint_show",
                "arguments": {"checkpoint_id": "cp-mc20-000"}
            }
        })],
    );
    let response_text = frames[1].to_string();
    assert_eq!(frames[1]["result"]["isError"], false, "{response_text}");
    assert!(!response_text.contains(TRANSCRIPT_MARKER));
}

#[tokio::test]
async fn trace_checkpoint_list_empty_store() {
    let repo = init_repo();
    let storage = repo.path().join(".libra");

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
                    "DROP TABLE IF EXISTS agent_checkpoint",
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
                "name": "libra_trace_checkpoint_list",
                "arguments": {}
            }
        })],
    );
    let result = &frames[1]["result"];
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        result["structuredContent"],
        json!({"schema_version": 1, "checkpoints": [], "next_cursor": null})
    );
}

#[test]
fn trace_checkpoint_list_read_only() {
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
        .find(|t| t["name"] == "libra_trace_checkpoint_list")
        .expect("libra_trace_checkpoint_list registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[test]
fn trace_checkpoint_show_read_only() {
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
        .find(|t| t["name"] == "libra_trace_checkpoint_show")
        .expect("libra_trace_checkpoint_show registered");
    assert_eq!(tool["annotations"]["readOnlyHint"], true);
}

#[cfg(feature = "storage-redb")]
#[tokio::test]
async fn redb_checkpoint_bounded_pagination_ties_session_filter_and_sqlite_parity() {
    use libra::storage::{
        AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind, CaptureCheckpointScope,
        CaptureScopeState, CaptureSessionState, opener::RedbRepairContext,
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

    let sessions = ["sess", "sess-1", "sess-2"];
    let checkpoints: Vec<(&str, &str, i64)> = vec![
        ("cp-z", "sess", 1_700_001_500),
        ("cp-a", "sess", 1_700_001_500),
        ("cp-b", "sess-1", 1_700_001_500),
        ("cp-c", "sess", 1_700_001_400),
        ("cp-d", "sess-1", 1_700_001_400),
        ("cp-e", "sess-2", 1_700_001_350),
        ("cp-f", "sess", 1_700_001_300),
        ("cp-g", "sess", 1_700_001_200),
        ("cp-h", "sess-2", 1_700_001_100),
    ];

    let redb_repo = init_with_backend("redb");
    {
        let store = libra::storage::runtime::open_capture_store_read_write(
            &redb_repo.path().join(".libra"),
            RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open redb capture store");
        for (idx, sid) in sessions.iter().enumerate() {
            store
                .upsert_session(&AgentSessionRecord {
                    session_id: (*sid).to_string(),
                    agent_kind: CaptureAgentKind::Cursor,
                    provider_session_id: format!("prov-{sid}"),
                    thread_id: None,
                    state: CaptureSessionState::Stopped,
                    working_dir: "/repo".to_string(),
                    worktree_id: None,
                    parent_commit: None,
                    parent_session_id: None,
                    metadata_json: "{}".to_string(),
                    redaction_report: "{}".to_string(),
                    started_at: 1_700_000_000 + idx as i64,
                    last_event_at: 1_700_000_010 + idx as i64,
                    stopped_at: Some(1_700_000_020 + idx as i64),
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
        for (cp_id, sid, created_at) in &checkpoints {
            store
                .upsert_checkpoint(&AgentCheckpointRecord {
                    checkpoint_id: (*cp_id).to_string(),
                    session_id: (*sid).to_string(),
                    parent_checkpoint_id: None,
                    scope: CaptureCheckpointScope::Committed,
                    parent_commit: Some("1".repeat(40)),
                    tree_oid: "2".repeat(40),
                    metadata_blob_oid: "3".repeat(40),
                    traces_commit: "4".repeat(40),
                    tool_use_id: None,
                    subagent_session_id: None,
                    description: Some(format!("cp {cp_id}")),
                    created_at: *created_at,
                    sync_revision: 1,
                })
                .await
                .expect("upsert redb checkpoint");
        }
    }

    let walk_pages = |repo_path: &Path, session: Option<&str>, limit: u64| {
        let mut pages = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut args = json!({"limit": limit});
            if let Some(s) = session {
                args["session"] = json!(s);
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
                        "name": "libra_trace_checkpoint_list",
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

    let redb_all = walk_pages(redb_repo.path(), None, 2);
    let all_ids: Vec<String> = redb_all
        .iter()
        .flat_map(|p| {
            p["checkpoints"]
                .as_array()
                .expect("checkpoints")
                .iter()
                .map(|c| c["checkpoint_id"].as_str().expect("id").to_string())
        })
        .collect();
    assert_eq!(
        all_ids,
        vec![
            "cp-a", "cp-b", "cp-z", "cp-c", "cp-d", "cp-e", "cp-f", "cp-g", "cp-h"
        ]
    );

    // Prefix session id "sess" must never include "sess-1" or "sess-2" checkpoints.
    let redb_sess = walk_pages(redb_repo.path(), Some("sess"), 2);
    let sess_ids: Vec<String> = redb_sess
        .iter()
        .flat_map(|p| {
            p["checkpoints"]
                .as_array()
                .expect("checkpoints")
                .iter()
                .map(|c| c["checkpoint_id"].as_str().expect("id").to_string())
        })
        .collect();
    assert_eq!(sess_ids, vec!["cp-a", "cp-z", "cp-c", "cp-f", "cp-g"]);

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
        for (idx, sid) in sessions.iter().enumerate() {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_session (
                    session_id, agent_kind, provider_session_id, state, working_dir,
                    metadata_json, redaction_report, started_at, last_event_at, stopped_at
                 ) VALUES (?, 'cursor', ?, 'stopped', '/repo', '{}', '{}', ?, ?, ?)",
                [
                    (*sid).into(),
                    format!("prov-{sid}").into(),
                    (1_700_000_000i64 + idx as i64).into(),
                    (1_700_000_010i64 + idx as i64).into(),
                    (1_700_000_020i64 + idx as i64).into(),
                ],
            ))
            .await
            .expect("insert sqlite session");
        }
        for (cp_id, sid, created_at) in &checkpoints {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_checkpoint (
                    checkpoint_id, session_id, scope, parent_commit, tree_oid,
                    metadata_blob_oid, traces_commit, created_at
                 ) VALUES (?, ?, 'committed', '1111111111111111111111111111111111111111',
                           '2222222222222222222222222222222222222222',
                           '3333333333333333333333333333333333333333',
                           '4444444444444444444444444444444444444444', ?)",
                [(*cp_id).into(), (*sid).into(), (*created_at).into()],
            ))
            .await
            .expect("insert sqlite checkpoint");
        }

        let sqlite_all = walk_pages(sqlite_repo.path(), None, 2);
        let sqlite_sess = walk_pages(sqlite_repo.path(), Some("sess"), 2);
        assert_eq!(redb_all, sqlite_all, "unfiltered Redb/SQLite page parity");
        assert_eq!(
            redb_sess, sqlite_sess,
            "session-filtered Redb/SQLite page parity"
        );
    }
}
