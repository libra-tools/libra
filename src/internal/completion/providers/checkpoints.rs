//! Read-only captured checkpoint selector completion provider (CP-14).
//!
//! Reads checkpoint catalog metadata ONLY (`agent_checkpoint` in SQLite capture DB /
//! legacy repo DB or Redb `CaptureStore`). Never opens `.libra/objects/`, never
//! materializes or exports checkpoints, and never includes untrusted `description`,
//! transcript, or prompt payloads in candidate help text.

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::internal::completion::context::{
    CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
    current_prefix, escape_sql_like, finalize_candidates, maybe_apply_test_delay,
};

/// Checkpoint selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckpointCompletionMode {
    /// Any visible checkpoint in the repository capture catalog (`show`, `export`, `doctor`, `review`, `investigate`).
    AllVisible,
    /// Only checkpoints eligible for `agent checkpoint rewind` (non-empty `parent_commit`).
    Rewindable,
}

#[derive(Debug)]
struct CheckpointSummaryRow {
    checkpoint_id: String,
    scope: String,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for checkpoint selectors.
pub fn complete_checkpoints(
    ctx: &CompletionContext,
    mode: CheckpointCompletionMode,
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

    let only_rewindable = mode == CheckpointCompletionMode::Rewindable;
    let prefix_owned = prefix.to_string();
    let rows = ctx
        .block_on_bounded(async move {
            load_checkpoint_rows(ctx, &repo, &prefix_owned, only_rewindable).await
        })
        .flatten()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let scope_label = safe_checkpoint_scope(&row.scope);
        let help = if only_rewindable {
            format!("{scope_label} checkpoint (rewindable)")
        } else {
            format!("{scope_label} checkpoint")
        };
        out.push(candidate_with_help(row.checkpoint_id, Some(&help)));
    }

    finalize_candidates(out, prefix, false)
}

async fn load_checkpoint_rows(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
    only_rewindable: bool,
) -> Option<Vec<CheckpointSummaryRow>> {
    match &repo.backend {
        RepoStorageBackend::Sqlite { .. } => {
            let conn = ctx
                .open_sqlite_capture_readonly(repo, "agent_checkpoint")
                .await?;
            let mut clauses: Vec<&'static str> = Vec::new();
            let mut params: Vec<Value> = Vec::new();
            if !prefix.is_empty() {
                clauses
                    .push("checkpoint_id LIKE ? ESCAPE '\\' AND substr(checkpoint_id, 1, ?) = ?");
                params.push(format!("{}%", escape_sql_like(prefix)).into());
                params.push((prefix.chars().count() as i64).into());
                params.push(prefix.into());
            }
            if only_rewindable {
                clauses.push("parent_commit IS NOT NULL AND trim(parent_commit) <> ''");
            }
            params.push((MAX_CANDIDATES as i64).into());
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };
            let sql = format!(
                "SELECT checkpoint_id, scope FROM agent_checkpoint{where_sql} \
                 ORDER BY created_at DESC, checkpoint_id ASC LIMIT ?"
            );
            let rows = conn
                .query_all_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    sql,
                    params,
                ))
                .await
                .ok()?;

            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let Ok(checkpoint_id) = row.try_get_by_index::<String>(0) else {
                    continue;
                };
                let scope: String = row.try_get_by_index(1).unwrap_or_default();
                out.push(CheckpointSummaryRow {
                    checkpoint_id,
                    scope,
                });
            }
            let _ = conn.close().await;
            Some(out)
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_capture_store(repo).await?;
            let deadline = ctx.effective_provider_deadline();
            let rows = store
                .list_checkpoints_matching_bounded_sync(prefix, MAX_CANDIDATES, deadline, |rec| {
                    !only_rewindable
                        || rec
                            .parent_commit
                            .as_deref()
                            .is_some_and(|commit| !commit.trim().is_empty())
                })
                .ok()??;
            let mut out = Vec::with_capacity(rows.len());
            for rec in rows {
                out.push(CheckpointSummaryRow {
                    checkpoint_id: rec.checkpoint_id,
                    scope: rec.scope.as_str().to_string(),
                });
            }
            Some(out)
        }
    }
}

/// Restrict checkpoint scope descriptions to a closed safe vocabulary.
fn safe_checkpoint_scope(raw: &str) -> &'static str {
    match raw {
        "temporary" => "temporary",
        "committed" => "committed",
        "subagent" => "subagent",
        _ => "unknown",
    }
}
