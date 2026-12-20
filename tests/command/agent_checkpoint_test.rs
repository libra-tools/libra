//! Integration coverage for `libra agent checkpoint` mutation paths.

#![cfg(feature = "storage-sqlite")]

use std::{fs, path::Path, time::Duration};

use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseConnection, Statement, Value};
use serial_test::serial;

use super::{
    ChangeDirGuard, Head, assert_cli_success, create_committed_sqlite_repo_via_cli,
    parse_json_stdout, run_libra_command,
};

async fn connect_repo_db(repo: &Path) -> DatabaseConnection {
    let db_path = repo.join(".libra").join("libra.db");
    let mut opts = ConnectOptions::new(format!("sqlite://{}", db_path.display()));
    opts.sqlx_logging(false)
        .connect_timeout(Duration::from_secs(5));
    Database::connect(opts)
        .await
        .expect("connect repository database")
}

/// Catalog tables live in `.libra/private/capture.db` once the capture store
/// has opened (it copies rows seeded into `libra.db` before that).
async fn connect_catalog_db(repo: &Path) -> DatabaseConnection {
    let capture = repo.join(".libra").join("private").join("capture.db");
    if !capture.is_file() {
        return connect_repo_db(repo).await;
    }
    let mut opts = ConnectOptions::new(format!("sqlite://{}", capture.display()));
    opts.sqlx_logging(false)
        .connect_timeout(Duration::from_secs(5));
    Database::connect(opts)
        .await
        .expect("connect capture database")
}

async fn seed_checkpoint_for_parent(conn: &DatabaseConnection, checkpoint_id: &str, parent: &str) {
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, stopped_at
         ) VALUES ('session-rewind', 'gemini', 'provider-rewind', 'stopped',
                   '/tmp/libra-agent-checkpoint-test', '{}', '{}', 10, 20, 30)",
        [],
    ))
    .await
    .expect("insert agent_session");

    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, scope, parent_commit, tree_oid,
            metadata_blob_oid, traces_commit, created_at
         ) VALUES (?, 'session-rewind', 'committed', ?, ?, ?, ?, 40)",
        vec![
            Value::from(checkpoint_id),
            Value::from(parent),
            Value::from("1111111111111111111111111111111111111111"),
            Value::from("2222222222222222222222222222222222222222"),
            Value::from("3333333333333333333333333333333333333333"),
        ],
    ))
    .await
    .expect("insert agent_checkpoint");
}

#[tokio::test]
#[serial(cwd)]
async fn agent_checkpoint_rewind_dry_run_and_apply_restore_worktree_only() {
    let repo = create_committed_sqlite_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let base = Head::current_commit()
        .await
        .expect("base commit exists")
        .to_string();

    fs::write(repo.path().join("tracked.txt"), "changed\n").unwrap();
    fs::write(repo.path().join("extra.txt"), "extra\n").unwrap();
    let output = run_libra_command(&["add", "tracked.txt", "extra.txt"], repo.path());
    assert_cli_success(&output, "add second commit files");
    let output = run_libra_command(&["commit", "-m", "second", "--no-verify"], repo.path());
    assert_cli_success(&output, "create second commit");
    let head_before_rewind = Head::current_commit()
        .await
        .expect("second commit exists")
        .to_string();
    assert_ne!(base, head_before_rewind);

    let conn = connect_catalog_db(repo.path()).await;
    seed_checkpoint_for_parent(&conn, "cp-rewind", &base).await;

    let output = run_libra_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "rewind",
            "cp-rewind",
            "--dry-run",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "agent checkpoint rewind dry-run");
    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "agent_checkpoint_rewind");
    assert_eq!(json["data"]["applied"], false);
    assert_eq!(json["data"]["transcript_truncation_supported"], false);
    assert!(
        json["data"].get("transcript_truncation_reason").is_none(),
        "dry-run must not add a new JSON field for a disabled transcript rewind"
    );
    assert_eq!(json["data"]["parent_commit"], base);
    let restore_paths = json["data"]["would_restore_paths"].as_array().unwrap();
    assert!(restore_paths.iter().any(|path| path == "tracked.txt"));
    let delete_paths = json["data"]["would_delete_paths"].as_array().unwrap();
    assert!(delete_paths.iter().any(|path| path == "extra.txt"));
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "changed\n"
    );
    assert!(repo.path().join("extra.txt").exists());
    assert_eq!(
        Head::current_commit().await.unwrap().to_string(),
        head_before_rewind
    );

    let output = run_libra_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "rewind",
            "cp-rewind",
            "--apply",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "agent checkpoint rewind apply");
    let json = parse_json_stdout(&output);
    assert_eq!(json["command"], "agent_checkpoint_rewind");
    assert_eq!(json["data"]["applied"], true);
    assert_eq!(json["data"]["transcript_truncation"]["supported"], false);
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );
    assert!(!repo.path().join("extra.txt").exists());
    assert_eq!(
        Head::current_commit().await.unwrap().to_string(),
        head_before_rewind
    );
}

#[tokio::test]
#[serial(cwd)]
async fn agent_session_show_extract_transcript_rejects_corrupt_identity_without_output() {
    let repo = create_committed_sqlite_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let conn = connect_catalog_db(repo.path()).await;
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_session (
            session_id, agent_kind, provider_session_id, state, working_dir,
            metadata_json, redaction_report, started_at, last_event_at, stopped_at
         ) VALUES (
            'session-corrupt-extract', 'claude_code', X'00FF', 'stopped',
            '/tmp/libra-agent-corrupt-identity', '{}', '{}', 10, 20, 30
         )",
        [],
    ))
    .await
    .expect("insert corrupt agent_session fixture");

    let output_path = repo.path().join("must-not-be-created.jsonl");
    let output = run_libra_command(
        &[
            "agent",
            "session",
            "show",
            "session-corrupt-extract",
            "--extract-transcript",
            output_path.to_str().expect("UTF-8 output path"),
        ],
        repo.path(),
    );
    assert!(
        !output.status.success(),
        "corrupt extraction identity must fail: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("agent_session.provider_session_id"),
        "error must identify the corrupt column: {stderr}"
    );
    assert!(
        stderr.contains("session-corrupt-extract"),
        "error must identify the requested session: {stderr}"
    );
    assert!(
        !output_path.exists(),
        "a corrupt session identity must not create an extraction output"
    );
}

/// A0-02: `checkpoint list` distinguishes a `scope='subagent'` checkpoint
/// from the session's `committed` checkpoints, and the subagent row carries
/// its parent-checkpoint linkage.
#[tokio::test]
#[serial(cwd)]
async fn agent_checkpoint_subagent_scope_listed_and_linked() {
    let repo = create_committed_sqlite_repo_via_cli();
    let _guard = ChangeDirGuard::new(repo.path());
    let conn = connect_catalog_db(repo.path()).await;

    // A committed parent + a subagent child linked back to it.
    seed_checkpoint_for_parent(&conn, "cp-committed", "deadbeef").await;
    conn.execute_raw(Statement::from_sql_and_values(
        conn.get_database_backend(),
        "INSERT INTO agent_checkpoint (
            checkpoint_id, session_id, parent_checkpoint_id, scope, parent_commit,
            tree_oid, metadata_blob_oid, traces_commit, tool_use_id,
            subagent_session_id, description, created_at
         ) VALUES ('cp-subagent', 'session-rewind', 'cp-committed', 'subagent', 'deadbeef',
                   '4444444444444444444444444444444444444444',
                   '5555555555555555555555555555555555555555',
                   '6666666666666666666666666666666666666666',
                   'Task', 'sub-run-9', 'subagent end via Task', 41)",
        [],
    ))
    .await
    .expect("insert subagent checkpoint");

    let output = run_libra_command(&["--json", "agent", "checkpoint", "list"], repo.path());
    assert_cli_success(&output, "agent checkpoint list");
    let json = parse_json_stdout(&output);
    let rows = json["data"]["checkpoints"]
        .as_array()
        .expect("checkpoints array");
    let scope_of = |id: &str| -> String {
        rows.iter()
            .find(|r| r["checkpoint_id"] == id)
            .and_then(|r| r["scope"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    assert_eq!(scope_of("cp-committed"), "committed", "rows: {rows:?}");
    assert_eq!(scope_of("cp-subagent"), "subagent", "rows: {rows:?}");

    // Parent linkage persisted on the subagent row (in the capture catalog
    // once the command above opened it).
    let conn = connect_catalog_db(repo.path()).await;
    let link = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT parent_checkpoint_id FROM agent_checkpoint WHERE checkpoint_id = 'cp-subagent'",
            [],
        ))
        .await
        .expect("query linkage")
        .expect("subagent row present");
    assert_eq!(
        link.try_get_by::<String, _>("parent_checkpoint_id")
            .unwrap(),
        "cp-committed"
    );
}

async fn seed_fixed_trace_fixture(repo: &Path) {
    let storage = repo.join(".libra");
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
                store
                    .upsert_session(&AgentSessionRecord {
                        session_id: "sess-byte-stable-001".to_string(),
                        agent_kind: CaptureAgentKind::Cursor,
                        provider_session_id: "prov-stable-001".to_string(),
                        thread_id: None,
                        state: CaptureSessionState::Stopped,
                        working_dir: "/tmp/fixed-trace-dir".to_string(),
                        worktree_id: None,
                        parent_commit: None,
                        parent_session_id: None,
                        metadata_json: "{}".to_string(),
                        redaction_report: "{}".to_string(),
                        started_at: 1_700_000_100,
                        last_event_at: 1_700_000_200,
                        stopped_at: Some(1_700_000_300),
                        schema_version: 1,
                        sync_revision: 1,
                        repo_id: None,
                        workspace_id: None,
                        workspace_fence: None,
                        scope_state: CaptureScopeState::LegacyUnknown,
                    })
                    .await
                    .expect("upsert redb session");
                store
                    .upsert_checkpoint(&AgentCheckpointRecord {
                        checkpoint_id: "cp-byte-stable-001".to_string(),
                        session_id: "sess-byte-stable-001".to_string(),
                        parent_checkpoint_id: None,
                        scope: CaptureCheckpointScope::Committed,
                        parent_commit: Some("1111111111111111111111111111111111111111".to_string()),
                        tree_oid: "2222222222222222222222222222222222222222".to_string(),
                        metadata_blob_oid: "3333333333333333333333333333333333333333".to_string(),
                        traces_commit: "4444444444444444444444444444444444444444".to_string(),
                        tool_use_id: None,
                        subagent_session_id: None,
                        description: None,
                        created_at: 1_700_000_400,
                        sync_revision: 1,
                    })
                    .await
                    .expect("upsert redb checkpoint");
            }
        }
        libra::storage::StorageBackendKind::Sqlite => {
            let conn = libra::internal::ai::capture::store::open(
                &storage,
                libra::internal::ai::capture::store::COMMAND_BUSY_TIMEOUT,
            )
            .await
            .expect("open capture.db");
            let backend = conn.get_database_backend();
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_session (
                    session_id, agent_kind, provider_session_id, state, working_dir,
                    metadata_json, redaction_report, started_at, last_event_at, stopped_at
                 ) VALUES (
                    'sess-byte-stable-001', 'cursor', 'prov-stable-001', 'stopped',
                    '/tmp/fixed-trace-dir', '{}', '{}', 1700000100, 1700000200, 1700000300
                 )",
                [],
            ))
            .await
            .expect("insert fixed session");
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_checkpoint (
                    checkpoint_id, session_id, scope, parent_commit, tree_oid,
                    metadata_blob_oid, traces_commit, created_at
                 ) VALUES (
                    'cp-byte-stable-001', 'sess-byte-stable-001', 'committed',
                    '1111111111111111111111111111111111111111',
                    '2222222222222222222222222222222222222222',
                    '3333333333333333333333333333333333333333',
                    '4444444444444444444444444444444444444444', 1700000400
                 )",
                [],
            ))
            .await
            .expect("insert fixed checkpoint");
        }
    }
}

#[tokio::test]
async fn session_list_json_byte_stable() {
    let repo = tempfile::tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    seed_fixed_trace_fixture(repo.path()).await;

    let output = run_libra_command(&["--json", "agent", "session", "list"], repo.path());
    assert_cli_success(&output, "session list byte stable");
    let actual: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse session list json");
    let expected = serde_json::json!({
        "ok": true,
        "command": "agent_sessions",
        "exit_code": 0,
        "data": {
            "schema_version": 1,
            "sessions": [
                {
                    "session_id": "sess-byte-stable-001",
                    "agent_kind": "cursor",
                    "state": "stopped",
                    "working_dir": "/tmp/fixed-trace-dir",
                    "started_at": 1_700_000_100,
                    "last_event_at": 1_700_000_200,
                }
            ],
            "next_cursor": null
        }
    });
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn session_show_json_byte_stable() {
    let repo = tempfile::tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    seed_fixed_trace_fixture(repo.path()).await;

    let output = run_libra_command(
        &["--json", "agent", "session", "show", "sess-byte-stable-001"],
        repo.path(),
    );
    assert_cli_success(&output, "session show byte stable");
    let actual: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse session show json");
    let expected = serde_json::json!({
        "ok": true,
        "command": "agent_session",
        "exit_code": 0,
        "data": {
            "session_id": "sess-byte-stable-001",
            "agent_kind": "cursor",
            "state": "stopped",
            "working_dir": "/tmp/fixed-trace-dir",
            "started_at": 1_700_000_100,
            "last_event_at": 1_700_000_200,
        }
    });
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn checkpoint_list_json_byte_stable() {
    let repo = tempfile::tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    seed_fixed_trace_fixture(repo.path()).await;

    let output = run_libra_command(&["--json", "agent", "checkpoint", "list"], repo.path());
    assert_cli_success(&output, "checkpoint list byte stable");
    let actual: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse checkpoint list json");
    let expected = serde_json::json!({
        "ok": true,
        "command": "agent_checkpoints",
        "exit_code": 0,
        "data": {
            "schema_version": 1,
            "checkpoints": [
                {
                    "checkpoint_id": "cp-byte-stable-001",
                    "session_id": "sess-byte-stable-001",
                    "scope": "committed",
                    "parent_commit": "1111111111111111111111111111111111111111",
                    "tree_oid": "2222222222222222222222222222222222222222",
                    "metadata_blob_oid": "3333333333333333333333333333333333333333",
                    "traces_commit": "4444444444444444444444444444444444444444",
                    "created_at": 1_700_000_400,
                }
            ],
            "next_cursor": null
        }
    });
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn checkpoint_show_json_byte_stable() {
    let repo = tempfile::tempdir().expect("tempdir");
    super::init_repo_via_cli(repo.path());
    seed_fixed_trace_fixture(repo.path()).await;

    let output = run_libra_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "show",
            "cp-byte-stable-001",
        ],
        repo.path(),
    );
    assert_cli_success(&output, "checkpoint show byte stable");
    let actual: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("parse checkpoint show json");
    let expected = serde_json::json!({
        "ok": true,
        "command": "agent_checkpoint",
        "exit_code": 0,
        "data": {
            "checkpoint": {
                "checkpoint_id": "cp-byte-stable-001",
                "scope": "committed",
                "created_at": 1_700_000_400,
                "parent_snapshot_recorded": true,
            }
        }
    });
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn agent_checkpoint_rewind_refuses_dirty_worktree_without_force_and_allows_force() {
    let repo = create_committed_sqlite_repo_via_cli();
    fs::write(repo.path().join("base_only.txt"), "base-only\n").unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "base_only.txt"], repo.path()),
        "stage base_only.txt",
    );
    assert_cli_success(
        &run_libra_command(
            &["commit", "-m", "add base_only", "--no-verify"],
            repo.path(),
        ),
        "commit base_only.txt",
    );
    let rev = run_libra_command(&["rev-parse", "HEAD"], repo.path());
    assert_cli_success(&rev, "rev-parse HEAD");
    let base = String::from_utf8_lossy(&rev.stdout).trim().to_string();

    // Advance commit: modify tracked.txt and remove base_only.txt cleanly.
    fs::write(repo.path().join("tracked.txt"), "v2\n").unwrap();
    fs::remove_file(repo.path().join("base_only.txt")).unwrap();
    assert_cli_success(
        &run_libra_command(&["add", "-A"], repo.path()),
        "stage v2 changes",
    );
    assert_cli_success(
        &run_libra_command(&["commit", "-m", "v2", "--no-verify"], repo.path()),
        "commit v2",
    );

    let conn = connect_catalog_db(repo.path()).await;
    seed_checkpoint_for_parent(&conn, "cp-dirty-guard", &base).await;

    // Create dirty tracked modification and a colliding untracked file.
    fs::write(repo.path().join("tracked.txt"), "uncommitted\n").unwrap();
    fs::write(repo.path().join("base_only.txt"), "untracked-collision\n").unwrap();

    let dry = run_libra_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "rewind",
            "cp-dirty-guard",
            "--dry-run",
        ],
        repo.path(),
    );
    assert_cli_success(&dry, "dirty rewind dry-run");
    let dry_json = parse_json_stdout(&dry);
    let dirty = dry_json["data"]["dirty_paths"].as_array().unwrap();
    assert!(dirty.iter().any(|p| p == "tracked.txt"), "{dry_json}");
    assert!(dirty.iter().any(|p| p == "base_only.txt"), "{dry_json}");

    // Without --force, --apply fails closed with LBR-CONFLICT-002 and leaves files intact.
    let refused = run_libra_command(
        &["agent", "checkpoint", "rewind", "cp-dirty-guard", "--apply"],
        repo.path(),
    );
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("LBR-CONFLICT-002"), "{stderr}");
    assert!(stderr.contains("--force"), "{stderr}");
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "uncommitted\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("base_only.txt")).unwrap(),
        "untracked-collision\n"
    );

    // With --force, --apply overwrites and restores both files to base commit.
    let forced = run_libra_command(
        &[
            "--json",
            "agent",
            "checkpoint",
            "rewind",
            "cp-dirty-guard",
            "--apply",
            "--force",
        ],
        repo.path(),
    );
    assert_cli_success(&forced, "forced dirty rewind apply");
    assert_eq!(
        fs::read_to_string(repo.path().join("tracked.txt")).unwrap(),
        "tracked\n"
    );
    assert_eq!(
        fs::read_to_string(repo.path().join("base_only.txt")).unwrap(),
        "base-only\n"
    );
}
