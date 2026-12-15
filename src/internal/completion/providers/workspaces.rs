//! Read-only workspace selector completion provider (CP-15).
//!
//! Preserves the documented visibility difference between:
//! - Ordinary `agent workspace show <workspace_id>`: strictly scoped to the current
//!   repository's `libra.repoid` (hides foreign-repo records).
//! - Diagnostic `worktree doctor [workspace_id]`: exposes the broader cross-`repo_id`
//!   diagnostic scope so operators can inspect stale/orphaned records from earlier
//!   repository identities (narrowing to active-lease current-repo workspaces only when
//!   `--adopt-capture-session` is present).
//!
//! Strictly read-only: never adopts, repairs, or mutates workspace records.

use clap_complete::engine::CompletionCandidate;
use sea_orm::{ConnectionTrait, Statement, Value};

use crate::internal::{
    completion::context::{
        CompletionContext, DiscoveredRepo, MAX_CANDIDATES, RepoStorageBackend, candidate_with_help,
        current_prefix, escape_sql_like, finalize_candidates, maybe_apply_test_delay,
        read_repo_id_from_sqlite_conn, sqlite_has_table,
    },
    db::schema::DatabaseRole,
};

/// Workspace selector completion mode attached to a CLI argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceCompletionMode {
    /// Ordinary `agent workspace show <workspace_id>` (strictly current `repo_id`).
    OrdinaryRepoScoped,
    /// Diagnostic `worktree doctor [workspace_id]` (broader cross-`repo_id` visibility).
    DoctorDiagnostic,
}

#[derive(Debug)]
struct WorkspaceSummaryRow {
    workspace_id: String,
    repo_id: String,
    kind: String,
    state: String,
}

/// Entry point invoked by [`crate::internal::completion::registry`] for workspace selectors.
pub fn complete_workspaces(
    ctx: &CompletionContext,
    mode: WorkspaceCompletionMode,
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

    let adopt_capture = mode == WorkspaceCompletionMode::DoctorDiagnostic
        && ctx.subcommand().has_arg("adopt_capture_session");
    let (current_repo_id, rows) =
        load_workspace_rows(ctx, &repo, mode, adopt_capture, prefix).unwrap_or_default();

    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let is_current_repo = current_repo_id
            .as_deref()
            .is_some_and(|rid| rid == row.repo_id);
        let state = safe_workspace_state(&row.state);
        let kind = safe_workspace_kind(&row.kind);
        let help = if mode == WorkspaceCompletionMode::DoctorDiagnostic && !is_current_repo {
            format!("{state} ({kind}, foreign repo)")
        } else {
            format!("{state} ({kind})")
        };
        out.push(candidate_with_help(row.workspace_id, Some(&help)));
    }

    finalize_candidates(out, prefix, false)
}

fn load_workspace_rows(
    ctx: &CompletionContext,
    repo: &DiscoveredRepo,
    mode: WorkspaceCompletionMode,
    adopt_capture: bool,
    prefix: &str,
) -> Option<(Option<String>, Vec<WorkspaceSummaryRow>)> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    match &repo.backend {
        RepoStorageBackend::Sqlite { db_path } => {
            let db_path = db_path.clone();
            let prefix_owned = prefix.to_string();
            ctx.block_on_bounded(async move {
                let conn = ctx
                    .open_sqlite_readonly_checked(&db_path, DatabaseRole::Repository)
                    .await?;
                let current_repo_id = read_repo_id_from_sqlite_conn(&conn).await;
                if !sqlite_has_table(&conn, "workspace_record").await {
                    let _ = conn.close().await;
                    return Some((current_repo_id, Vec::new()));
                }

                let repo_scoped = mode == WorkspaceCompletionMode::OrdinaryRepoScoped
                    || (mode == WorkspaceCompletionMode::DoctorDiagnostic && adopt_capture);
                let mut clauses: Vec<&'static str> = Vec::new();
                let mut params: Vec<Value> = Vec::new();
                if repo_scoped {
                    let Some(repo_id) = current_repo_id.as_deref() else {
                        let _ = conn.close().await;
                        return Some((None, Vec::new()));
                    };
                    clauses.push("repo_id = ?");
                    params.push(repo_id.into());
                }
                if !prefix_owned.is_empty() {
                    clauses
                        .push("workspace_id LIKE ? ESCAPE '\\' AND substr(workspace_id, 1, ?) = ?");
                    params.push(format!("{}%", escape_sql_like(&prefix_owned)).into());
                    params.push((prefix_owned.chars().count() as i64).into());
                    params.push(prefix_owned.into());
                }
                if mode == WorkspaceCompletionMode::DoctorDiagnostic && adopt_capture {
                    clauses.push(
                        "state IN ('provisioning', 'active', 'releasing') \
                         AND lease_owner IS NOT NULL \
                         AND lease_fence > 0 \
                         AND lease_expires_at IS NOT NULL AND lease_expires_at > ?",
                    );
                    params.push(now_ms.into());
                }
                params.push((MAX_CANDIDATES as i64).into());
                let where_sql = if clauses.is_empty() {
                    String::new()
                } else {
                    format!(" WHERE {}", clauses.join(" AND "))
                };
                let sql = format!(
                    "SELECT workspace_id, repo_id, kind, state \
                     FROM workspace_record{where_sql} \
                     ORDER BY workspace_id ASC LIMIT ?"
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
                    let Ok(workspace_id) = row.try_get_by_index::<String>(0) else {
                        continue;
                    };
                    let repo_id: String = row.try_get_by_index(1).unwrap_or_default();
                    let kind: String = row.try_get_by_index(2).unwrap_or_default();
                    let state: String = row.try_get_by_index(3).unwrap_or_default();
                    out.push(WorkspaceSummaryRow {
                        workspace_id,
                        repo_id,
                        kind,
                        state,
                    });
                }
                let _ = conn.close().await;
                Some((current_repo_id, out))
            })
            .flatten()
        }
        #[cfg(feature = "storage-redb")]
        RepoStorageBackend::Redb { .. } => {
            let current_repo_id = ctx.read_repo_id_redb_sync(repo);
            let state_store = ctx.open_redb_git_state_store(repo)?;
            let deadline = ctx.effective_provider_deadline();
            let repo_filter = match mode {
                WorkspaceCompletionMode::OrdinaryRepoScoped => {
                    let Some(repo_id) = current_repo_id.as_deref() else {
                        return Some((None, Vec::new()));
                    };
                    Some(repo_id)
                }
                WorkspaceCompletionMode::DoctorDiagnostic if adopt_capture => {
                    let Some(repo_id) = current_repo_id.as_deref() else {
                        return Some((None, Vec::new()));
                    };
                    Some(repo_id)
                }
                WorkspaceCompletionMode::DoctorDiagnostic => None,
            };
            let only_active_lease_now_ms = (mode == WorkspaceCompletionMode::DoctorDiagnostic
                && adopt_capture)
                .then_some(now_ms);
            let records = state_store
                .list_workspaces_for_completion_bounded_sync(
                    repo_filter,
                    prefix,
                    only_active_lease_now_ms,
                    MAX_CANDIDATES,
                    deadline,
                )
                .ok()??;

            let mut out = Vec::with_capacity(records.len());
            for rec in records {
                out.push(WorkspaceSummaryRow {
                    workspace_id: rec.workspace_id,
                    repo_id: rec.repo_id,
                    kind: rec.kind.as_str().to_string(),
                    state: rec.state.as_str().to_string(),
                });
            }
            Some((current_repo_id, out))
        }
    }
}

fn safe_workspace_state(raw: &str) -> &'static str {
    match raw {
        "provisioning" => "provisioning",
        "active" => "active",
        "releasing" => "releasing",
        "released" => "released",
        "orphaned" => "orphaned",
        _ => "unknown",
    }
}

fn safe_workspace_kind(raw: &str) -> &'static str {
    match raw {
        "linked" => "linked",
        "task_copy" => "task_copy",
        "task_fuse" => "task_fuse",
        "remote" => "remote",
        _ => "unknown",
    }
}
