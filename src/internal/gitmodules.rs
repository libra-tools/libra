//! Repository-level `.gitmodules` & submodule config helpers (GAW-04 / #552).
//!
//! Bridges `libra_core::internal::gitmodules` with Libra's dual-backend
//! (SQLite + pure-Redb) config and ref stores so every submodule operation works
//! identically across both storage backends.

use std::path::Path;

use git_internal::hash::ObjectHash;
pub use libra_core::internal::gitmodules::*;

use crate::{
    internal::{branch::Branch, config::ConfigKv, head::Head},
    storage::StorageBackendKind,
    utils::util,
};

pub fn submodule_config_key(name: &str, field: &str) -> String {
    format!("submodule.{name}.{field}")
}

/// Set a config key directly on a specific repository storage directory
/// (explicitly handling both SQLite and pure-Redb backends).
pub async fn set_storage_config(storage_dir: &Path, key: &str, value: &str) -> Result<(), String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            ConfigKv::set_with_conn(&conn, key, value, false)
                .await
                .map_err(|err| format!("failed to persist config '{key}': {err}"))
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_write(storage_dir)
                .await
                .map_err(|err| format!("failed to open repository config store: {err}"))?;
            ConfigKv::set_with_store(store.as_ref(), key, value, false)
                .await
                .map_err(|err| format!("failed to persist config '{key}': {err}"))
        }
    }
}

/// Read a single config value directly from a specific repository storage directory.
pub async fn get_storage_config(storage_dir: &Path, key: &str) -> Result<Option<String>, String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            ConfigKv::get_with_conn(&conn, key)
                .await
                .map(|entry| entry.map(|e| e.value))
                .map_err(|err| format!("failed to read config '{key}': {err}"))
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
                .await
                .map_err(|err| format!("failed to open repository config store: {err}"))?;
            ConfigKv::get_with_store(store.as_ref(), key)
                .await
                .map(|entry| entry.map(|e| e.value))
                .map_err(|err| format!("failed to read config '{key}': {err}"))
        }
    }
}

/// Remove a config key from a specific repository storage directory.
pub async fn unset_storage_config(storage_dir: &Path, key: &str) -> Result<(), String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            ConfigKv::unset_all_with_conn(&conn, key)
                .await
                .map(|_| ())
                .map_err(|err| format!("failed to unset config '{key}': {err}"))
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_write(storage_dir)
                .await
                .map_err(|err| format!("failed to open repository config store: {err}"))?;
            ConfigKv::unset_all_with_store(store.as_ref(), key)
                .await
                .map(|_| ())
                .map_err(|err| format!("failed to unset config '{key}': {err}"))
        }
    }
}

/// Synchronize one `.gitmodules` entry into the superproject's local config store.
pub async fn sync_entry_to_local_config(
    storage_dir: &Path,
    entry: &SubmoduleEntry,
    resolved_url: &str,
) -> Result<(), String> {
    set_storage_config(
        storage_dir,
        &submodule_config_key(&entry.name, "url"),
        resolved_url,
    )
    .await?;
    set_storage_config(
        storage_dir,
        &submodule_config_key(&entry.name, "active"),
        "true",
    )
    .await?;
    if let Some(update) = &entry.update {
        set_storage_config(
            storage_dir,
            &submodule_config_key(&entry.name, "update"),
            update,
        )
        .await?;
    }
    if let Some(branch) = &entry.branch {
        set_storage_config(
            storage_dir,
            &submodule_config_key(&entry.name, "branch"),
            branch,
        )
        .await?;
    }
    Ok(())
}

/// Unset local config entries for a submodule during `submodule deinit`.
pub async fn unset_submodule_local_config(storage_dir: &Path, name: &str) -> Result<(), String> {
    for field in ["url", "active", "update", "branch", "shallow", "ignore"] {
        unset_storage_config(storage_dir, &submodule_config_key(name, field)).await?;
    }
    Ok(())
}

pub async fn read_submodule_config_url(
    storage_dir: &Path,
    name: &str,
) -> Result<Option<String>, String> {
    get_storage_config(storage_dir, &submodule_config_key(name, "url")).await
}

pub async fn is_submodule_initialized(storage_dir: &Path, name: &str) -> Result<bool, String> {
    if read_submodule_config_url(storage_dir, name)
        .await?
        .is_some()
    {
        return Ok(true);
    }
    Ok(
        get_storage_config(storage_dir, &submodule_config_key(name, "active"))
            .await?
            .is_some_and(|v| crate::internal::config::parse_git_bool(&v) == Some(true)),
    )
}

pub async fn read_origin_url(storage_dir: &Path) -> Result<Option<String>, String> {
    get_storage_config(storage_dir, "remote.origin.url").await
}

pub async fn set_origin_url(storage_dir: &Path, url: &str) -> Result<(), String> {
    set_storage_config(storage_dir, "remote.origin.url", url).await
}

/// Read the HEAD commit OID and optional branch/describe label of a repository
/// given its storage directory (supports both SQLite and pure-Redb).
pub async fn read_repo_head(
    storage_dir: &Path,
) -> Result<(Option<ObjectHash>, Option<String>), String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            let head = Head::current_result_with_conn(&conn)
                .await
                .map_err(|err| format!("failed to read HEAD: {err}"))?;
            match head {
                Head::Detached(oid) => Ok((Some(oid), None)),
                Head::Branch(name) => {
                    let branch = Branch::find_branch_result_with_conn(&conn, &name, None)
                        .await
                        .map_err(|err| format!("failed to read branch '{name}': {err}"))?;
                    Ok((branch.map(|b| b.commit), Some(format!("heads/{name}"))))
                }
            }
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(storage_dir)
                .await
                .map_err(|err| format!("failed to open git store: {err}"))?;
            let scope = crate::internal::worktree_scope::WorktreeScope::Main;
            let head = Head::current_for_scope_result_with_store(store.as_ref(), &scope)
                .await
                .map_err(|err| format!("failed to read HEAD: {err}"))?;
            match head {
                Head::Detached(oid) => Ok((Some(oid), None)),
                Head::Branch(name) => {
                    let branch = Branch::find_branch_result_with_store(store.as_ref(), &name, None)
                        .await
                        .map_err(|err| format!("failed to read branch '{name}': {err}"))?;
                    Ok((branch.map(|b| b.commit), Some(format!("heads/{name}"))))
                }
            }
        }
    }
}

/// Read the current branch name of a repository given its storage directory.
/// Returns `Ok(None)` when HEAD is detached, and `Err` on backend or ref read failure.
pub async fn read_repo_head_branch(storage_dir: &Path) -> Result<Option<String>, String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            let head = Head::current_result_with_conn(&conn)
                .await
                .map_err(|err| format!("failed to read HEAD: {err}"))?;
            match head {
                Head::Branch(name) => Ok(Some(name)),
                Head::Detached(_) => Ok(None),
            }
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(storage_dir)
                .await
                .map_err(|err| format!("failed to open git store: {err}"))?;
            let scope = crate::internal::worktree_scope::WorktreeScope::Main;
            let head = Head::current_for_scope_result_with_store(store.as_ref(), &scope)
                .await
                .map_err(|err| format!("failed to read HEAD: {err}"))?;
            match head {
                Head::Branch(name) => Ok(Some(name)),
                Head::Detached(_) => Ok(None),
            }
        }
    }
}

/// Outcome of strictly resolving a remote tracking tip for `submodule update --remote`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteTipResolution {
    Found(ObjectHash),
    MissingBranch(String),
    MissingRemoteHead,
    DanglingRemoteHead(String),
}

fn normalize_remote_branch_short<'a>(remote: &str, raw: &'a str) -> &'a str {
    let stripped = raw.strip_prefix("refs/heads/").unwrap_or(raw);
    let remote_prefix = format!("refs/remotes/{remote}/");
    stripped.strip_prefix(&remote_prefix).unwrap_or(stripped)
}

/// Resolve the commit OID of a remote tracking branch (or `refs/remotes/<remote>/HEAD`
/// when `branch` is `None`) strictly from `storage_dir`, propagating all backend and
/// ref-store errors instead of guessing `main`/`master` or falling back silently.
pub async fn resolve_remote_tracking_tip(
    storage_dir: &Path,
    remote: &str,
    branch: Option<&str>,
) -> Result<RemoteTipResolution, String> {
    let backend = crate::storage::runtime::detect_repo_backend(storage_dir)
        .map_err(|err| format!("failed to detect repository backend: {err}"))?;
    match backend {
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join(util::DATABASE);
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| format!("failed to open repository database: {err}"))?;
            if let Some(target_branch) = branch {
                let short = normalize_remote_branch_short(remote, target_branch);
                let found = Branch::find_branch_result_with_conn(&conn, short, Some(remote))
                    .await
                    .map_err(|err| {
                        format!(
                            "failed to read remote branch 'refs/remotes/{remote}/{short}': {err}"
                        )
                    })?;
                return Ok(match found {
                    Some(b) => RemoteTipResolution::Found(b.commit),
                    None => RemoteTipResolution::MissingBranch(short.to_string()),
                });
            }
            let remote_head = Head::remote_current_result_with_conn(&conn, remote)
                .await
                .map_err(|err| {
                    format!("failed to read remote HEAD 'refs/remotes/{remote}/HEAD': {err}")
                })?;
            match remote_head {
                Some(Head::Detached(oid)) => Ok(RemoteTipResolution::Found(oid)),
                Some(Head::Branch(head_branch)) => {
                    let short = normalize_remote_branch_short(remote, &head_branch);
                    let found = Branch::find_branch_result_with_conn(&conn, short, Some(remote))
                        .await
                        .map_err(|err| {
                            format!(
                                "failed to read remote branch 'refs/remotes/{remote}/{short}': {err}"
                            )
                        })?;
                    Ok(match found {
                        Some(b) => RemoteTipResolution::Found(b.commit),
                        None => RemoteTipResolution::DanglingRemoteHead(short.to_string()),
                    })
                }
                None => Ok(RemoteTipResolution::MissingRemoteHead),
            }
        }
        StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_git_store_read_only(storage_dir)
                .await
                .map_err(|err| format!("failed to open git store: {err}"))?;
            if let Some(target_branch) = branch {
                let short = normalize_remote_branch_short(remote, target_branch);
                let found = Branch::find_branch_result_with_store(
                    store.as_ref(),
                    short,
                    Some(remote),
                )
                .await
                .map_err(|err| {
                    format!("failed to read remote branch 'refs/remotes/{remote}/{short}': {err}")
                })?;
                return Ok(match found {
                    Some(b) => RemoteTipResolution::Found(b.commit),
                    None => RemoteTipResolution::MissingBranch(short.to_string()),
                });
            }
            let remote_head = Head::remote_current_result_with_store(store.as_ref(), remote)
                .await
                .map_err(|err| {
                    format!("failed to read remote HEAD 'refs/remotes/{remote}/HEAD': {err}")
                })?;
            match remote_head {
                Some(Head::Detached(oid)) => Ok(RemoteTipResolution::Found(oid)),
                Some(Head::Branch(head_branch)) => {
                    let short = normalize_remote_branch_short(remote, &head_branch);
                    let found = Branch::find_branch_result_with_store(
                        store.as_ref(),
                        short,
                        Some(remote),
                    )
                    .await
                    .map_err(|err| {
                        format!(
                            "failed to read remote branch 'refs/remotes/{remote}/{short}': {err}"
                        )
                    })?;
                    Ok(match found {
                        Some(b) => RemoteTipResolution::Found(b.commit),
                        None => RemoteTipResolution::DanglingRemoteHead(short.to_string()),
                    })
                }
                None => Ok(RemoteTipResolution::MissingRemoteHead),
            }
        }
    }
}
