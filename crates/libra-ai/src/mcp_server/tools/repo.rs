//! Production read-only repository MCP tools (`libra_status`, `libra_diff`).

use std::path::Path;

use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolFixture};
use crate::internal::ai::mcp_server::{
    protocol::ToolInvokeError, session::show_actor_checkpoint, stdio::repository_id_for_storage,
};

/// Maximum per-array entries emitted by `libra_status` (MC-33 / MC-02).
pub const MCP_STATUS_MAX_ENTRIES: usize = 1000;

/// Maximum file entries returned by `libra_diff` (MC-37 / MC-05).
pub const MCP_DIFF_MAX_FILES: usize = 1000;

/// Register `libra_status` (plan-20261019 MC-02).
pub fn status_tool() -> Tool {
    Tool::declare(
        "libra_status",
        "Return the repository working-tree and index status (bounded to 100 000 scanned paths and 1 000 entries per array).",
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["status"],
            "properties": {
                "status": {
                    "type": "object",
                    "required": [
                        "head",
                        "has_commits",
                        "staged",
                        "unstaged",
                        "unmerged",
                        "untracked",
                        "ignored",
                        "is_clean"
                    ],
                    "properties": {
                        "head": { "type": "object" },
                        "has_commits": { "type": "boolean" },
                        "upstream": { "type": ["object", "null"] },
                        "staged": { "type": "object" },
                        "unstaged": { "type": "object" },
                        "unmerged": { "type": "array" },
                        "untracked": { "type": "array" },
                        "ignored": { "type": "array" },
                        "warnings": { "type": "array" },
                        "renames": { "type": "array" },
                        "io_blocked": { "type": "array" },
                        "base_scan_complete": { "type": "boolean" },
                        "rename_detection_complete": { "type": "boolean" },
                        "complete": { "type": "boolean" },
                        "is_clean": { "type": "boolean" },
                        "merge_state": { "type": "object" },
                        "stash_entries": { "type": "integer" },
                        "omitted_count": { "type": "object" }
                    }
                }
            }
        }),
        status_fixture,
        status_invoke,
    )
}

fn status_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({}), json!({"extra": true}))
}

fn status_invoke(_ctx: &ToolContext<'_>, _arguments: &Value) -> Result<Value, ToolInvokeError> {
    let cwd = std::env::current_dir().map_err(|error| {
        ToolInvokeError::internal(format!(
            "failed to determine current working directory: {error}"
        ))
    })?;
    let vcs_port = crate::internal::ai::agent_bridge::vcs_port::bridge_vcs_port()
        .map_err(ToolInvokeError::internal)?;
    let envelope = run_async_preserving_hash_kind(move || async move {
        vcs_port
            .collect_status_json_envelope_bounded(&cwd, MCP_STATUS_MAX_ENTRIES)
            .await
            .map_err(|error| ToolInvokeError::internal(error.message))
    })?;
    let data = envelope.get("data").cloned().ok_or_else(|| {
        ToolInvokeError::internal("status envelope did not contain a data object")
    })?;
    Ok(json!({ "status": data }))
}

/// Register `libra_diff` (plan-20261019 MC-05: worktree/staged; MC-07: checkpoint).
pub fn diff_tool() -> Tool {
    Tool::declare(
        "libra_diff",
        "Return a bounded, redacted repository diff for working-tree, staged, or actor-owned checkpoint changes.",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["mode"],
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["worktree", "staged", "checkpoint"]
                },
                "checkpoint_id": {
                    "type": "string"
                },
                "paths": {
                    "type": "array",
                    "items": { "type": "string" }
                }
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "mode",
                "old_ref",
                "new_ref",
                "files_changed",
                "insertions",
                "deletions",
                "limit",
                "files_omitted",
                "files",
                "truncated",
                "warnings"
            ],
            "properties": {
                "mode": { "type": "string", "enum": ["worktree", "staged", "checkpoint"] },
                "old_ref": { "type": ["string", "null"] },
                "new_ref": { "type": ["string", "null"] },
                "files_changed": { "type": "integer" },
                "insertions": { "type": "integer" },
                "deletions": { "type": "integer" },
                "limit": { "type": "integer" },
                "files_omitted": { "type": "integer" },
                "files": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": [
                            "path",
                            "status",
                            "insertions",
                            "deletions",
                            "rename_from",
                            "binary",
                            "patch",
                            "patch_omitted"
                        ],
                        "properties": {
                            "path": { "type": "string" },
                            "status": { "type": "string" },
                            "insertions": { "type": "integer" },
                            "deletions": { "type": "integer" },
                            "rename_from": { "type": ["string", "null"] },
                            "binary": { "type": "boolean" },
                            "patch": { "type": ["string", "null"] },
                            "patch_omitted": { "type": "boolean" },
                            "omitted_reason": { "type": "string" }
                        }
                    }
                },
                "truncated": { "type": "boolean" },
                "warnings": { "type": "array" }
            }
        }),
        diff_fixture,
        diff_invoke,
    )
}

fn diff_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({"mode": "worktree"}), json!({"mode": "bogus"}))
}

fn diff_invoke(ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    use crate::internal::ai::agent_bridge::vcs::{DiffMode, diff_data_bounded, parse_diff_params};

    let (mode, paths) = parse_diff_params(&Some(arguments.clone()))
        .map_err(|error| ToolInvokeError::invalid_params(error.message))?;
    let checkpoint_id = arguments
        .get("checkpoint_id")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let actor = ctx.actor.to_string();

    if mode != DiffMode::Checkpoint && checkpoint_id.is_some() {
        return Err(ToolInvokeError::invalid_params(
            "checkpoint_id is only allowed when mode is 'checkpoint'",
        ));
    }

    let (mut data, warnings) = run_async_preserving_hash_kind(move || async move {
        let against = if mode == DiffMode::Checkpoint {
            let ck_id = checkpoint_id.filter(|s| !s.is_empty()).ok_or_else(|| {
                ToolInvokeError::invalid_params(
                    "libra_diff mode 'checkpoint' requires checkpoint_id",
                )
            })?;
            let storage = crate::utils::util::try_get_storage_path(None)
                .map_err(|_| ToolInvokeError::scope_mismatch("not inside a Libra repository"))?;
            let repository_id = repository_id_for_storage(&storage).await;
            if repository_id == "unavailable" {
                return Err(ToolInvokeError::scope_mismatch(
                    "repository identity (libra.repoid) is unavailable",
                ));
            }
            let entry = show_actor_checkpoint(&storage, &repository_id, &actor, &ck_id).await?;
            let oid_text = entry
                .target_oid
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    ToolInvokeError::invalid_params(format!(
                        "MCP checkpoint '{ck_id}' pins no target_oid"
                    ))
                })?;
            let oid = crate::internal::object_format::parse_repo_oid(&oid_text).map_err(|_| {
                ToolInvokeError::internal(format!(
                    "MCP checkpoint '{ck_id}' has an invalid target_oid"
                ))
            })?;
            Some(oid)
        } else {
            None
        };
        diff_data_bounded(mode, against, paths, MCP_DIFF_MAX_FILES, None)
            .await
            .map_err(|error| ToolInvokeError {
                stable_code: error.stable_code,
                message: error.message,
                retryable: error.retryable,
                reason: None,
            })
    })?;
    let files_omitted = data
        .get("files_omitted")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let any_patch_omitted = data
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files
                .iter()
                .any(|entry| entry.get("patch_omitted").and_then(Value::as_bool) == Some(true))
        });
    let truncated = files_omitted > 0 || any_patch_omitted || !warnings.is_empty();
    let Some(obj) = data.as_object_mut() else {
        return Err(ToolInvokeError::internal(
            "diff service did not return a JSON object",
        ));
    };
    obj.insert("truncated".to_string(), Value::Bool(truncated));
    obj.insert("warnings".to_string(), Value::Array(warnings));
    Ok(data)
}

pub(crate) fn run_async_preserving_hash_kind<Make, F, T>(
    make_future: Make,
) -> Result<T, ToolInvokeError>
where
    Make: FnOnce() -> F + Send,
    F: std::future::Future<Output = Result<T, ToolInvokeError>>,
    T: Send,
{
    let hash_kind = git_internal::hash::get_hash_kind();
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| {
            git_internal::hash::set_hash_kind(hash_kind);
            handle.block_on(make_future())
        })
    } else {
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    git_internal::hash::set_hash_kind(hash_kind);
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|error| ToolInvokeError::internal(error.to_string()))?;
                    rt.block_on(make_future())
                })
                .join()
                .map_err(|_| ToolInvokeError::internal("MCP read tool worker thread panicked"))?
        })
    }
}
