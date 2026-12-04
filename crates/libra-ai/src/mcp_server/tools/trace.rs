//! Read-only MCP trace tools sharing queries with `libra agent session` and
//! `libra agent checkpoint` (MC-12, MC-20, GC-02):
//! - `libra_trace_session_list`
//! - `libra_trace_session_show`
//! - `libra_trace_checkpoint_list`
//! - `libra_trace_checkpoint_show`
//!
//! All four tools return catalog metadata summaries only and never read
//! transcript blobs.

use std::path::Path;

use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolFixture, repo::run_async_preserving_hash_kind};
use crate::{
    internal::ai::{
        agent_bridge::vcs_port::{BridgeQueryError, bridge_vcs_port},
        mcp_server::protocol::ToolInvokeError,
    },
    storage::StorageBackendKind,
};

fn map_query_error(err: BridgeQueryError) -> ToolInvokeError {
    if err.is_usage {
        ToolInvokeError::invalid_params(err.message)
    } else {
        ToolInvokeError::with_stable_code(err.stable_code, err.message, false)
    }
}

fn parse_optional_limit(arguments: &Value) -> Result<Option<u64>, ToolInvokeError> {
    match arguments.get("limit") {
        None => Ok(None),
        Some(value) => {
            let Some(n) = value.as_i64() else {
                return Err(ToolInvokeError::invalid_params("limit must be an integer"));
            };
            if n < 0 {
                return Err(ToolInvokeError::invalid_params(
                    "limit must be a non-negative integer",
                ));
            }
            Ok(Some(n as u64))
        }
    }
}

fn parse_optional_string(arguments: &Value, key: &str) -> Result<Option<String>, ToolInvokeError> {
    match arguments.get(key) {
        None => Ok(None),
        Some(value) => {
            let Some(s) = value.as_str() else {
                return Err(ToolInvokeError::invalid_params(format!(
                    "{key} must be a string"
                )));
            };
            Ok(Some(s.to_string()))
        }
    }
}

fn session_row_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "session_id",
            "agent_kind",
            "state",
            "working_dir",
            "started_at",
            "last_event_at"
        ],
        "properties": {
            "session_id": {"type": "string"},
            "agent_kind": {"type": "string"},
            "state": {"type": "string"},
            "working_dir": {"type": "string"},
            "started_at": {"type": "integer"},
            "last_event_at": {"type": "integer"},
            "capture_status": {"type": ["string", "null"]},
            "capture_error_code": {"type": ["string", "null"]},
            "capture_error_stage": {"type": ["string", "null"]},
            "capture_failed_at": {"type": ["integer", "null"]}
        }
    })
}

fn session_show_success_schema() -> Value {
    json!({
        "anyOf": [
            session_row_schema(),
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["session"],
                "properties": {
                    "session": session_row_schema(),
                    "terminal_capture": {"type": ["object", "null"]},
                    "summary": {"type": ["object", "null"]},
                    "commit_links": {"type": ["object", "null"]}
                }
            }
        ]
    })
}

fn checkpoint_row_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "checkpoint_id",
            "session_id",
            "scope",
            "parent_commit",
            "tree_oid",
            "metadata_blob_oid",
            "traces_commit",
            "created_at"
        ],
        "properties": {
            "checkpoint_id": {"type": "string"},
            "session_id": {"type": "string"},
            "scope": {"type": "string"},
            "parent_commit": {"type": ["string", "null"]},
            "tree_oid": {"type": "string"},
            "metadata_blob_oid": {"type": "string"},
            "traces_commit": {"type": "string"},
            "created_at": {"type": "integer"}
        }
    })
}

fn seed_trace_conformance_rows(repo: &Path, session_id: &str, checkpoint_id: &str) {
    let storage = repo.join(".libra");
    let session_id = session_id.to_string();
    let checkpoint_id = checkpoint_id.to_string();
    let workdir = repo.to_string_lossy().into_owned();
    let _ = run_async_preserving_hash_kind(move || async move {
        let Ok(backend) = crate::storage::runtime::detect_repo_backend(&storage) else {
            return Ok(());
        };
        match backend {
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    use crate::storage::{
                        AgentCheckpointRecord, AgentSessionRecord, CaptureAgentKind,
                        CaptureCheckpointScope, CaptureScopeState, CaptureSessionState,
                        opener::RedbRepairContext,
                    };
                    if let Ok(store) = crate::storage::runtime::open_capture_store_read_write(
                        &storage,
                        RedbRepairContext::WriteCommand,
                    )
                    .await
                    {
                        let _ = store
                            .upsert_session(&AgentSessionRecord {
                                session_id: session_id.clone(),
                                agent_kind: CaptureAgentKind::Cursor,
                                provider_session_id: "conformance-provider-1".to_string(),
                                thread_id: None,
                                state: CaptureSessionState::Stopped,
                                working_dir: workdir,
                                worktree_id: None,
                                parent_commit: None,
                                parent_session_id: None,
                                metadata_json: "{}".to_string(),
                                redaction_report: "{}".to_string(),
                                started_at: 1_700_000_000,
                                last_event_at: 1_700_000_010,
                                stopped_at: Some(1_700_000_020),
                                schema_version: 1,
                                sync_revision: 1,
                                repo_id: None,
                                workspace_id: None,
                                workspace_fence: None,
                                scope_state: CaptureScopeState::LegacyUnknown,
                            })
                            .await;
                        let _ = store
                            .upsert_checkpoint(&AgentCheckpointRecord {
                                checkpoint_id,
                                session_id,
                                parent_checkpoint_id: None,
                                scope: CaptureCheckpointScope::Committed,
                                parent_commit: Some(
                                    "1111111111111111111111111111111111111111".to_string(),
                                ),
                                tree_oid: "2222222222222222222222222222222222222222".to_string(),
                                metadata_blob_oid: "3333333333333333333333333333333333333333"
                                    .to_string(),
                                traces_commit: "4444444444444444444444444444444444444444"
                                    .to_string(),
                                tool_use_id: None,
                                subagent_session_id: None,
                                description: None,
                                created_at: 1_700_000_030,
                                sync_revision: 1,
                            })
                            .await;
                    }
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    let _ = (session_id, checkpoint_id, workdir);
                }
            }
            StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    use sea_orm::{ConnectionTrait, Statement};
                    if let Ok(conn) = crate::internal::ai::capture::store::open(
                        &storage,
                        crate::internal::ai::capture::store::COMMAND_BUSY_TIMEOUT,
                    )
                    .await
                    {
                        let db_backend = conn.get_database_backend();
                        let _ = conn
                            .execute_raw(Statement::from_sql_and_values(
                                db_backend,
                                "INSERT OR IGNORE INTO agent_session ( \
                                     session_id, agent_kind, provider_session_id, state, working_dir, \
                                     metadata_json, redaction_report, started_at, last_event_at, stopped_at \
                                 ) VALUES (?, 'cursor', 'conformance-provider-1', 'stopped', ?, '{}', '{}', 1700000000, 1700000010, 1700000020)",
                                [session_id.clone().into(), workdir.into()],
                            ))
                            .await;
                        let _ = conn
                            .execute_raw(Statement::from_sql_and_values(
                                db_backend,
                                "INSERT OR IGNORE INTO agent_checkpoint ( \
                                     checkpoint_id, session_id, scope, parent_commit, tree_oid, \
                                     metadata_blob_oid, traces_commit, created_at \
                                 ) VALUES (?, ?, 'committed', '1111111111111111111111111111111111111111', \
                                           '2222222222222222222222222222222222222222', \
                                           '3333333333333333333333333333333333333333', \
                                           '4444444444444444444444444444444444444444', 1700000030)",
                                [checkpoint_id.into(), session_id.into()],
                            ))
                            .await;
                    }
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    let _ = (session_id, checkpoint_id, workdir);
                }
            }
        }
        Ok(())
    });
}

/// Register read-only `libra_trace_session_list` (MC-12).
pub fn trace_session_list_tool() -> Tool {
    Tool::declare(
        "libra_trace_session_list",
        "List captured agent sessions with keyset pagination (metadata summaries only; matches `libra --json agent session list`).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "agent": {"type": "string"},
                "state": {"type": "string"},
                "limit": {"type": "integer"},
                "cursor": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "sessions", "next_cursor"],
            "properties": {
                "schema_version": {"type": "integer"},
                "sessions": {
                    "type": "array",
                    "items": session_row_schema()
                },
                "next_cursor": {"type": ["string", "null"]}
            }
        }),
        trace_session_list_fixture,
        trace_session_list_invoke,
    )
}

fn trace_session_list_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({}), json!({"limit": "not-an-integer"}))
}

fn trace_session_list_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let agent = parse_optional_string(arguments, "agent")?;
    let state = parse_optional_string(arguments, "state")?;
    let limit = parse_optional_limit(arguments)?;
    let cursor = parse_optional_string(arguments, "cursor")?;
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_trace_session_list(agent, state, limit, cursor)
            .await
            .map_err(map_query_error)
    })
}

/// Register read-only `libra_trace_session_show` (MC-12).
pub fn trace_session_show_tool() -> Tool {
    Tool::declare(
        "libra_trace_session_show",
        "Show metadata summary for one captured agent session by session_id (never reads transcript blobs; matches `libra --json agent session show`).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["session_id"],
            "properties": {
                "session_id": {"type": "string"}
            }
        }),
        session_show_success_schema(),
        trace_session_show_fixture,
        trace_session_show_invoke,
    )
}

fn trace_session_show_fixture(repo: &Path) -> ToolFixture {
    let session_id = "conformance-trace-session-1";
    let checkpoint_id = "conformance-trace-cp-1";
    seed_trace_conformance_rows(repo, session_id, checkpoint_id);
    ToolFixture::new(
        json!({"session_id": session_id}),
        json!({"session_id": 123}),
    )
}

fn trace_session_show_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let session_id = arguments
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolInvokeError::invalid_params("session_id must be a non-empty string"))?
        .to_string();
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_trace_session_show(&session_id)
            .await
            .map_err(map_query_error)
    })
}

/// Register read-only `libra_trace_checkpoint_list` (MC-20).
pub fn trace_checkpoint_list_tool() -> Tool {
    Tool::declare(
        "libra_trace_checkpoint_list",
        "List captured agent checkpoints with keyset pagination (metadata summaries only; matches `libra --json agent checkpoint list`).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "session": {"type": "string"},
                "limit": {"type": "integer"},
                "cursor": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["schema_version", "checkpoints", "next_cursor"],
            "properties": {
                "schema_version": {"type": "integer"},
                "checkpoints": {
                    "type": "array",
                    "items": checkpoint_row_schema()
                },
                "next_cursor": {"type": ["string", "null"]}
            }
        }),
        trace_checkpoint_list_fixture,
        trace_checkpoint_list_invoke,
    )
}

fn trace_checkpoint_list_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({}), json!({"limit": "not-an-integer"}))
}

fn trace_checkpoint_list_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let session = parse_optional_string(arguments, "session")?;
    let limit = parse_optional_limit(arguments)?;
    let cursor = parse_optional_string(arguments, "cursor")?;
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_trace_checkpoint_list(session, limit, cursor)
            .await
            .map_err(map_query_error)
    })
}

/// Register read-only `libra_trace_checkpoint_show` (MC-20).
pub fn trace_checkpoint_show_tool() -> Tool {
    Tool::declare(
        "libra_trace_checkpoint_show",
        "Show safe metadata summary for one captured agent checkpoint by checkpoint_id (never reads transcript blobs).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["checkpoint_id"],
            "properties": {
                "checkpoint_id": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["checkpoint"],
            "properties": {
                "checkpoint": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": [
                        "checkpoint_id",
                        "scope",
                        "created_at",
                        "parent_snapshot_recorded"
                    ],
                    "properties": {
                        "checkpoint_id": {"type": "string"},
                        "scope": {
                            "type": "string",
                            "enum": ["temporary", "committed", "subagent", "unknown"]
                        },
                        "created_at": {"type": "integer"},
                        "parent_snapshot_recorded": {"type": "boolean"}
                    }
                }
            }
        }),
        trace_checkpoint_show_fixture,
        trace_checkpoint_show_invoke,
    )
}

fn trace_checkpoint_show_fixture(repo: &Path) -> ToolFixture {
    let session_id = "conformance-trace-session-1";
    let checkpoint_id = "conformance-trace-cp-1";
    seed_trace_conformance_rows(repo, session_id, checkpoint_id);
    ToolFixture::new(
        json!({"checkpoint_id": checkpoint_id}),
        json!({"checkpoint_id": 123}),
    )
}

fn trace_checkpoint_show_invoke(
    _ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let checkpoint_id = arguments
        .get("checkpoint_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolInvokeError::invalid_params("checkpoint_id must be a non-empty string"))?
        .to_string();
    let port = bridge_vcs_port().map_err(ToolInvokeError::internal)?;
    run_async_preserving_hash_kind(move || async move {
        port.query_trace_checkpoint_show(&checkpoint_id)
            .await
            .map_err(map_query_error)
    })
}
