//! MCP checkpoint tools: `libra_checkpoint_create` (MC-06),
//! `libra_checkpoint_list` and `libra_checkpoint_show` (MC-07).

use std::path::Path;

use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolFixture, repo::run_async_preserving_hash_kind};
use crate::internal::ai::{
    agent_bridge::protocol::MAX_PAGE,
    mcp_server::{
        protocol::ToolInvokeError,
        session::{
            DEFAULT_READONLY_ACTOR, list_actor_checkpoints, seed_checkpoint_for_fixture,
            show_actor_checkpoint,
        },
        stdio::repository_id_for_storage,
    },
};

/// Register `libra_checkpoint_create` (MC-06, requires `--allow-write`).
pub fn checkpoint_create_tool() -> Tool {
    Tool::declare_write(
        "libra_checkpoint_create",
        "Record a durable MCP checkpoint targeting the current worktree HEAD (idempotent by operation_id).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["operation_id"],
            "properties": {
                "operation_id": {"type": "string"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["checkpoint_id", "created", "operation_id", "session_id", "target_oid"],
            "properties": {
                "checkpoint_id": {"type": "string"},
                "created": {"type": "boolean"},
                "operation_id": {"type": "string"},
                "session_id": {"type": "string"},
                "target_oid": {"type": "string"}
            }
        }),
        checkpoint_create_fixture,
    )
}

fn checkpoint_create_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(
        json!({"operation_id": "conformance-ck-create-1"}),
        json!({"operation_id": "bad~op"}),
    )
}

/// Register `libra_checkpoint_list` (MC-07, read-only, actor-scoped).
pub fn checkpoint_list_tool() -> Tool {
    Tool::declare(
        "libra_checkpoint_list",
        "List MCP checkpoints created by the current actor in this repository (newest first, max 100).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "limit": {"type": "integer"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["limit", "checkpoints"],
            "properties": {
                "limit": {"type": "integer"},
                "checkpoints": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": [
                            "checkpoint_id",
                            "bridge_session_id",
                            "agent_checkpoint_id",
                            "target_oid"
                        ],
                        "properties": {
                            "checkpoint_id": {"type": "string"},
                            "bridge_session_id": {"type": "string"},
                            "agent_checkpoint_id": {"type": ["string", "null"]},
                            "target_oid": {"type": ["string", "null"]}
                        }
                    }
                }
            }
        }),
        checkpoint_list_fixture,
        checkpoint_list_invoke,
    )
}

fn checkpoint_list_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({}), json!({"limit": "not-an-integer"}))
}

fn checkpoint_list_invoke(
    ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let limit = match arguments.get("limit") {
        None => MAX_PAGE.min(20),
        Some(val) => {
            let Some(n) = val.as_i64() else {
                return Err(ToolInvokeError::invalid_params("limit must be an integer"));
            };
            if n < 1 {
                return Err(ToolInvokeError::invalid_params(
                    "limit must be a positive integer",
                ));
            }
            usize::try_from(n).unwrap_or(MAX_PAGE).clamp(1, MAX_PAGE)
        }
    };
    let storage = crate::utils::util::try_get_storage_path(None)
        .map_err(|_| ToolInvokeError::scope_mismatch("not inside a Libra repository"))?;
    let actor = ctx.actor.to_string();
    let entries = run_async_preserving_hash_kind(move || async move {
        let repository_id = repository_id_for_storage(&storage).await;
        if repository_id == "unavailable" {
            return Err(ToolInvokeError::scope_mismatch(
                "repository identity (libra.repoid) is unavailable",
            ));
        }
        list_actor_checkpoints(&storage, &repository_id, &actor, limit).await
    })?;
    let checkpoints: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            json!({
                "checkpoint_id": entry.checkpoint_id,
                "bridge_session_id": entry.bridge_session_id,
                "agent_checkpoint_id": entry.agent_checkpoint_id,
                "target_oid": entry.target_oid,
            })
        })
        .collect();
    Ok(json!({
        "limit": limit,
        "checkpoints": checkpoints,
    }))
}

/// Register `libra_checkpoint_show` (MC-07, read-only, actor-scoped).
pub fn checkpoint_show_tool() -> Tool {
    Tool::declare(
        "libra_checkpoint_show",
        "Show one MCP checkpoint owned by the current actor in this repository.",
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
            "required": [
                "checkpoint_id",
                "bridge_session_id",
                "agent_checkpoint_id",
                "target_oid"
            ],
            "properties": {
                "checkpoint_id": {"type": "string"},
                "bridge_session_id": {"type": "string"},
                "agent_checkpoint_id": {"type": ["string", "null"]},
                "target_oid": {"type": ["string", "null"]}
            }
        }),
        checkpoint_show_fixture,
        checkpoint_show_invoke,
    )
}

fn checkpoint_show_fixture(repo: &Path) -> ToolFixture {
    let storage = repo.join(".libra");
    let checkpoint_id = format!("{DEFAULT_READONLY_ACTOR}~ck~conformance-show");
    let _ = seed_checkpoint_for_fixture(
        &storage,
        DEFAULT_READONLY_ACTOR,
        &checkpoint_id,
        "1111111111111111111111111111111111111111",
    );
    ToolFixture::new(
        json!({"checkpoint_id": checkpoint_id}),
        json!({"checkpoint_id": "missing-checkpoint-id"}),
    )
}

fn checkpoint_show_invoke(
    ctx: &ToolContext<'_>,
    arguments: &Value,
) -> Result<Value, ToolInvokeError> {
    let checkpoint_id = arguments
        .get("checkpoint_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ToolInvokeError::invalid_params("checkpoint_id must be a non-empty string"))?
        .to_string();
    let storage = crate::utils::util::try_get_storage_path(None)
        .map_err(|_| ToolInvokeError::scope_mismatch("not inside a Libra repository"))?;
    let actor = ctx.actor.to_string();
    let entry = run_async_preserving_hash_kind(move || async move {
        let repository_id = repository_id_for_storage(&storage).await;
        if repository_id == "unavailable" {
            return Err(ToolInvokeError::scope_mismatch(
                "repository identity (libra.repoid) is unavailable",
            ));
        }
        show_actor_checkpoint(&storage, &repository_id, &actor, &checkpoint_id).await
    })?;
    Ok(json!({
        "checkpoint_id": entry.checkpoint_id,
        "bridge_session_id": entry.bridge_session_id,
        "agent_checkpoint_id": entry.agent_checkpoint_id,
        "target_oid": entry.target_oid,
    }))
}
