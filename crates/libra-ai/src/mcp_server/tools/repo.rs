//! Production read-only repository MCP tools (`libra_status`, `libra_diff`).

use std::path::Path;

use git_internal::{hash::ObjectHash, internal::index::Index};
use serde_json::{Value, json};

use super::{Tool, ToolContext, ToolFixture};
use crate::internal::ai::mcp_server::{
    protocol::ToolInvokeError, session::show_actor_checkpoint, stdio::repository_id_for_storage,
};

/// Maximum per-array entries emitted by `libra_status` (MC-33 / MC-02).
pub const MCP_STATUS_MAX_ENTRIES: usize = 1000;

/// Maximum file entries returned per `libra_diff` page (MC-05 / MC-30).
/// Matches the agent bridge page cap (`MAX_PAGE = 100`) so file-count overflow
/// stays well within the 256 KiB MCP wire response cap while reporting
/// `files_omitted > 0` and `review_complete = false`.
pub const MCP_DIFF_MAX_FILES: usize = crate::internal::ai::agent_bridge::protocol::MAX_PAGE;

/// Consistent single-read snapshot of HEAD identity and the loaded index
/// (MC-25 / MC-26 / MC-27), computed purely in memory with zero object writes.
pub(crate) struct RepoHeadIndexSnapshot {
    pub head: Option<ObjectHash>,
    pub head_ref: Option<String>,
    pub index: Index,
    pub index_tree: ObjectHash,
}

async fn read_head_identity() -> Result<(Option<ObjectHash>, Option<String>), ToolInvokeError> {
    let store = crate::storage::runtime::open_current_git_store_read_only()
        .await
        .map_err(|error| {
            ToolInvokeError::internal(format!("failed to open repository store: {error}"))
        })?;
    let current_head = crate::internal::head::Head::current_result_with_store(store.as_ref())
        .await
        .map_err(|error| ToolInvokeError::internal(format!("failed to read HEAD: {error}")))?;
    match current_head {
        crate::internal::head::Head::Branch(name) => {
            let commit = crate::internal::branch::Branch::find_branch_result_with_store(
                store.as_ref(),
                &name,
                None,
            )
            .await
            .map_err(|error| {
                ToolInvokeError::internal(format!(
                    "failed to resolve HEAD branch '{name}': {error}"
                ))
            })?
            .map(|branch| branch.commit);
            Ok((commit, Some(name)))
        }
        crate::internal::head::Head::Detached(oid) => Ok((Some(oid), None)),
    }
}

fn load_current_index() -> Result<Index, ToolInvokeError> {
    let index_path = crate::utils::path::try_index().map_err(|error| {
        ToolInvokeError::scope_mismatch(format!("not inside a Libra repository: {error}"))
    })?;
    Index::load(&index_path)
        .map_err(|error| ToolInvokeError::internal(format!("failed to load index: {error}")))
}

pub(crate) async fn capture_head_index_snapshot() -> Result<RepoHeadIndexSnapshot, ToolInvokeError>
{
    let (head, head_ref) = read_head_identity().await?;
    let index = load_current_index()?;
    let index_tree =
        crate::internal::tree_plumbing::compute_tree_id_from_index(&index).map_err(|error| {
            ToolInvokeError::internal(format!("failed to compute index tree: {error}"))
        })?;
    Ok(RepoHeadIndexSnapshot {
        head,
        head_ref,
        index,
        index_tree,
    })
}

fn staged_changes_to_json(staged: &libra_core::internal::status_types::Changes) -> Vec<Value> {
    let mut rows: Vec<(String, &'static str)> =
        Vec::with_capacity(staged.new.len() + staged.modified.len() + staged.deleted.len());
    for path in &staged.new {
        rows.push((path.to_string_lossy().replace('\\', "/"), "A"));
    }
    for path in &staged.modified {
        rows.push((path.to_string_lossy().replace('\\', "/"), "M"));
    }
    for path in &staged.deleted {
        rows.push((path.to_string_lossy().replace('\\', "/"), "D"));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(right.1)));
    rows.into_iter()
        .map(|(path, status)| json!({ "path": path, "status": status }))
        .collect()
}

pub(crate) fn maybe_pause_test_seam(ready_env: &str, go_env: &str) {
    #[cfg(debug_assertions)]
    {
        if std::env::var("LIBRA_TEST").ok().as_deref() != Some("1") {
            return;
        }
        let (Ok(ready_path), Ok(go_path)) = (std::env::var(ready_env), std::env::var(go_env))
        else {
            return;
        };
        let _ = std::fs::write(&ready_path, b"ready\n");
        let go = std::path::PathBuf::from(go_path);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !go.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = (ready_env, go_env);
    }
}

/// Register `libra_status` (plan-20261019 MC-02, MC-25, MC-26).
pub fn status_tool() -> Tool {
    Tool::declare(
        "libra_status",
        "Return the repository working-tree and index status along with a read-only HEAD/index snapshot identity and staged changes.",
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "status",
                "head",
                "head_ref",
                "index_tree",
                "staged_changes",
                "head_index_unchanged"
            ],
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
                },
                "head": { "type": ["string", "null"] },
                "head_ref": { "type": ["string", "null"] },
                "index_tree": { "type": "string" },
                "staged_changes": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["path", "status"],
                        "properties": {
                            "path": { "type": "string" },
                            "status": { "type": "string", "enum": ["A", "M", "D"] }
                        }
                    }
                },
                "head_index_unchanged": { "type": "boolean" }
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
    run_async_preserving_hash_kind(move || async move {
        let snapshot = capture_head_index_snapshot().await?;
        maybe_pause_test_seam(
            "LIBRA_MCP_TEST_STATUS_AFTER_INDEX_READY_FILE",
            "LIBRA_MCP_TEST_STATUS_AFTER_INDEX_GO_FILE",
        );
        let head_tree = snapshot
            .head
            .as_ref()
            .map(|oid| vcs_port.load_head_tree_snapshot(oid))
            .transpose()
            .map_err(|error| ToolInvokeError::internal(error.message))?;
        let staged =
            vcs_port.changes_to_be_committed_with_head(&snapshot.index, head_tree.as_ref());
        let staged_changes = staged_changes_to_json(&staged);

        maybe_pause_test_seam(
            "LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_READY_FILE",
            "LIBRA_MCP_TEST_STATUS_BEFORE_SUMMARY_GO_FILE",
        );
        let envelope = vcs_port
            .collect_status_json_envelope_bounded(&cwd, MCP_STATUS_MAX_ENTRIES)
            .await
            .map_err(|error| ToolInvokeError::internal(error.message))?;
        let data = envelope.get("data").cloned().ok_or_else(|| {
            ToolInvokeError::internal("status envelope did not contain a data object")
        })?;

        let after = capture_head_index_snapshot().await?;
        let head_index_unchanged = after.head == snapshot.head
            && after.head_ref == snapshot.head_ref
            && after.index_tree == snapshot.index_tree;

        Ok(json!({
            "status": data,
            "head": snapshot.head.map(|oid| oid.to_string()),
            "head_ref": snapshot.head_ref,
            "index_tree": snapshot.index_tree.to_string(),
            "staged_changes": staged_changes,
            "head_index_unchanged": head_index_unchanged,
        }))
    })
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
                "warnings": { "type": "array" },
                "head": { "type": ["string", "null"] },
                "head_ref": { "type": ["string", "null"] },
                "index_tree": { "type": "string" },
                "review_complete": { "type": "boolean" }
            }
        }),
        diff_fixture,
        diff_invoke,
    )
    .with_finalize(diff_finalize)
}

fn diff_finalize(
    outcome: crate::internal::ai::mcp_server::output::EnvelopeOutcome,
    structured: &mut Value,
    arguments: &Value,
) {
    if structured.get("mode").and_then(Value::as_str) != Some("staged") {
        return;
    }
    let has_paths_filter = arguments
        .get("paths")
        .and_then(Value::as_array)
        .is_some_and(|paths| !paths.is_empty());
    let files_omitted = structured
        .get("files_omitted")
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let truncated_flag = structured
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let warnings_empty = structured
        .get("warnings")
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    let files_changed = structured
        .get("files_changed")
        .and_then(Value::as_u64)
        .unwrap_or(u64::MAX);
    let all_files_complete_text = structured
        .get("files")
        .and_then(Value::as_array)
        .is_some_and(|files| {
            files.len() as u64 == files_changed
                && files.iter().all(|file| {
                    file.get("patch_omitted").and_then(Value::as_bool) == Some(false)
                        && file.get("binary").and_then(Value::as_bool) == Some(false)
                        && file.get("patch").is_some_and(Value::is_string)
                })
        });

    let review_complete = !has_paths_filter
        && files_omitted == 0
        && !truncated_flag
        && !outcome.truncated
        && !outcome.redacted
        && warnings_empty
        && all_files_complete_text;

    if let Some(obj) = structured.as_object_mut() {
        obj.insert("review_complete".to_string(), Value::Bool(review_complete));
    }
}

fn diff_fixture(_repo: &Path) -> ToolFixture {
    ToolFixture::new(json!({"mode": "worktree"}), json!({"mode": "bogus"}))
}

fn diff_invoke(ctx: &ToolContext<'_>, arguments: &Value) -> Result<Value, ToolInvokeError> {
    use git_internal::internal::object::{commit::Commit, tree::Tree};

    use crate::{
        internal::ai::agent_bridge::vcs::{
            DiffMode, diff_data_bounded, diff_staged_snapshot_bounded, parse_diff_params,
        },
        utils::object_ext::{CommitExt, TreeExt},
    };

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

    let (mut data, warnings, staged_identity) =
        run_async_preserving_hash_kind(move || async move {
            if mode == DiffMode::Staged {
                let snapshot = capture_head_index_snapshot().await?;
                let head_tree = if let Some(head_oid) = snapshot.head {
                    let commit = Commit::load(&head_oid).map_err(|error| {
                        ToolInvokeError::internal(format!("failed to load HEAD commit: {error}"))
                    })?;
                    let tree = Tree::load(&commit.tree_id).map_err(|error| {
                        ToolInvokeError::internal(format!("failed to load HEAD tree: {error}"))
                    })?;
                    Some((head_oid, tree))
                } else {
                    None
                };
                maybe_pause_test_seam(
                    "LIBRA_MCP_TEST_DIFF_AFTER_INDEX_READY_FILE",
                    "LIBRA_MCP_TEST_DIFF_AFTER_INDEX_GO_FILE",
                );
                let (data, warnings) = diff_staged_snapshot_bounded(
                    head_tree,
                    snapshot.index,
                    paths,
                    MCP_DIFF_MAX_FILES,
                )
                .await
                .map_err(|error| ToolInvokeError {
                    stable_code: error.stable_code,
                    message: error.message,
                    retryable: error.retryable,
                    reason: None,
                })?;
                return Ok((
                    data,
                    warnings,
                    Some((snapshot.head, snapshot.head_ref, snapshot.index_tree)),
                ));
            }

            let against = if mode == DiffMode::Checkpoint {
                let ck_id = checkpoint_id.filter(|s| !s.is_empty()).ok_or_else(|| {
                    ToolInvokeError::invalid_params(
                        "libra_diff mode 'checkpoint' requires checkpoint_id",
                    )
                })?;
                let storage = crate::utils::util::try_get_storage_path(None).map_err(|_| {
                    ToolInvokeError::scope_mismatch("not inside a Libra repository")
                })?;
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
                let oid =
                    crate::internal::object_format::parse_repo_oid(&oid_text).map_err(|_| {
                        ToolInvokeError::internal(format!(
                            "MCP checkpoint '{ck_id}' has an invalid target_oid"
                        ))
                    })?;
                Some(oid)
            } else {
                None
            };
            let (data, warnings) =
                diff_data_bounded(mode, against, paths, MCP_DIFF_MAX_FILES, None)
                    .await
                    .map_err(|error| ToolInvokeError {
                        stable_code: error.stable_code,
                        message: error.message,
                        retryable: error.retryable,
                        reason: None,
                    })?;
            Ok((data, warnings, None))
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
    if let Some((head, head_ref, index_tree)) = staged_identity {
        obj.insert(
            "head".to_string(),
            head.map(|oid| Value::String(oid.to_string()))
                .unwrap_or(Value::Null),
        );
        obj.insert(
            "head_ref".to_string(),
            head_ref.map(Value::String).unwrap_or(Value::Null),
        );
        obj.insert(
            "index_tree".to_string(),
            Value::String(index_tree.to_string()),
        );
        // Placeholder included before envelope measurement so `diff_finalize`
        // never grows a truncated staged diff over the 256 KiB cap (MC-30).
        obj.insert("review_complete".to_string(), Value::Bool(false));
    }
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
