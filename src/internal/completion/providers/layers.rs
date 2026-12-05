//! Read-only worktree-scoped layer name completion provider (CP-18).
//!
//! Completes existing layer names for `layer enable`, `layer disable`, `layer remove`,
//! and `layer unapply --layer`, strictly scoped to the active worktree (`""` for main,
//! `<worktree_id>` for linked worktrees). `layer add <name>` stays a static creation
//! argument and `--source` retains its static `FilePath` hint. Zero materialization
//! or cleanup side effects.

use std::collections::BTreeMap;

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::internal::{
    completion::context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, escape_sql_like, finalize_candidates, maybe_apply_test_delay,
        sqlite_has_table,
    },
    db::schema::DatabaseRole,
};

/// Layer selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerCompletionMode {
    /// `layer enable <name>`: existing registered layers in current worktree scope.
    Enable,
    /// `layer disable <name>`: existing registered layers in current worktree scope.
    Disable,
    /// `layer remove <name>`: existing registered layers in current worktree scope.
    Remove,
    /// `layer unapply --layer <layer>`: registered layers and materialized layer names in current worktree scope.
    Unapply,
}

#[derive(Debug)]
struct LayerSummaryRow {
    name: String,
    priority: i64,
    enabled: bool,
    materialized: bool,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for layer name selectors.
pub fn complete_layers(
    ctx: &CompletionContext,
    mode: LayerCompletionMode,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };
    let Some(repo) = ctx.discover_repo() else {
        return Vec::new();
    };

    let include_materialized = mode == LayerCompletionMode::Unapply;
    let rows = load_worktree_layers(ctx, &repo, prefix, include_materialized).unwrap_or_default();

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        // Safe structured help only: never expose host `source` paths.
        let help = if row.materialized && mode == LayerCompletionMode::Unapply {
            format!("materialized layer (priority {})", row.priority)
        } else if row.enabled {
            format!("enabled layer (priority {})", row.priority)
        } else {
            format!("disabled layer (priority {})", row.priority)
        };
        out.push(candidate_with_help(row.name, Some(&help)));
    }

    finalize_candidates(out, prefix, false)
}

fn load_worktree_layers(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    include_materialized: bool,
) -> Option<Vec<LayerSummaryRow>> {
    let wt_key = repo.worktree_storage_key().to_string();
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let prefix_owned = prefix.to_string();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let mut by_name: BTreeMap<String, LayerSummaryRow> = BTreeMap::new();
                let limit = MAX_CANDIDATES as i64;

                if sqlite_has_table(&conn, "layer").await {
                    let mut params: Vec<Value> = vec![wt_key.clone().into()];
                    let sql = if prefix_owned.is_empty() {
                        "SELECT name, priority, enabled FROM layer \
                         WHERE worktree_id = ? \
                         ORDER BY name ASC LIMIT ?"
                    } else {
                        params.push(format!("{}%", escape_sql_like(&prefix_owned)).into());
                        params.push((prefix_owned.chars().count() as i64).into());
                        params.push(prefix_owned.clone().into());
                        "SELECT name, priority, enabled FROM layer \
                         WHERE worktree_id = ? \
                           AND name LIKE ? ESCAPE '\\' AND substr(name, 1, ?) = ? \
                         ORDER BY name ASC LIMIT ?"
                    };
                    params.push(limit.into());
                    if let Ok(rows) = conn
                        .query_all_raw(Statement::from_sql_and_values(
                            conn.get_database_backend(),
                            sql,
                            params,
                        ))
                        .await
                    {
                        for row in rows {
                            let Ok(name) = row.try_get_by_index::<String>(0) else {
                                continue;
                            };
                            let priority: i64 = row.try_get_by_index(1).unwrap_or(0);
                            let enabled_int: i64 = row.try_get_by_index(2).unwrap_or(1);
                            by_name.insert(
                                name.clone(),
                                LayerSummaryRow {
                                    name,
                                    priority,
                                    enabled: enabled_int != 0,
                                    materialized: false,
                                },
                            );
                        }
                    }
                }

                if include_materialized && sqlite_has_table(&conn, "layer_path").await {
                    let mut params: Vec<Value> = vec![wt_key.into()];
                    let sql = if prefix_owned.is_empty() {
                        "SELECT DISTINCT layer_name FROM layer_path \
                         WHERE worktree_id = ? \
                         ORDER BY layer_name ASC LIMIT ?"
                    } else {
                        params.push(format!("{}%", escape_sql_like(&prefix_owned)).into());
                        params.push((prefix_owned.chars().count() as i64).into());
                        params.push(prefix_owned.into());
                        "SELECT DISTINCT layer_name FROM layer_path \
                         WHERE worktree_id = ? \
                           AND layer_name LIKE ? ESCAPE '\\' AND substr(layer_name, 1, ?) = ? \
                         ORDER BY layer_name ASC LIMIT ?"
                    };
                    params.push(limit.into());
                    if let Ok(rows) = conn
                        .query_all_raw(Statement::from_sql_and_values(
                            conn.get_database_backend(),
                            sql,
                            params,
                        ))
                        .await
                    {
                        for row in rows {
                            if let Ok(layer_name) = row.try_get_by_index::<String>(0) {
                                by_name
                                    .entry(layer_name.clone())
                                    .and_modify(|e| e.materialized = true)
                                    .or_insert(LayerSummaryRow {
                                        name: layer_name,
                                        priority: 0,
                                        enabled: false,
                                        materialized: true,
                                    });
                            }
                        }
                    }
                }

                let _ = conn.close().await;
                Some(by_name.into_values().collect())
            })
            .flatten()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let state_store = ctx.open_redb_git_state_store(repo)?;
            let deadline = ctx.effective_provider_deadline();
            let rows = state_store
                .list_worktree_layers_bounded_sync(
                    &wt_key,
                    prefix,
                    include_materialized,
                    MAX_CANDIDATES,
                    deadline,
                )
                .ok()??;
            Some(
                rows.into_iter()
                    .map(|r| LayerSummaryRow {
                        name: r.name,
                        priority: r.priority,
                        enabled: r.enabled,
                        materialized: r.materialized,
                    })
                    .collect(),
            )
        }
    }
}
