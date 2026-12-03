//! Production MCP write tool `libra_commit` (plan-20261019 MC-08).
//!
//! Commits the current staged index through [`McpWriteSession`], fenced by
//! `expected_head` (`null` for unborn branch), `expected_head_ref` (`null` for
//! detached HEAD), and `expected_tree` (from `libra_status` / `libra_diff`).
//! Refuses repositories with runnable commit-lifecycle hooks (`hooks_present`)
//! and never spawns hook processes.

use std::path::Path;

use git_internal::{hash::HashKind, internal::index::Index};
use serde_json::{Value, json};

use super::{Tool, ToolFixture};

/// Register `libra_commit` (MC-08, requires `--allow-write`).
pub fn commit_tool() -> Tool {
    Tool::declare_write(
        "libra_commit",
        "Commit the staged index fenced by expected_head, expected_head_ref, and expected_tree (idempotent by operation_id; refuses repositories with runnable commit hooks).",
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "message",
                "expected_head",
                "expected_head_ref",
                "expected_tree",
                "operation_id"
            ],
            "properties": {
                "message": {"type": "string"},
                "expected_head": {"type": ["string", "null"]},
                "expected_head_ref": {"type": ["string", "null"]},
                "expected_tree": {"type": "string"},
                "operation_id": {"type": "string"},
                "allow_empty": {"type": "boolean"}
            }
        }),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": [
                "commit",
                "short_id",
                "subject",
                "branch",
                "head",
                "root_commit",
                "signoff",
                "signed",
                "operation_id",
                "session_id",
                "post_commit_skipped"
            ],
            "properties": {
                "commit": {"type": "string"},
                "short_id": {"type": "string"},
                "subject": {"type": "string"},
                "branch": {"type": ["string", "null"]},
                "head": {"type": "string"},
                "root_commit": {"type": "boolean"},
                "signoff": {"type": "boolean"},
                "signed": {"type": "boolean"},
                "operation_id": {"type": "string"},
                "session_id": {"type": "string"},
                "post_commit_skipped": {"type": "boolean"}
            }
        }),
        commit_fixture,
    )
}

fn commit_fixture(repo: &Path) -> ToolFixture {
    let storage = repo.join(".libra");
    let (orig_head, branch_name, index_tree) = read_fixture_repo_state(&storage);
    let success_args = json!({
        "message": "conformance commit",
        "expected_head": "__HEAD__",
        "expected_head_ref": branch_name,
        "expected_tree": index_tree,
        "operation_id": "conformance-commit-1",
        "allow_empty": true
    });
    let error_args = json!({
        "message": "",
        "expected_head": Value::Null,
        "expected_head_ref": Value::Null,
        "expected_tree": index_tree,
        "operation_id": "conformance-commit-err-1"
    });
    let cleanup_storage = storage;
    let cleanup_branch = branch_name;
    let cleanup_head = orig_head;
    ToolFixture::with_cleanup(success_args, error_args, move || {
        restore_fixture_head(
            &cleanup_storage,
            cleanup_branch.as_deref(),
            cleanup_head.as_deref(),
        );
    })
}

fn read_fixture_repo_state(storage: &Path) -> (Option<String>, Option<String>, String) {
    let prev_hash_kind = git_internal::hash::get_hash_kind();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return (None, Some("main".to_string()), "0".repeat(40)),
    };
    let result = rt.block_on(async {
        let hash_kind = match crate::storage::runtime::open_repo_config_store_read_only(storage)
            .await
        {
            Ok(cfg) => match crate::internal::config::ConfigKv::get_with_store(
                cfg.as_ref(),
                "core.objectformat",
            )
            .await
            {
                Ok(Some(entry)) if entry.value.eq_ignore_ascii_case("sha256") => HashKind::Sha256,
                _ => HashKind::Sha1,
            },
            Err(_) => HashKind::Sha1,
        };
        git_internal::hash::set_hash_kind(hash_kind);

        let (orig_head, branch_name) =
            match crate::storage::runtime::open_git_store_read_only(storage).await {
                Ok(store) => {
                    match crate::internal::head::Head::current_result_with_store(store.as_ref())
                        .await
                    {
                        Ok(crate::internal::head::Head::Branch(name)) => {
                            let oid =
                                crate::internal::branch::Branch::find_branch_result_with_store(
                                    store.as_ref(),
                                    &name,
                                    None,
                                )
                                .await
                                .ok()
                                .flatten()
                                .map(|branch| branch.commit.to_string());
                            (oid, Some(name))
                        }
                        Ok(crate::internal::head::Head::Detached(oid)) => {
                            (Some(oid.to_string()), None)
                        }
                        Err(_) => (None, Some("main".to_string())),
                    }
                }
                Err(_) => (None, Some("main".to_string())),
            };

        let index_path = storage.join("index");
        let index = if index_path.exists() {
            Index::load(&index_path).unwrap_or_else(|_| Index::new())
        } else {
            Index::new()
        };
        let index_tree = crate::internal::tree_plumbing::compute_tree_id_from_index(&index)
            .map(|oid| oid.to_string())
            .unwrap_or_else(|_| "0".repeat(40));

        (orig_head, branch_name, index_tree)
    });
    git_internal::hash::set_hash_kind(prev_hash_kind);
    result
}

fn restore_fixture_head(storage: &Path, branch_name: Option<&str>, orig_head: Option<&str>) {
    let Some(head_str) = orig_head else {
        return;
    };
    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return;
    };
    rt.block_on(async {
        let Ok(store) = crate::storage::runtime::open_git_store_read_write(storage).await else {
            return;
        };
        if let Some(branch) = branch_name {
            let _ = crate::internal::branch::Branch::update_branch_with_store(
                store.as_ref(),
                branch,
                head_str,
                None,
            )
            .await;
        } else if let Ok(oid) = crate::internal::object_format::parse_repo_oid(head_str) {
            let _ = crate::internal::head::Head::update_result_with_store(
                store.as_ref(),
                crate::internal::head::Head::Detached(oid),
                None,
            )
            .await;
        }
    });
}
