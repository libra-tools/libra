//! Read-only captured session selector completion provider (CP-13).
//!
//! Enforces handler-specific identity/worktree scope and lifecycle rules:
//! - `agent session show` / `agent checkpoint list --session` / `agent skill * --session`:
//!   all captured sessions in the repository capture catalog.
//! - `agent graph <session>`: honors `--repo <PATH>` and excludes erased import tombstones.
//! - `agent session stop`: scoped to current worktree (`scope_state = 'scoped'`) and
//!   non-stopped, non-quarantined states (`active`, `pending`, `condensed`).
//! - `agent session resume`: scoped to current worktree (`scope_state = 'scoped'`) and
//!   `stopped` state only.
//! - `agent session derive-tool-calls`: reads JSONL session IDs strictly from
//!   `<common_storage>/sessions/agent/` without reading transcript contents.
//! - `worktree doctor --adopt-capture-session`: legacy unscoped (`legacy_unknown`) sessions.
//!
//! Descriptions include only structured metadata (`agent_kind`, `state`) and never emit
//! transcript, prompt, or untrusted `metadata_json` payloads.

use std::path::Path;

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::internal::completion::{
    context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, escape_sql_like, finalize_candidates, maybe_apply_test_delay,
        sqlite_table_exists_strict,
    },
    providers::agents::normalize_agent_slug,
};

/// Session selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCompletionMode {
    /// Any captured session in the repository catalog (`session show`, `checkpoint list --session`, `skill --session`).
    AllCaptured,
    /// `agent graph <session>` (honors `--repo <PATH>` and excludes import tombstones).
    GraphTarget,
    /// `agent session stop <session_id>` (current worktree `scoped` + active/pending/condensed).
    Stoppable,
    /// `agent session resume <session_id>` (current worktree `scoped` + `stopped` only).
    Resumable,
    /// `agent session derive-tool-calls <session_id>` (JSONL directory IDs under `<storage>/sessions/agent/`).
    DeriveToolCalls,
    /// `worktree doctor <ws> --adopt-capture-session <session_id>` (`scope_state = 'legacy_unknown'`).
    LegacyAdoption,
}

#[derive(Debug)]
struct SessionSummaryRow {
    session_id: String,
    agent_kind: String,
    state: String,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for session selectors.
pub fn complete_sessions(
    ctx: &CompletionContext,
    mode: SessionCompletionMode,
    current: &std::ffi::OsStr,
) -> Vec<CompletionCandidate> {
    maybe_apply_test_delay();
    if ctx.is_expired() {
        return Vec::new();
    }
    let Some(prefix) = current_prefix(current) else {
        return Vec::new();
    };

    let repo = if mode == SessionCompletionMode::GraphTarget
        && let Some(repo_opt) = ctx.subcommand().last_option_value("repo")
    {
        ctx.discover_repo_at(Path::new(repo_opt))
    } else {
        ctx.discover_repo()
    };
    let Some(repo) = repo else {
        return Vec::new();
    };

    if mode == SessionCompletionMode::DeriveToolCalls {
        return complete_derive_tool_calls_sessions(ctx, &repo, prefix);
    }

    let exclude_tombstones = mode == SessionCompletionMode::GraphTarget;
    let current_wt_key = repo.worktree_storage_key().to_string();
    let prefix_owned = prefix.to_string();
    let rows = ctx
        .block_on_bounded(async move {
            load_session_rows(
                ctx,
                &repo,
                mode,
                &current_wt_key,
                &prefix_owned,
                exclude_tombstones,
            )
            .await
        })
        .flatten()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let agent = normalize_agent_slug(&row.agent_kind);
        let state = safe_session_state(&row.state);
        let help = format!("{agent} [{state}]");
        // Always emit full verbatim session_id; never truncate the inserted value.
        out.push(candidate_with_help(row.session_id, Some(&help)));
    }

    finalize_candidates(out, prefix, false)
}

fn complete_derive_tool_calls_sessions(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    prefix: &str,
) -> Vec<CompletionCandidate> {
    let sessions_root = repo.common_storage.join("sessions");
    let sessions_dir = sessions_root.join("agent");
    let Ok(entries) = std::fs::read_dir(&sessions_dir) else {
        return Vec::new();
    };
    // Filter by `prefix` during traversal and maintain only the lexicographically smallest
    // `MAX_CANDIDATES` matching session IDs so directory iteration order can never omit a match.
    let mut top: std::collections::BTreeMap<String, &'static str> =
        std::collections::BTreeMap::new();
    for entry in entries.flatten() {
        if ctx.is_expired() {
            return Vec::new();
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let raw_name = entry.file_name();
        let Some(name) = raw_name.to_str() else {
            continue;
        };
        let matched = if file_type.is_dir() && !name.is_empty() && !name.starts_with('.') {
            Some((name, "agent JSONL session"))
        } else if file_type.is_file()
            && let Some(stem) = name.strip_suffix(".json")
            && !stem.is_empty()
            && !stem.starts_with('.')
        {
            Some((stem, "agent session file"))
        } else {
            None
        };
        if let Some((candidate_name, help)) = matched
            && candidate_name.starts_with(prefix)
        {
            top.entry(candidate_name.to_string()).or_insert(help);
            if top.len() > MAX_CANDIDATES {
                let _ = top.pop_last();
            }
        }
    }
    let out: Vec<CompletionCandidate> = top
        .into_iter()
        .map(|(name, help)| candidate_with_help(name, Some(help)))
        .collect();
    finalize_candidates(out, prefix, true)
}

#[cfg(feature = "storage-redb")]
fn session_matches_mode(
    mode: SessionCompletionMode,
    current_wt_key: &str,
    scope_state: &str,
    worktree_id: Option<&str>,
    state: &str,
) -> bool {
    match mode {
        SessionCompletionMode::AllCaptured | SessionCompletionMode::GraphTarget => true,
        SessionCompletionMode::Stoppable => {
            scope_state == "scoped"
                && worktree_id.unwrap_or("") == current_wt_key
                && matches!(state, "active" | "pending" | "condensed")
        }
        SessionCompletionMode::Resumable => {
            scope_state == "scoped"
                && worktree_id.unwrap_or("") == current_wt_key
                && state == "stopped"
        }
        SessionCompletionMode::LegacyAdoption => scope_state == "legacy_unknown",
        SessionCompletionMode::DeriveToolCalls => false,
    }
}

async fn load_session_rows(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    mode: SessionCompletionMode,
    current_wt_key: &str,
    prefix: &str,
    exclude_tombstones: bool,
) -> Option<Vec<SessionSummaryRow>> {
    match &repo.backend {
        RepoStorageBackend::Sqlite { .. } => {
            let conn = ctx
                .open_sqlite_capture_readonly(repo, "agent_session")
                .await?;
            let has_scope_cols = sqlite_column_exists(&conn, "agent_session", "scope_state").await;
            let has_tombstones = if exclude_tombstones {
                // Strictly fail closed if `sqlite_master` lookup fails, or if the database's
                // applied schema version requires `agent_import_tombstone` (`>= 2026071403`)
                // yet the table is missing (indicating a damaged/tampered capture database).
                const IMPORT_TOMBSTONE_SCHEMA_VERSION: i64 = 2026071403;
                match sqlite_table_exists_strict(&conn, "agent_import_tombstone").await {
                    Some(true) => true,
                    Some(false) => {
                        let max_ver = sqlite_max_schema_version_strict(&conn).await;
                        match max_ver {
                            Some(ver) if ver < IMPORT_TOMBSTONE_SCHEMA_VERSION => false,
                            _ => {
                                let _ = conn.close().await;
                                return None;
                            }
                        }
                    }
                    None => {
                        let _ = conn.close().await;
                        return None;
                    }
                }
            } else {
                false
            };

            if !has_scope_cols
                && matches!(
                    mode,
                    SessionCompletionMode::Stoppable | SessionCompletionMode::Resumable
                )
            {
                let _ = conn.close().await;
                return Some(Vec::new());
            }

            let mut clauses: Vec<&'static str> = Vec::new();
            let mut params: Vec<Value> = Vec::new();
            if !prefix.is_empty() {
                clauses.push("session_id LIKE ? ESCAPE '\\' AND substr(session_id, 1, ?) = ?");
                params.push(format!("{}%", escape_sql_like(prefix)).into());
                params.push((prefix.chars().count() as i64).into());
                params.push(prefix.into());
            }
            if has_tombstones {
                clauses.push(
                    "NOT EXISTS (SELECT 1 FROM agent_import_tombstone t WHERE t.erased_session_id = agent_session.session_id)",
                );
            }
            match mode {
                SessionCompletionMode::AllCaptured | SessionCompletionMode::GraphTarget => {}
                SessionCompletionMode::Stoppable => {
                    clauses.push(
                        "scope_state = 'scoped' AND COALESCE(worktree_id, '') = ? AND state IN ('active', 'pending', 'condensed')",
                    );
                    params.push(current_wt_key.into());
                }
                SessionCompletionMode::Resumable => {
                    clauses.push(
                        "scope_state = 'scoped' AND COALESCE(worktree_id, '') = ? AND state = 'stopped'",
                    );
                    params.push(current_wt_key.into());
                }
                SessionCompletionMode::LegacyAdoption => {
                    if has_scope_cols {
                        clauses.push("scope_state = 'legacy_unknown'");
                    }
                }
                SessionCompletionMode::DeriveToolCalls => {
                    let _ = conn.close().await;
                    return Some(Vec::new());
                }
            }

            let limit = MAX_CANDIDATES as i64;
            params.push(limit.into());
            let where_sql = if clauses.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", clauses.join(" AND "))
            };
            let sql = format!(
                "SELECT session_id, agent_kind, state FROM agent_session{where_sql} \
                 ORDER BY started_at DESC, session_id ASC LIMIT ?"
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
                let Ok(session_id) = row.try_get_by_index::<String>(0) else {
                    continue;
                };
                let agent_kind: String = row.try_get_by_index(1).unwrap_or_default();
                let state: String = row.try_get_by_index(2).unwrap_or_default();
                out.push(SessionSummaryRow {
                    session_id,
                    agent_kind,
                    state,
                });
            }
            let _ = conn.close().await;
            Some(out)
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let store = ctx.open_redb_capture_store(repo).await?;
            let deadline = ctx.effective_provider_deadline();
            let sessions = store
                .list_sessions_matching_bounded_sync(
                    prefix,
                    exclude_tombstones,
                    MAX_CANDIDATES,
                    deadline,
                    |rec| {
                        session_matches_mode(
                            mode,
                            current_wt_key,
                            rec.scope_state.as_str(),
                            rec.worktree_id.as_deref(),
                            rec.state.as_str(),
                        )
                    },
                )
                .ok()??;
            let mut out = Vec::with_capacity(sessions.len());
            for rec in sessions {
                out.push(SessionSummaryRow {
                    session_id: rec.session_id,
                    agent_kind: rec.agent_kind.as_str().to_string(),
                    state: rec.state.as_str().to_string(),
                });
            }
            Some(out)
        }
    }
}

async fn sqlite_max_schema_version_strict(conn: &sea_orm::DatabaseConnection) -> Option<i64> {
    let row = conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT MAX(version) FROM schema_versions".to_string(),
        ))
        .await
        .ok()??;
    row.try_get_by_index::<Option<i64>>(0).ok().flatten()
}

async fn sqlite_column_exists(
    conn: &sea_orm::DatabaseConnection,
    table: &str,
    column: &str,
) -> bool {
    let sql = format!("PRAGMA table_info({table})");
    let Ok(rows) = conn
        .query_all_raw(Statement::from_string(conn.get_database_backend(), sql))
        .await
    else {
        return false;
    };
    rows.into_iter()
        .any(|row| row.try_get_by_index::<String>(1).ok().as_deref() == Some(column))
}

fn safe_session_state(raw: &str) -> &'static str {
    match raw {
        "active" => "active",
        "stopped" => "stopped",
        "pending" => "pending",
        "condensed" => "condensed",
        "quarantined" => "quarantined",
        _ => "unknown",
    }
}
