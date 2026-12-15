//! Read-only operation-log reference completion provider (CP-17).
//!
//! Emits accepted `@{N}` index references and exact full `op_id` references in canonical
//! newest-first history order (`end_ts DESC, start_ts DESC, op_id DESC`), matching
//! `src/command/op.rs::resolve_op_ref`. Never opens `.libra/objects/`, never deserializes
//! snapshot payloads, never invokes restore, and excludes sensitive metadata from help text.

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::internal::{
    completion::context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, finalize_candidates, maybe_apply_test_delay, read_repo_id_from_sqlite_conn,
        sqlite_has_table,
    },
    db::schema::DatabaseRole,
};

/// Operation selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationCompletionMode {
    /// `op show <op_ref>`: any operation in current `repo_id`.
    Show,
    /// `op restore <op_ref>`: restorable succeeded operations with declared scope matching active worktree.
    Restore,
    /// `op undo <op_ref>`: current operation heads with `status = 'success'`.
    Undo,
    /// `op redo <op_ref>`: current operation heads with `kind = 'undo'` and `status = 'success'`.
    Redo,
    /// `op revert <op_ref>`: succeeded operations.
    Revert,
    /// `op revert <op_ref> --parent <parent>`: exact parent `op_id`s of positional `<op_ref>`.
    RevertParent,
}

#[derive(Debug, Clone)]
struct OpHistoryRow {
    history_index: usize,
    op_id: String,
    status: String,
    command_name: String,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for operation references.
pub fn complete_operations(
    ctx: &CompletionContext,
    mode: OperationCompletionMode,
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

    let target_op_ref = if mode == OperationCompletionMode::RevertParent {
        ctx.subcommand().positional(0).map(str::to_string)
    } else {
        None
    };

    let current_wt = repo.worktree_id.as_deref().unwrap_or("main");
    let (eligible, target_parents) = load_eligible_operation_history(
        ctx,
        &repo,
        mode,
        current_wt,
        prefix,
        target_op_ref.as_deref(),
    )
    .unwrap_or_default();

    if mode == OperationCompletionMode::RevertParent {
        let out: Vec<CompletionCandidate> = target_parents
            .into_iter()
            .map(|pid| candidate_with_help(pid, Some("parent operation")))
            .collect();
        return finalize_candidates(out, prefix, true);
    }

    // Emit `@{N}` index references first in canonical history index order, followed by exact
    // full `op_id`s in canonical history index order (never emitting bare `@` or truncated IDs).
    let mut out = Vec::with_capacity(eligible.len() * 2);
    for row in &eligible {
        let index_ref = format!("@{{{}}}", row.history_index);
        let help = safe_operation_help(row, false);
        out.push(candidate_with_help(index_ref, Some(&help)));
    }
    for row in &eligible {
        let help = safe_operation_help(row, true);
        out.push(candidate_with_help(row.op_id.clone(), Some(&help)));
    }

    // Preserve canonical history-index ordering (`@{0}`, `@{1}`, ..., `@{10}` rather than lexical).
    finalize_candidates(out, prefix, true)
}

/// Build safe, redacted help text using only closed/normalized operation metadata
/// (never raw `description`, `actor`, command arguments, or snapshot contents).
fn safe_operation_help(row: &OpHistoryRow, include_index: bool) -> String {
    let status = match row.status.as_str() {
        "success" => "succeeded",
        "aborted" => "canceled",
        "failed" => "failed",
        "in_progress" => "in_progress",
        _ => "unknown",
    };
    let cmd: String = row
        .command_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' '))
        .take(32)
        .collect();
    let cmd_label = if cmd.trim().is_empty() {
        "operation"
    } else {
        cmd.trim()
    };
    if include_index {
        format!("@{{{}}} {cmd_label} [{status}]", row.history_index)
    } else {
        format!("{cmd_label} [{status}]")
    }
}

fn load_eligible_operation_history(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    mode: OperationCompletionMode,
    current_wt: &str,
    prefix: &str,
    load_parents_for_ref: Option<&str>,
) -> Option<(Vec<OpHistoryRow>, Vec<String>)> {
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let current_wt = current_wt.to_string();
            let prefix_owned = prefix.to_string();
            let load_parents = load_parents_for_ref.map(str::to_string);
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let Some(repo_id) = read_repo_id_from_sqlite_conn(&conn).await else {
                    let _ = conn.close().await;
                    return Some((Vec::new(), Vec::new()));
                };
                if !sqlite_has_table(&conn, "operation").await {
                    let _ = conn.close().await;
                    return Some((Vec::new(), Vec::new()));
                }

                let limit = MAX_CANDIDATES as i64;
                if mode == OperationCompletionMode::RevertParent {
                    let mut target_parents = Vec::new();
                    if let Some(op_ref) = load_parents.as_deref()
                        && sqlite_has_table(&conn, "operation_parent").await
                    {
                        let target_op_id: Option<String> = if let Some(rest) =
                            op_ref.strip_prefix("@{")
                            && let Some(num_str) = rest.strip_suffix('}')
                            && let Ok(index) = num_str.parse::<i64>()
                        {
                            conn.query_one_raw(Statement::from_sql_and_values(
                                conn.get_database_backend(),
                                "SELECT op_id FROM operation \
                                 WHERE repo_id = ? \
                                 ORDER BY end_ts DESC, start_ts DESC, op_id DESC \
                                 LIMIT 1 OFFSET ?",
                                [repo_id.clone().into(), index.into()],
                            ))
                            .await
                            .ok()
                            .flatten()
                            .and_then(|row| row.try_get_by_index::<String>(0).ok())
                        } else {
                            Some(op_ref.to_string())
                        };

                        if let Some(target_op_id) = target_op_id {
                            let mut p_sql = String::from(
                                "SELECT p.parent_op_id \
                                 FROM operation_parent p \
                                 JOIN operation o ON o.op_id = p.op_id \
                                 WHERE o.repo_id = ? AND p.op_id = ?",
                            );
                            let mut p_vals: Vec<Value> =
                                vec![repo_id.clone().into(), target_op_id.into()];
                            if !prefix_owned.is_empty() {
                                let prefix_char_len = prefix_owned.chars().count() as i64;
                                p_sql.push_str(" AND substr(p.parent_op_id, 1, ?) = ?");
                                p_vals.push(prefix_char_len.into());
                                p_vals.push(prefix_owned.clone().into());
                            }
                            p_sql.push_str(" ORDER BY p.ordinal ASC LIMIT ?");
                            p_vals.push(limit.into());

                            if let Ok(p_rows) = conn
                                .query_all_raw(Statement::from_sql_and_values(
                                    conn.get_database_backend(),
                                    p_sql,
                                    p_vals,
                                ))
                                .await
                            {
                                for prow in p_rows {
                                    if let Ok(pid) = prow.try_get_by_index::<String>(0) {
                                        target_parents.push(pid);
                                    }
                                }
                            }
                        }
                    }
                    let _ = conn.close().await;
                    return Some((Vec::new(), target_parents));
                }

                if matches!(
                    mode,
                    OperationCompletionMode::Undo | OperationCompletionMode::Redo
                ) && !sqlite_has_table(&conn, "operation_head").await
                {
                    let _ = conn.close().await;
                    return Some((Vec::new(), Vec::new()));
                }

                // Rank all repository operations in canonical newest-first order (matching
                // `src/command/op.rs::resolve_op_ref` and `idx_operation_v2_repo_order`), then
                // filter by mode eligibility and exact prefix BEFORE applying `LIMIT ?`.
                let mut sql = String::from(
                    "WITH ranked AS ( \
                        SELECT ROW_NUMBER() OVER (ORDER BY end_ts DESC, start_ts DESC, op_id DESC) - 1 AS history_index, \
                               op_id, kind, status, command_name, worktree_id, scope_provenance, restorable \
                        FROM operation \
                        WHERE repo_id = ? \
                     ) \
                     SELECT history_index, op_id, status, command_name \
                     FROM ranked \
                     WHERE 1 = 1",
                );
                let mut values: Vec<Value> = vec![repo_id.clone().into()];
                match mode {
                    OperationCompletionMode::Show => {}
                    OperationCompletionMode::Restore => {
                        sql.push_str(
                            " AND restorable != 0 \
                              AND status = 'success' \
                              AND scope_provenance = 'declared' \
                              AND COALESCE(worktree_id, 'main') = ?",
                        );
                        values.push(current_wt.into());
                    }
                    OperationCompletionMode::Undo => {
                        sql.push_str(
                            " AND status = 'success' \
                              AND EXISTS (SELECT 1 FROM operation_head h WHERE h.repo_id = ? AND h.op_id = ranked.op_id)",
                        );
                        values.push(repo_id.clone().into());
                    }
                    OperationCompletionMode::Redo => {
                        sql.push_str(
                            " AND kind = 'undo' \
                              AND status = 'success' \
                              AND EXISTS (SELECT 1 FROM operation_head h WHERE h.repo_id = ? AND h.op_id = ranked.op_id)",
                        );
                        values.push(repo_id.clone().into());
                    }
                    OperationCompletionMode::Revert => {
                        sql.push_str(" AND status = 'success'");
                    }
                    OperationCompletionMode::RevertParent => unreachable!(),
                }
                if !prefix_owned.is_empty() {
                    let prefix_char_len = prefix_owned.chars().count() as i64;
                    sql.push_str(
                        " AND (substr(op_id, 1, ?) = ? OR substr('@{' || history_index || '}', 1, ?) = ?)",
                    );
                    values.push(prefix_char_len.into());
                    values.push(prefix_owned.clone().into());
                    values.push(prefix_char_len.into());
                    values.push(prefix_owned.into());
                }
                sql.push_str(" ORDER BY history_index ASC LIMIT ?");
                values.push(limit.into());

                let rows = conn
                    .query_all_raw(Statement::from_sql_and_values(
                        conn.get_database_backend(),
                        sql,
                        values,
                    ))
                    .await
                    .ok()?;

                let mut entries = Vec::with_capacity(rows.len());
                for row in rows {
                    let Ok(history_index_i64) = row.try_get_by_index::<i64>(0) else {
                        continue;
                    };
                    let Ok(history_index) = usize::try_from(history_index_i64) else {
                        continue;
                    };
                    let Ok(op_id) = row.try_get_by_index::<String>(1) else {
                        continue;
                    };
                    let status: String = row.try_get_by_index(2).unwrap_or_default();
                    let command_name: String = row.try_get_by_index(3).unwrap_or_default();
                    entries.push(OpHistoryRow {
                        history_index,
                        op_id,
                        status,
                        command_name,
                    });
                }

                let _ = conn.close().await;
                Some((entries, Vec::new()))
            })
            .flatten()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            use libra_core::storage::RedbCompletionOpFilter;

            let Some(repo_id) = ctx.read_repo_id_redb_sync(repo) else {
                return Some((Vec::new(), Vec::new()));
            };
            let state_store = ctx.open_redb_git_state_store(repo)?;
            let deadline = ctx.effective_provider_deadline();
            let filter = match mode {
                OperationCompletionMode::Show => RedbCompletionOpFilter::Show,
                OperationCompletionMode::Restore => RedbCompletionOpFilter::Restore {
                    worktree_id: current_wt,
                },
                OperationCompletionMode::Undo => RedbCompletionOpFilter::Undo,
                OperationCompletionMode::Redo => RedbCompletionOpFilter::Redo,
                OperationCompletionMode::Revert => RedbCompletionOpFilter::Revert,
                OperationCompletionMode::RevertParent => RedbCompletionOpFilter::RevertParent,
            };
            let history = state_store
                .load_operation_history_bounded_sync(
                    &repo_id,
                    MAX_CANDIDATES,
                    filter,
                    prefix,
                    load_parents_for_ref,
                    deadline,
                )
                .ok()??;

            let entries = history
                .entries
                .into_iter()
                .map(|(idx, rec)| OpHistoryRow {
                    history_index: idx,
                    op_id: rec.op_id,
                    status: rec.status,
                    command_name: rec.command_name.unwrap_or_default(),
                })
                .collect();

            Some((entries, history.target_parents))
        }
    }
}
