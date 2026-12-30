//! Persist projected `Episode` rows into the zero-authority projection tables.
//!
//! All writes go through the `memory_episode` / `memory_episode_evidence` /
//! `memory_episode_path` tables created by DM-01 / DM-10. Each insert is an
//! idempotent upsert, so `rebuild` and incremental convergence never duplicate
//! rows (GC-DM-01).

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TransactionTrait};

use super::{episode::Episode, error::MemoryError};

/// Publish the complete batch atomically, including every evidence and path row.
/// A failed write leaves the previously committed projection unchanged.
pub async fn project_episodes(
    conn: &DatabaseConnection,
    episodes: &[Episode],
) -> Result<(), MemoryError> {
    let transaction = conn.begin().await?;
    let indexed = super::fts::write_index_present(&transaction).await?;
    for episode in episodes {
        project_episode(&transaction, indexed, episode).await?;
    }
    transaction.commit().await?;
    Ok(())
}

async fn project_episode<C: ConnectionTrait>(
    conn: &C,
    indexed: bool,
    episode: &Episode,
) -> Result<(), MemoryError> {
    let backend = conn.get_database_backend();
    // REPLACE can displace two distinct parents. OR returns a shared
    // victim once, before either cascade can destroy its original columns.
    let victims = conn
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT episode_id,repo_id FROM memory_episode WHERE episode_id COLLATE BINARY=? \
         OR (repo_id COLLATE BINARY=? AND source_kind COLLATE BINARY=? AND source_key COLLATE BINARY=?)",
            [
                episode.episode_id.clone().into(),
                episode.repo_id.clone().into(),
                episode.source_kind.as_str().into(),
                episode.source_key.clone().into(),
            ],
        ))
        .await?;
    for victim in victims {
        if victim.try_get::<String>("", "repo_id")? != episode.repo_id {
            return Err(MemoryError::Projection(
                "cannot replace another repository's Memory episode".into(),
            ));
        }
        let id: String = victim.try_get("", "episode_id")?;
        super::fts::fts_delete_search_doc_for_episode(conn, indexed, &id).await?;
    }

    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "INSERT OR REPLACE INTO `memory_episode` \
         (`episode_id`, `repo_id`, `source_kind`, `source_key`, `outcome`, `actor`, \
          `started_at`, `ended_at`, `anchor_commit`, `change_id`, `title`, `body`, \
          `content_digest`, `producer`, `rules_version`) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        [
            episode.episode_id.clone().into(),
            episode.repo_id.clone().into(),
            episode.source_kind.as_str().into(),
            episode.source_key.clone().into(),
            episode.outcome.as_str().into(),
            episode.actor.clone().into(),
            episode.started_at.into(),
            episode.ended_at.into(),
            episode.anchor_commit.clone().into(),
            episode.change_id.clone().into(),
            episode.title.clone().into(),
            episode.body.clone().into(),
            episode.content_digest.clone().into(),
            episode.producer.as_ref().into(),
            episode.rules_version.into(),
        ],
    ))
    .await?;

    for (ordinal, evidence) in episode.evidence.iter().enumerate() {
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_episode_evidence` \
             (`episode_id`, `ordinal`, `kind`, `ref_id`, `link_confidence`, `resolution_status`) \
             VALUES (?, ?, ?, ?, ?, ?)",
            [
                episode.episode_id.clone().into(),
                (ordinal as i64).into(),
                evidence.kind.clone().into(),
                evidence.ref_id.clone().into(),
                evidence.link_confidence.clone().into(),
                evidence.resolution_status.clone().into(),
            ],
        ))
        .await?;
    }

    for path in &episode.paths {
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_episode_path` \
             (`episode_id`, `code_path`, `change_kind`, `blob_oid_at_end`, `ended_at`) \
             VALUES (?, ?, ?, ?, ?)",
            [
                episode.episode_id.clone().into(),
                path.code_path.clone().into(),
                path.change_kind.clone().into(),
                path.blob_oid_at_end.clone().into(),
                path.ended_at.into(),
            ],
        ))
        .await?;
    }

    let paths_text = episode
        .paths
        .iter()
        .map(|path| super::paths::quote_code_path(&path.code_path))
        .collect::<Vec<_>>()
        .join(" ");
    super::fts::fts_insert_search_doc(
        conn,
        indexed,
        &episode.episode_id,
        &episode.title,
        &episode.body,
        &paths_text,
    )
    .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// plan-20260926 DM-13: freshness, horizon window and rebuild equivalence.
// ---------------------------------------------------------------------------

use crate::internal::ai::memory::derive_commit::derive_commit_episodes;

/// A deterministic fingerprint over the horizon-window operation set, NOT over
/// `max(end_ts)`. Terminalizations land in-place; a same-ms replacement or a
/// late terminalization below an existing `max(end_ts)` changes the set, so a
/// `max`-only fingerprint would miss it (AC `freshness_detects_*`).
pub fn commit_fingerprint(operations: &[(String, String, Option<i64>)]) -> String {
    use sha2::{Digest, Sha256};
    let mut entries: Vec<String> = operations
        .iter()
        .map(|(op_id, status, end_ts)| {
            format!(
                "{op_id}\x1f{status}\x1f{}",
                end_ts.map(|v| v.to_string()).unwrap_or_default()
            )
        })
        .collect();
    entries.sort();
    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update(entry.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Report returned by a commit rebuild.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct RebuildReport {
    pub repo_id: String,
    pub projected: usize,
    pub horizon_truncated: bool,
    pub revoked_count: i64,
    pub aged_out_count: i64,
}

/// Rebuild the commit projection for `repo_id` from scratch and persist the
/// `memory_projection_state` row (GC-DM-01). The projection domain equals the
/// horizon window; rows whose change is no longer in the window are aged out,
/// and rows that no longer satisfy the terminal predicate are revoked.
/// Source-read or publication errors preserve the previous committed projection
/// and its state; no partially rebuilt generation is left in storage.
pub async fn rebuild(
    conn: &DatabaseConnection,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    // Finish source reads before replacing any committed projection. Publishing
    // rows and their state together also rolls back a late persistence failure.
    let episodes = derive_commit_episodes(conn, repo_id, horizon).await?;
    let operations = commit_operations(conn, repo_id).await?;
    let transaction = conn.begin().await?;
    let indexed = super::fts::write_index_present(&transaction).await?;

    // Clear only this repo's `commit` projected rows so commit-only rebuild
    // converges on the commit horizon window without erasing `agent_session`
    // or `agent_run` whose projection state is tracked independently.
    super::fts::fts_delete_search_docs_for_scope(&transaction, repo_id, Some("commit")).await?;
    for table in ["memory_episode_path", "memory_episode_evidence"] {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                transaction.get_database_backend(),
                format!(
                    "DELETE FROM `{table}` WHERE `{table}`.episode_id COLLATE BINARY IN \
                     (SELECT episode_id FROM `memory_episode` \
                      WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = 'commit')"
                ),
                [repo_id.to_string().into()],
            ))
            .await?;
    }
    transaction
        .execute_raw(Statement::from_sql_and_values(
            transaction.get_database_backend(),
            "DELETE FROM `memory_episode` WHERE `repo_id` = ? AND `source_kind` = 'commit'",
            [repo_id.to_string().into()],
        ))
        .await?;

    let projected = episodes.len();
    for episode in &episodes {
        project_episode(&transaction, indexed, episode).await?;
    }

    let fingerprint = commit_fingerprint(&operations);
    let horizon_truncated = projected >= horizon;
    let report = RebuildReport {
        repo_id: repo_id.to_string(),
        projected,
        horizon_truncated,
        revoked_count: 0,
        aged_out_count: 0,
    };

    transaction
        .execute_raw(Statement::from_sql_and_values(
            transaction.get_database_backend(),
            "INSERT OR REPLACE INTO `memory_projection_state` \
         (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
          `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
          `rebuilt_at`) VALUES (?, 'commit', '{}', ?, 1, 1, ?, ?, ?, \
          CAST(strftime('%s','now') AS INTEGER))",
            [
                repo_id.to_string().into(),
                fingerprint.into(),
                i64::from(horizon_truncated).into(),
                report.revoked_count.into(),
                report.aged_out_count.into(),
            ],
        ))
        .await?;

    super::fts::fts_sync_after_rebuild_in_txn(&transaction).await?;
    transaction.commit().await?;
    Ok(report)
}

/// Read the persisted commit projection state (`meta`).
pub async fn meta(
    conn: &DatabaseConnection,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    read_meta_for_source(conn, repo_id, "commit").await
}

/// Read the persisted `agent_session` projection state (`session_meta`, DM-05).
pub async fn session_meta(
    conn: &DatabaseConnection,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    read_meta_for_source(conn, repo_id, "agent_session").await
}

/// Read the persisted `agent_run` projection state (`run_meta`, DM-07).
pub async fn run_meta(
    conn: &DatabaseConnection,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    read_meta_for_source(conn, repo_id, "agent_run").await
}

async fn read_meta_for_source<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    source_kind: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    Ok(conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT fingerprint, horizon_truncated, revoked_count, aged_out_count \
             FROM `memory_projection_state` WHERE repo_id = ? AND source_kind = ?",
            [repo_id.to_string().into(), source_kind.to_string().into()],
        ))
        .await?
        .map(|row| {
            let fingerprint: String = row.try_get("", "fingerprint").unwrap_or_default();
            let horizon_truncated: i64 = row.try_get("", "horizon_truncated").unwrap_or(0);
            let revoked_count: i64 = row.try_get("", "revoked_count").unwrap_or(0);
            let aged_out_count: i64 = row.try_get("", "aged_out_count").unwrap_or(0);
            (
                fingerprint,
                horizon_truncated == 1,
                revoked_count,
                aged_out_count,
            )
        }))
}

async fn delete_episode_sqlite<C: ConnectionTrait>(
    conn: &C,
    indexed: bool,
    episode_id: &str,
) -> Result<(), MemoryError> {
    let backend = conn.get_database_backend();
    super::fts::fts_delete_search_doc_for_episode(conn, indexed, episode_id).await?;
    for table in [
        "memory_episode_path",
        "memory_episode_evidence",
        "memory_episode",
    ] {
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            format!("DELETE FROM `{table}` WHERE `episode_id` COLLATE BINARY = ?"),
            [episode_id.to_string().into()],
        ))
        .await?;
    }
    Ok(())
}

/// Incrementally reconcile `agent_session` Episodes in SQLite against `capture_conn`
/// within `horizon` (plan-20260926 DM-05, GC-DM-03).
///
/// Deletes previously projected `agent_session` Episodes that are either:
/// - **revoked**: no longer satisfy the terminal emitting predicate (e.g. `resume`
///   set `state = 'active'`, `stopped_at = NULL`), incrementing `revoked_count`; or
/// - **aged out**: still terminal but displaced outside the top-`horizon` window,
///   incrementing `aged_out_count`.
///
/// Converges to the exact same 4-table projection as a clean same-horizon rebuild.
pub async fn sync_agent_sessions<C: ConnectionTrait>(
    proj_conn: &DatabaseConnection,
    capture_conn: &C,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let derivation =
        super::derive_agent_session::derive_agent_session_episodes(capture_conn, repo_id, horizon)
            .await?;
    let window_keys: HashSet<&str> = derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let transaction = proj_conn.begin().await?;
    let indexed = super::fts::write_index_present(&transaction).await?;
    let backend = transaction.get_database_backend();

    let existing_rows = transaction
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT episode_id, source_key FROM `memory_episode` \
             WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = 'agent_session'",
            [repo_id.to_string().into()],
        ))
        .await?;

    let mut revoked_count = 0_i64;
    let mut aged_out_count = 0_i64;
    for row in existing_rows {
        let ep_id: String = row.try_get("", "episode_id").unwrap_or_default();
        let source_key: String = row.try_get("", "source_key").unwrap_or_default();
        if !window_keys.contains(source_key.as_str()) {
            if derivation.all_emitting_session_ids.contains(&source_key) {
                aged_out_count += 1;
            } else {
                revoked_count += 1;
            }
            delete_episode_sqlite(&transaction, indexed, &ep_id).await?;
        }
    }

    for episode in &derivation.episodes {
        project_episode(&transaction, indexed, episode).await?;
    }

    transaction
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_projection_state` \
             (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
              `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
              `rebuilt_at`) VALUES (?, 'agent_session', '{}', ?, 1, 1, ?, ?, ?, \
              CAST(strftime('%s','now') AS INTEGER))",
            [
                repo_id.to_string().into(),
                derivation.fingerprint.into(),
                i64::from(derivation.horizon_truncated).into(),
                revoked_count.into(),
                aged_out_count.into(),
            ],
        ))
        .await?;

    transaction.commit().await?;
    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: derivation.episodes.len(),
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
    })
}

/// Incrementally reconcile `agent_run` (`review` / `investigate`) Episodes in
/// SQLite against `<libra_dir>/sessions/agent-runs/` within `horizon_runs`
/// `state.json` parses (plan-20260926 DM-07, GC-DM-03, GC-DM-06).
pub async fn sync_agent_runs(
    proj_conn: &DatabaseConnection,
    libra_dir: &std::path::Path,
    repo_id: &str,
    horizon_runs: usize,
    state_parse_counter: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<RebuildReport, MemoryError> {
    sync_agent_runs_with_dir_cap(
        proj_conn,
        libra_dir,
        repo_id,
        horizon_runs,
        super::derive_agent_run::MAX_RUN_DIR_ENTRIES,
        state_parse_counter,
    )
    .await
}

/// Incrementally reconcile `agent_run` Episodes in SQLite with an explicit
/// `max_dir_entries` scan ceiling. Fails closed before starting any write
/// transaction if the directory exceeds `max_dir_entries`.
pub(crate) async fn sync_agent_runs_with_dir_cap(
    proj_conn: &DatabaseConnection,
    libra_dir: &std::path::Path,
    repo_id: &str,
    horizon_runs: usize,
    max_dir_entries: usize,
    state_parse_counter: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let derivation = super::derive_agent_run::derive_agent_run_episodes_with_dir_cap(
        libra_dir,
        repo_id,
        horizon_runs,
        max_dir_entries,
        state_parse_counter,
    )?;
    let window_keys: HashSet<&str> = derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let transaction = proj_conn.begin().await?;
    let indexed = super::fts::write_index_present(&transaction).await?;
    let backend = transaction.get_database_backend();

    let existing_rows = transaction
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT episode_id, source_key FROM `memory_episode` \
             WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = 'agent_run'",
            [repo_id.to_string().into()],
        ))
        .await?;

    let mut revoked_count = 0_i64;
    let mut aged_out_count = 0_i64;
    for row in existing_rows {
        let ep_id: String = row.try_get("", "episode_id").unwrap_or_default();
        let source_key: String = row.try_get("", "source_key").unwrap_or_default();
        if !window_keys.contains(source_key.as_str()) {
            match super::derive_agent_run::classify_displaced_run(
                libra_dir,
                &source_key,
                derivation.horizon_truncated,
                &derivation.non_terminal_run_ids,
            ) {
                super::derive_agent_run::DisplacedRunDisposition::Revoked => revoked_count += 1,
                super::derive_agent_run::DisplacedRunDisposition::AgedOut => aged_out_count += 1,
            }
            delete_episode_sqlite(&transaction, indexed, &ep_id).await?;
        }
    }

    for episode in &derivation.episodes {
        project_episode(&transaction, indexed, episode).await?;
    }

    transaction
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_projection_state` \
             (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
              `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
              `rebuilt_at`) VALUES (?, 'agent_run', '{}', ?, 1, 1, ?, ?, ?, \
              CAST(strftime('%s','now') AS INTEGER))",
            [
                repo_id.to_string().into(),
                derivation.fingerprint.into(),
                i64::from(derivation.horizon_truncated).into(),
                revoked_count.into(),
                aged_out_count.into(),
            ],
        ))
        .await?;

    transaction.commit().await?;
    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: derivation.episodes.len(),
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
    })
}

/// Rebuild `commit`, `agent_session`, and (when `libra_dir` is provided)
/// `agent_run` projections atomically in SQLite, maintaining the FTS5 index
/// inside the same transaction (plan-20260926 DM-04/DM-05/DM-07/DM-08).
pub async fn rebuild_all_with_runs<C: ConnectionTrait>(
    proj_conn: &DatabaseConnection,
    capture_conn: Option<&C>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon: usize,
    horizon_runs: usize,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let commit_episodes = derive_commit_episodes(proj_conn, repo_id, horizon).await?;
    let operations = commit_operations(proj_conn, repo_id).await?;
    let session_derivation = match capture_conn {
        Some(conn) => {
            super::derive_agent_session::derive_agent_session_episodes(conn, repo_id, horizon)
                .await?
        }
        None => super::derive_agent_session::AgentSessionDerivation {
            episodes: Vec::new(),
            all_emitting_session_ids: HashSet::new(),
            fingerprint: super::derive_agent_session::empty_agent_session_fingerprint(),
            horizon_truncated: false,
        },
    };
    let run_derivation = match libra_dir {
        Some(dir) => {
            super::derive_agent_run::derive_agent_run_episodes(dir, repo_id, horizon_runs, None)?
        }
        None => super::derive_agent_run::AgentRunDerivation {
            episodes: Vec::new(),
            non_terminal_run_ids: HashSet::new(),
            fingerprint: super::derive_agent_run::empty_agent_run_fingerprint(),
            horizon_truncated: false,
            state_files_parsed: 0,
        },
    };

    let session_window_keys: HashSet<&str> = session_derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();
    let run_window_keys: HashSet<&str> = run_derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let transaction = proj_conn.begin().await?;
    let indexed = super::fts::write_index_present(&transaction).await?;
    let backend = transaction.get_database_backend();

    let existing_sessions = transaction
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT source_key FROM `memory_episode` \
             WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = 'agent_session'",
            [repo_id.to_string().into()],
        ))
        .await?;
    let mut session_revoked_count = 0_i64;
    let mut session_aged_out_count = 0_i64;
    for row in existing_sessions {
        let source_key: String = row.try_get("", "source_key").unwrap_or_default();
        if !session_window_keys.contains(source_key.as_str()) {
            if session_derivation
                .all_emitting_session_ids
                .contains(&source_key)
            {
                session_aged_out_count += 1;
            } else {
                session_revoked_count += 1;
            }
        }
    }

    let existing_runs = transaction
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            "SELECT source_key FROM `memory_episode` \
             WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = 'agent_run'",
            [repo_id.to_string().into()],
        ))
        .await?;
    let mut run_revoked_count = 0_i64;
    let mut run_aged_out_count = 0_i64;
    if let Some(dir) = libra_dir {
        for row in existing_runs {
            let source_key: String = row.try_get("", "source_key").unwrap_or_default();
            if !run_window_keys.contains(source_key.as_str()) {
                match super::derive_agent_run::classify_displaced_run(
                    dir,
                    &source_key,
                    run_derivation.horizon_truncated,
                    &run_derivation.non_terminal_run_ids,
                ) {
                    super::derive_agent_run::DisplacedRunDisposition::Revoked => {
                        run_revoked_count += 1
                    }
                    super::derive_agent_run::DisplacedRunDisposition::AgedOut => {
                        run_aged_out_count += 1
                    }
                }
            }
        }
    }

    super::fts::fts_delete_search_docs_for_scope(&transaction, repo_id, None).await?;
    for table in ["memory_episode_path", "memory_episode_evidence"] {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "DELETE FROM `{table}` WHERE `{table}`.episode_id COLLATE BINARY IN \
                     (SELECT episode_id FROM `memory_episode` WHERE repo_id COLLATE BINARY = ?)"
                ),
                [repo_id.to_string().into()],
            ))
            .await?;
    }
    transaction
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM `memory_episode` WHERE `repo_id` = ?",
            [repo_id.to_string().into()],
        ))
        .await?;

    for episode in &commit_episodes {
        project_episode(&transaction, indexed, episode).await?;
    }
    for episode in &session_derivation.episodes {
        project_episode(&transaction, indexed, episode).await?;
    }
    for episode in &run_derivation.episodes {
        project_episode(&transaction, indexed, episode).await?;
    }

    let commit_fp = commit_fingerprint(&operations);
    let commit_truncated = commit_episodes.len() >= horizon;
    transaction
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_projection_state` \
             (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
              `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
              `rebuilt_at`) VALUES (?, 'commit', '{}', ?, 1, 1, ?, 0, 0, \
              CAST(strftime('%s','now') AS INTEGER))",
            [
                repo_id.to_string().into(),
                commit_fp.into(),
                i64::from(commit_truncated).into(),
            ],
        ))
        .await?;

    transaction
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT OR REPLACE INTO `memory_projection_state` \
             (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
              `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
              `rebuilt_at`) VALUES (?, 'agent_session', '{}', ?, 1, 1, ?, ?, ?, \
              CAST(strftime('%s','now') AS INTEGER))",
            [
                repo_id.to_string().into(),
                session_derivation.fingerprint.into(),
                i64::from(session_derivation.horizon_truncated).into(),
                session_revoked_count.into(),
                session_aged_out_count.into(),
            ],
        ))
        .await?;

    if libra_dir.is_some() {
        transaction
            .execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT OR REPLACE INTO `memory_projection_state` \
                 (`repo_id`, `source_kind`, `cursor_json`, `fingerprint`, `rules_version`, \
                  `schema_version`, `horizon_truncated`, `revoked_count`, `aged_out_count`, \
                  `rebuilt_at`) VALUES (?, 'agent_run', '{}', ?, 1, 1, ?, ?, ?, \
                  CAST(strftime('%s','now') AS INTEGER))",
                [
                    repo_id.to_string().into(),
                    run_derivation.fingerprint.into(),
                    i64::from(run_derivation.horizon_truncated).into(),
                    run_revoked_count.into(),
                    run_aged_out_count.into(),
                ],
            ))
            .await?;
    }

    super::fts::fts_sync_after_rebuild_in_txn(&transaction).await?;
    transaction.commit().await?;
    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: commit_episodes.len()
            + session_derivation.episodes.len()
            + run_derivation.episodes.len(),
        horizon_truncated: commit_truncated
            || session_derivation.horizon_truncated
            || run_derivation.horizon_truncated,
        revoked_count: session_revoked_count + run_revoked_count,
        aged_out_count: session_aged_out_count + run_aged_out_count,
    })
}

/// Rebuild both `commit` and `agent_session` projections atomically in SQLite
/// (plan-20260926 DM-04/DM-05). Source reads complete before any table mutation.
pub async fn rebuild_all<C: ConnectionTrait>(
    proj_conn: &DatabaseConnection,
    capture_conn: Option<&C>,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    rebuild_all_with_runs(
        proj_conn,
        capture_conn,
        None,
        repo_id,
        horizon,
        super::derive_agent_run::DEFAULT_HORIZON_RUNS,
    )
    .await
}

/// Read the horizon-window operation set (op_id, status, end_ts).
async fn commit_operations<C: sea_orm::ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<Vec<(String, String, Option<i64>)>, MemoryError> {
    use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

    use crate::internal::model::{ai_operation_link, operation};

    let op_ids: Vec<String> = ai_operation_link::Entity::find()
        .filter(ai_operation_link::Column::RepoId.eq(repo_id))
        .all(conn)
        .await?
        .into_iter()
        .map(|link| link.operation_id)
        .collect();
    if op_ids.is_empty() {
        return Ok(Vec::new());
    }
    // Batch the IN clauses to stay under SQLite's bind-variable limit while
    // preserving the canonical op-id ordering.
    let mut ops: Vec<(String, String, Option<i64>)> = Vec::with_capacity(op_ids.len());
    for batch in op_ids.chunks(500) {
        let mut rows = operation::Entity::find()
            .filter(operation::Column::OpId.is_in(batch.iter().cloned()))
            .order_by_asc(operation::Column::OpId)
            .all(conn)
            .await?
            .into_iter()
            .map(|op| (op.op_id, op.status, op.end_ts))
            .collect::<Vec<_>>();
        ops.append(&mut rows);
    }
    ops.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ops)
}

// ---------------------------------------------------------------------------
// Backend-agnostic `GitStateStore` projection path (RB-23).
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn to_storage_source_kind(kind: super::episode::SourceKind) -> crate::storage::MemorySourceKind {
    match kind {
        super::episode::SourceKind::Commit => crate::storage::MemorySourceKind::Commit,
        super::episode::SourceKind::AgentSession => crate::storage::MemorySourceKind::AgentSession,
        super::episode::SourceKind::AgentRun => crate::storage::MemorySourceKind::AgentRun,
        super::episode::SourceKind::BridgeOperation => {
            crate::storage::MemorySourceKind::BridgeOperation
        }
    }
}

#[allow(dead_code)]
fn to_storage_outcome(outcome: super::episode::Outcome) -> crate::storage::MemoryOutcome {
    match outcome {
        super::episode::Outcome::Succeeded => crate::storage::MemoryOutcome::Succeeded,
        super::episode::Outcome::Failed => crate::storage::MemoryOutcome::Failed,
        super::episode::Outcome::Aborted => crate::storage::MemoryOutcome::Aborted,
        super::episode::Outcome::Partial => crate::storage::MemoryOutcome::Partial,
        super::episode::Outcome::Unknown => crate::storage::MemoryOutcome::Unknown,
    }
}

#[allow(dead_code)]
fn prepare_episode_bundle(
    episode: &Episode,
) -> Result<crate::storage::MemoryEpisodeBundle, MemoryError> {
    let ep_rec = crate::storage::MemoryEpisodeRecord {
        episode_id: episode.episode_id.clone(),
        repo_id: episode.repo_id.clone(),
        source_kind: to_storage_source_kind(episode.source_kind),
        source_key: episode.source_key.clone(),
        outcome: to_storage_outcome(episode.outcome),
        actor: episode.actor.clone(),
        started_at: episode.started_at,
        ended_at: episode.ended_at,
        anchor_commit: episode.anchor_commit.clone(),
        change_id: episode.change_id.clone(),
        title: episode.title.clone(),
        body: episode.body.clone(),
        content_digest: episode.content_digest.clone(),
        producer: episode.producer.to_string(),
        rules_version: episode.rules_version,
    };

    let mut ev_recs = Vec::with_capacity(episode.evidence.len());
    for (ordinal, edge) in episode.evidence.iter().enumerate() {
        ev_recs.push(crate::storage::MemoryEpisodeEvidenceRecord {
            episode_id: episode.episode_id.clone(),
            ordinal: i64::try_from(ordinal).unwrap_or(i64::MAX),
            kind: crate::storage::MemoryEvidenceKind::parse(&edge.kind)?,
            ref_id: edge.ref_id.clone(),
            link_confidence: crate::storage::MemoryLinkConfidence::parse(&edge.link_confidence)?,
            resolution_status: crate::storage::MemoryResolutionStatus::parse(
                &edge.resolution_status,
            )?,
        });
    }

    let mut path_recs = Vec::with_capacity(episode.paths.len());
    let mut rendered_paths = Vec::with_capacity(episode.paths.len());
    for path in &episode.paths {
        let change_kind = crate::storage::MemoryPathChangeKind::parse(&path.change_kind)?;
        rendered_paths.push(super::reader::render_code_path(&path.code_path));
        path_recs.push(crate::storage::MemoryEpisodePathRecord {
            episode_id: episode.episode_id.clone(),
            code_path: path.code_path.clone(),
            change_kind,
            blob_oid_at_end: path.blob_oid_at_end.clone(),
            ended_at: path.ended_at,
        });
    }

    Ok(crate::storage::MemoryEpisodeBundle {
        episode: ep_rec,
        evidence: ev_recs,
        paths: path_recs,
        paths_text: rendered_paths.join(" "),
    })
}

/// Persist projected `Episode` rows (including evidence, path index, and search
/// documents) atomically inside a single transaction on a backend-agnostic
/// [`crate::storage::GitStateStore`].
#[allow(dead_code)]
pub async fn project_episodes_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    episodes: &[Episode],
) -> Result<(), MemoryError> {
    let mut bundles = Vec::with_capacity(episodes.len());
    for episode in episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }
    state_store.project_memory_episodes_atomic(&bundles).await?;
    Ok(())
}

/// Rebuild the commit memory projection for `repo_id` from scratch atomically
/// on a backend-agnostic [`crate::storage::GitStateStore`].
///
/// Clears prior episodes, inserts all replacement episodes/evidence/paths/search
/// docs, and persists `memory_projection_state` inside a single storage write
/// transaction so a failure leaves the prior projection and state intact.
#[allow(dead_code)]
pub async fn rebuild_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    // Finish source reads before replacing any committed projection.
    let episodes =
        super::derive_commit::derive_commit_episodes_with_store(state_store, repo_id, horizon)
            .await?;
    let operations = commit_operations_with_store(state_store, repo_id).await?;

    let mut bundles = Vec::with_capacity(episodes.len());
    for episode in &episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }

    let projected = episodes.len();
    let fingerprint = commit_fingerprint(&operations);
    let horizon_truncated = projected >= horizon;
    let report = RebuildReport {
        repo_id: repo_id.to_string(),
        projected,
        horizon_truncated,
        revoked_count: 0,
        aged_out_count: 0,
    };

    let state = crate::storage::MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: crate::storage::MemorySourceKind::Commit,
        cursor_json: "{}".to_string(),
        fingerprint,
        rules_version: 1,
        schema_version: 1,
        horizon_truncated,
        revoked_count: report.revoked_count,
        aged_out_count: report.aged_out_count,
        rebuilt_at: chrono::Utc::now().timestamp(),
    };
    state_store
        .replace_memory_projection_atomic(
            repo_id,
            crate::storage::MemoryProjectionReplaceScope::BySourceKind(
                crate::storage::MemorySourceKind::Commit,
            ),
            &bundles,
            &[state],
        )
        .await?;

    Ok(report)
}

/// Read the persisted commit projection state metadata from a
/// [`crate::storage::GitStateStore`].
#[allow(dead_code)]
pub async fn meta_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    let state = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::Commit)
        .await?;
    Ok(state.map(|row| {
        (
            row.fingerprint,
            row.horizon_truncated,
            row.revoked_count,
            row.aged_out_count,
        )
    }))
}

/// Read the persisted `agent_session` projection state metadata from a
/// [`crate::storage::GitStateStore`] (DM-05).
pub async fn session_meta_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    let state = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::AgentSession)
        .await?;
    Ok(state.map(|row| {
        (
            row.fingerprint,
            row.horizon_truncated,
            row.revoked_count,
            row.aged_out_count,
        )
    }))
}

/// Read the persisted `agent_run` projection state metadata from a
/// [`crate::storage::GitStateStore`] (DM-07).
pub async fn run_meta_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Option<(String, bool, i64, i64)>, MemoryError> {
    let state = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::AgentRun)
        .await?;
    Ok(state.map(|row| {
        (
            row.fingerprint,
            row.horizon_truncated,
            row.revoked_count,
            row.aged_out_count,
        )
    }))
}

/// Incrementally reconcile `agent_run` Episodes on a backend-agnostic
/// [`crate::storage::GitStateStore`] against `<libra_dir>/sessions/agent-runs/`
/// within `horizon_runs` `state.json` parses (DM-07, GC-DM-03, GC-DM-06).
pub async fn sync_agent_runs_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    libra_dir: &std::path::Path,
    repo_id: &str,
    horizon_runs: usize,
    state_parse_counter: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<RebuildReport, MemoryError> {
    sync_agent_runs_with_store_and_dir_cap(
        state_store,
        libra_dir,
        repo_id,
        horizon_runs,
        super::derive_agent_run::MAX_RUN_DIR_ENTRIES,
        state_parse_counter,
    )
    .await
}

/// Incrementally reconcile `agent_run` Episodes on a backend-agnostic
/// [`crate::storage::GitStateStore`] with an explicit `max_dir_entries` scan
/// ceiling. Fails closed before mutating any committed projection if exceeded.
pub(crate) async fn sync_agent_runs_with_store_and_dir_cap(
    state_store: &dyn crate::storage::GitStateStore,
    libra_dir: &std::path::Path,
    repo_id: &str,
    horizon_runs: usize,
    max_dir_entries: usize,
    state_parse_counter: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let derivation = super::derive_agent_run::derive_agent_run_episodes_with_dir_cap(
        libra_dir,
        repo_id,
        horizon_runs,
        max_dir_entries,
        state_parse_counter,
    )?;
    let window_keys: HashSet<&str> = derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let existing = state_store.list_memory_episodes(repo_id).await?;
    let mut revoked_count = 0_i64;
    let mut aged_out_count = 0_i64;
    for old in existing {
        if old.source_kind != crate::storage::MemorySourceKind::AgentRun {
            continue;
        }
        if !window_keys.contains(old.source_key.as_str()) {
            match super::derive_agent_run::classify_displaced_run(
                libra_dir,
                &old.source_key,
                derivation.horizon_truncated,
                &derivation.non_terminal_run_ids,
            ) {
                super::derive_agent_run::DisplacedRunDisposition::Revoked => revoked_count += 1,
                super::derive_agent_run::DisplacedRunDisposition::AgedOut => aged_out_count += 1,
            }
        }
    }

    let mut bundles = Vec::with_capacity(derivation.episodes.len());
    for episode in &derivation.episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }

    let state = crate::storage::MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: crate::storage::MemorySourceKind::AgentRun,
        cursor_json: "{}".to_string(),
        fingerprint: derivation.fingerprint,
        rules_version: 1,
        schema_version: 1,
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
        rebuilt_at: chrono::Utc::now().timestamp(),
    };
    state_store
        .replace_memory_projection_atomic(
            repo_id,
            crate::storage::MemoryProjectionReplaceScope::BySourceKind(
                crate::storage::MemorySourceKind::AgentRun,
            ),
            &bundles,
            &[state],
        )
        .await?;

    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: derivation.episodes.len(),
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
    })
}

/// Incrementally reconcile `agent_session` Episodes on a backend-agnostic
/// [`crate::storage::GitStateStore`] against [`crate::storage::CaptureStore`]
/// within `horizon` (DM-05, GC-DM-03).
pub async fn sync_agent_sessions_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: &dyn crate::storage::CaptureStore,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let derivation = super::derive_agent_session::derive_agent_session_episodes_with_store(
        capture_store,
        repo_id,
        horizon,
    )
    .await?;
    let window_keys: HashSet<&str> = derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let existing = state_store.list_memory_episodes(repo_id).await?;
    let mut revoked_count = 0_i64;
    let mut aged_out_count = 0_i64;
    for old in existing {
        if old.source_kind != crate::storage::MemorySourceKind::AgentSession {
            continue;
        }
        if !window_keys.contains(old.source_key.as_str()) {
            if derivation
                .all_emitting_session_ids
                .contains(&old.source_key)
            {
                aged_out_count += 1;
            } else {
                revoked_count += 1;
            }
        }
    }

    let mut bundles = Vec::with_capacity(derivation.episodes.len());
    for episode in &derivation.episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }

    let state = crate::storage::MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: crate::storage::MemorySourceKind::AgentSession,
        cursor_json: "{}".to_string(),
        fingerprint: derivation.fingerprint,
        rules_version: 1,
        schema_version: 1,
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
        rebuilt_at: chrono::Utc::now().timestamp(),
    };
    state_store
        .replace_memory_projection_atomic(
            repo_id,
            crate::storage::MemoryProjectionReplaceScope::BySourceKind(
                crate::storage::MemorySourceKind::AgentSession,
            ),
            &bundles,
            &[state],
        )
        .await?;

    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: derivation.episodes.len(),
        horizon_truncated: derivation.horizon_truncated,
        revoked_count,
        aged_out_count,
    })
}

/// Rebuild `commit`, `agent_session`, and (when `libra_dir` is provided)
/// `agent_run` memory projections atomically on a backend-agnostic
/// [`crate::storage::GitStateStore`] + optional [`crate::storage::CaptureStore`]
/// (Redb and SQLite, DM-05/DM-07).
pub async fn rebuild_all_with_stores_and_runs(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon: usize,
    horizon_runs: usize,
) -> Result<RebuildReport, MemoryError> {
    use std::collections::HashSet;

    let commit_episodes =
        super::derive_commit::derive_commit_episodes_with_store(state_store, repo_id, horizon)
            .await?;
    let operations = commit_operations_with_store(state_store, repo_id).await?;
    let session_derivation = match capture_store {
        Some(capture) => {
            super::derive_agent_session::derive_agent_session_episodes_with_store(
                capture, repo_id, horizon,
            )
            .await?
        }
        None => super::derive_agent_session::AgentSessionDerivation {
            episodes: Vec::new(),
            all_emitting_session_ids: HashSet::new(),
            fingerprint: super::derive_agent_session::empty_agent_session_fingerprint(),
            horizon_truncated: false,
        },
    };
    let run_derivation = match libra_dir {
        Some(dir) => {
            super::derive_agent_run::derive_agent_run_episodes(dir, repo_id, horizon_runs, None)?
        }
        None => super::derive_agent_run::AgentRunDerivation {
            episodes: Vec::new(),
            non_terminal_run_ids: HashSet::new(),
            fingerprint: super::derive_agent_run::empty_agent_run_fingerprint(),
            horizon_truncated: false,
            state_files_parsed: 0,
        },
    };

    let session_window_keys: HashSet<&str> = session_derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();
    let run_window_keys: HashSet<&str> = run_derivation
        .episodes
        .iter()
        .map(|ep| ep.source_key.as_str())
        .collect();

    let existing = state_store.list_memory_episodes(repo_id).await?;
    let mut session_revoked_count = 0_i64;
    let mut session_aged_out_count = 0_i64;
    let mut run_revoked_count = 0_i64;
    let mut run_aged_out_count = 0_i64;
    for old in &existing {
        if old.source_kind == crate::storage::MemorySourceKind::AgentSession
            && !session_window_keys.contains(old.source_key.as_str())
        {
            if session_derivation
                .all_emitting_session_ids
                .contains(&old.source_key)
            {
                session_aged_out_count += 1;
            } else {
                session_revoked_count += 1;
            }
        } else if let Some(dir) = libra_dir
            && old.source_kind == crate::storage::MemorySourceKind::AgentRun
            && !run_window_keys.contains(old.source_key.as_str())
        {
            match super::derive_agent_run::classify_displaced_run(
                dir,
                &old.source_key,
                run_derivation.horizon_truncated,
                &run_derivation.non_terminal_run_ids,
            ) {
                super::derive_agent_run::DisplacedRunDisposition::Revoked => run_revoked_count += 1,
                super::derive_agent_run::DisplacedRunDisposition::AgedOut => {
                    run_aged_out_count += 1
                }
            }
        }
    }

    let mut bundles = Vec::with_capacity(
        commit_episodes.len() + session_derivation.episodes.len() + run_derivation.episodes.len(),
    );
    for episode in &commit_episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }
    for episode in &session_derivation.episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }
    for episode in &run_derivation.episodes {
        bundles.push(prepare_episode_bundle(episode)?);
    }

    let now = chrono::Utc::now().timestamp();
    let commit_truncated = commit_episodes.len() >= horizon;
    let commit_state = crate::storage::MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: crate::storage::MemorySourceKind::Commit,
        cursor_json: "{}".to_string(),
        fingerprint: commit_fingerprint(&operations),
        rules_version: 1,
        schema_version: 1,
        horizon_truncated: commit_truncated,
        revoked_count: 0,
        aged_out_count: 0,
        rebuilt_at: now,
    };

    let session_state = crate::storage::MemoryProjectionStateRecord {
        repo_id: repo_id.to_string(),
        source_kind: crate::storage::MemorySourceKind::AgentSession,
        cursor_json: "{}".to_string(),
        fingerprint: session_derivation.fingerprint,
        rules_version: 1,
        schema_version: 1,
        horizon_truncated: session_derivation.horizon_truncated,
        revoked_count: session_revoked_count,
        aged_out_count: session_aged_out_count,
        rebuilt_at: now,
    };

    let mut states = vec![commit_state, session_state];
    if libra_dir.is_some() {
        states.push(crate::storage::MemoryProjectionStateRecord {
            repo_id: repo_id.to_string(),
            source_kind: crate::storage::MemorySourceKind::AgentRun,
            cursor_json: "{}".to_string(),
            fingerprint: run_derivation.fingerprint,
            rules_version: 1,
            schema_version: 1,
            horizon_truncated: run_derivation.horizon_truncated,
            revoked_count: run_revoked_count,
            aged_out_count: run_aged_out_count,
            rebuilt_at: now,
        });
    }

    state_store
        .replace_memory_projection_atomic(
            repo_id,
            crate::storage::MemoryProjectionReplaceScope::AllForRepo,
            &bundles,
            &states,
        )
        .await?;

    Ok(RebuildReport {
        repo_id: repo_id.to_string(),
        projected: commit_episodes.len()
            + session_derivation.episodes.len()
            + run_derivation.episodes.len(),
        horizon_truncated: commit_truncated
            || session_derivation.horizon_truncated
            || run_derivation.horizon_truncated,
        revoked_count: session_revoked_count + run_revoked_count,
        aged_out_count: session_aged_out_count + run_aged_out_count,
    })
}

/// Rebuild both `commit` and `agent_session` memory projections atomically on a
/// backend-agnostic [`crate::storage::GitStateStore`] + optional
/// [`crate::storage::CaptureStore`] (Redb and SQLite).
pub async fn rebuild_all_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    repo_id: &str,
    horizon: usize,
) -> Result<RebuildReport, MemoryError> {
    rebuild_all_with_stores_and_runs(
        state_store,
        capture_store,
        None,
        repo_id,
        horizon,
        super::derive_agent_run::DEFAULT_HORIZON_RUNS,
    )
    .await
}

/// Read the horizon-window operation set `(op_id, status, end_ts)` for `repo_id`
/// via [`crate::storage::GitStateStore`].
pub(super) async fn commit_operations_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Vec<(String, String, Option<i64>)>, MemoryError> {
    let operations = state_store.list_operations(repo_id).await?;
    let mut ops: Vec<(String, String, Option<i64>)> = Vec::new();
    for (op, _) in operations {
        if let Some(link) = state_store.get_ai_operation_link(&op.op_id).await?
            && link.repo_id == repo_id
        {
            ops.push((op.op_id, op.status, op.end_ts));
        }
    }
    ops.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(ops)
}

#[cfg(test)]
mod atomicity_tests {
    use sea_orm::{Database, DatabaseConnection, DbBackend};

    use super::*;
    use crate::internal::ai::memory::{EvidenceEdge, Outcome, PathRow, SourceKind, content_digest};

    async fn database() -> DatabaseConnection {
        let db = Database::connect("sqlite::memory:").await.unwrap();
        db.execute_unprepared("PRAGMA foreign_keys = ON")
            .await
            .unwrap();
        db.execute_unprepared(include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026092901_memory_core.sql"
        )))
        .await
        .unwrap();
        db.execute_unprepared(include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026092902_memory_path_search.sql"
        )))
        .await
        .unwrap();
        db
    }

    fn episode(key: &str) -> Episode {
        let mut episode = Episode {
            episode_id: Episode::compute_episode_id("repo", SourceKind::Commit, key),
            repo_id: "repo".to_string(),
            source_kind: SourceKind::Commit,
            source_key: key.to_string(),
            outcome: Outcome::Succeeded,
            actor: None,
            started_at: 1,
            ended_at: 2,
            anchor_commit: None,
            change_id: None,
            title: format!("old {key}"),
            body: "original".to_string(),
            content_digest: String::new(),
            producer: std::borrow::Cow::Borrowed("derived-v1"),
            rules_version: 1,
            evidence: vec![EvidenceEdge {
                kind: "commit".to_string(),
                ref_id: "source".to_string(),
                link_confidence: "identity".to_string(),
                resolution_status: "resolved".to_string(),
            }],
            paths: vec![PathRow {
                code_path: b"src/lib.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some("original-blob".to_string()),
                ended_at: 2,
            }],
        };
        episode.content_digest = content_digest(&episode);
        episode
    }

    async fn snapshot(db: &DatabaseConnection) -> Vec<String> {
        let mut rows = Vec::new();
        for sql in [
            "SELECT episode_id || ':' || title || ':' || body || ':' || content_digest AS value FROM memory_episode ORDER BY episode_id",
            "SELECT episode_id || ':' || ordinal || ':' || ref_id AS value FROM memory_episode_evidence ORDER BY episode_id, ordinal",
            "SELECT episode_id || ':' || hex(code_path) || ':' || change_kind || ':' || COALESCE(blob_oid_at_end, '') AS value FROM memory_episode_path ORDER BY episode_id, code_path",
            "SELECT episode_id || ':' || title || ':' || body || ':' || paths_text AS value FROM memory_episode_search_doc ORDER BY episode_id",
            "SELECT repo_id || ':' || source_kind || ':' || fingerprint || ':' || rebuilt_at AS value FROM memory_projection_state ORDER BY repo_id, source_kind",
        ] {
            rows.push(sql.to_string());
            for row in db
                .query_all_raw(Statement::from_string(DbBackend::Sqlite, sql))
                .await
                .unwrap()
            {
                rows.push(row.try_get("", "value").unwrap());
            }
        }
        rows
    }

    async fn seed(db: &DatabaseConnection) {
        project_episodes(db, &[episode("saved")]).await.unwrap();
        db.execute_unprepared("INSERT OR REPLACE INTO memory_episode_search_doc (episode_id, title, body, paths_text) SELECT episode_id, title, body, 'src/lib.rs' FROM memory_episode").await.unwrap();
        db.execute_unprepared("INSERT INTO memory_projection_state VALUES ('repo', 'commit', '{}', 'previous-generation', 1, 1, 0, 0, 0, 123)").await.unwrap();
    }

    const PATH_SCHEMA: &str = include_str!(concat!(
        env!("LIBRA_WORKSPACE_ROOT"),
        "/sql/migrations/2026092902_memory_path_search.sql"
    ));

    #[tokio::test]
    async fn sqr450_content_metadata_and_line_endings() {
        for (from, to, valid) in [
            ("\n", "\n", true),
            ("\n", "\r\n", true),
            ("INTEGER PRIMARY KEY", "INTEGER PRIMARYKEY", false),
            ("INTEGER PRIMARY KEY", "INTEGER PRIMARY KEY DESC", false),
            ("TEXT NOT NULL UNIQUE", "TEXTNOTNULL UNIQUE", false),
            (
                "TEXT NOT NULL UNIQUE",
                "TEXT COLLATE NOCASE NOT NULL UNIQUE",
                false,
            ),
            ("ON DELETE CASCADE", "ON DELETE RESTRICT", false),
            ("`paths_text`  TEXT NOT NULL", "`paths_text`  TEXT", false),
        ] {
            let db = database().await;
            db.execute_unprepared("DROP TABLE memory_episode_search_doc")
                .await
                .unwrap();
            let ddl = PATH_SCHEMA.replace("\r\n", "\n").replace(from, to);
            db.execute_unprepared(&ddl).await.unwrap();
            let result = project_episodes(&db, &[episode("saved")]).await;
            assert_eq!(result.is_ok(), valid, "{to}: {result:?}");
            if valid {
                super::super::fts::ensure_fts_table(&db).await.unwrap();
                project_episodes(&db, &[episode("next")]).await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn sqr450_rejects_extra_replace_victims() {
        for ddl in [
            "CREATE UNIQUE INDEX extra ON memory_episode(title)",
            "CREATE UNIQUE INDEX extra ON memory_episode(title COLLATE NOCASE)",
            "CREATE UNIQUE INDEX extra ON memory_episode(title) WHERE title IS NOT NULL",
        ] {
            let db = database().await;
            seed(&db).await;
            super::super::fts::ensure_fts_table(&db).await.unwrap();
            db.execute_unprepared(ddl).await.unwrap();
            let before = snapshot(&db).await;
            let mut other = episode("other");
            other.repo_id = "foreign".into();
            other.title = episode("saved").title;
            let err = project_episodes(&db, &[other]).await.unwrap_err();
            assert!(err.to_string().contains("unexpected Memory index layout"));
            assert_eq!(before, snapshot(&db).await);
            db.execute_unprepared("INSERT INTO memory_episode_fts(memory_episode_fts,rank) VALUES('integrity-check',1)").await.unwrap();
        }
    }

    const CORE_SCHEMA: &str = include_str!(concat!(
        env!("LIBRA_WORKSPACE_ROOT"),
        "/sql/migrations/2026092901_memory_core.sql"
    ));

    async fn assert_masked_collation_rejected(core: &str, paths: &str, other_repo: &str) {
        let db = single_connection("sqlite::memory:").await;
        db.execute_unprepared(core).await.unwrap();
        db.execute_unprepared(paths).await.unwrap();
        // Seed both sides directly because the writer must reject this layout.
        db.execute_unprepared(&format!(
            "INSERT INTO memory_episode
             (episode_id,repo_id,source_kind,source_key,outcome,started_at,ended_at,title,body,content_digest,rules_version)
             VALUES ('ABC','{other_repo}','commit','Key','succeeded',1,2,'upperterm','','a',1),
                    ('abc','repo','commit','key','succeeded',1,2,'lowerterm','','b',1);
             INSERT INTO memory_episode_search_doc
             SELECT rowid,episode_id,title,body,'' FROM memory_episode;"
        )).await.unwrap();
        db.execute_unprepared(super::super::fts::CREATE_FTS_TABLE_SQL)
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO memory_episode_fts(memory_episode_fts) VALUES('rebuild')",
        )
        .await
        .unwrap();
        let before = snapshot(&db).await;
        let mut replacement = episode("key");
        replacement.episode_id = "abc".into();
        let err = project_episodes(&db, &[replacement]).await.unwrap_err();
        assert!(
            matches!(err, MemoryError::Database(_))
                && err.to_string().contains("unexpected Memory index layout")
        );
        assert_eq!(snapshot(&db).await, before);
        for (term, id) in [("upperterm", "ABC"), ("lowerterm", "abc")] {
            let hits = db
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    "SELECT d.episode_id FROM memory_episode_fts
                 JOIN memory_episode_search_doc d ON d.rowid=memory_episode_fts.rowid
                 WHERE memory_episode_fts MATCH ?",
                    [term.into()],
                ))
                .await
                .unwrap();
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].try_get_by_index::<String>(0).unwrap(), id);
        }
    }

    #[tokio::test]
    async fn sqr450_content_collation_masked_by_binary_index() {
        let paths = PATH_SCHEMA
            .replace("TEXT NOT NULL UNIQUE", "TEXT COLLATE NOCASE NOT NULL")
            .replace(
                "`paths_text`  TEXT NOT NULL,",
                "`paths_text`  TEXT NOT NULL, UNIQUE(episode_id COLLATE BINARY),",
            );
        assert_masked_collation_rejected(CORE_SCHEMA, &paths, "foreign").await;
    }

    #[tokio::test]
    async fn sqr450_source_collation_masked_by_binary_index() {
        let core = CORE_SCHEMA
            .replace(
                "`source_key`     TEXT NOT NULL",
                "`source_key`     TEXT COLLATE NOCASE NOT NULL",
            )
            .replace(
                "`source_kind`, `source_key`)",
                "`source_kind`, `source_key` COLLATE BINARY)",
            );
        assert_masked_collation_rejected(&core, PATH_SCHEMA, "repo").await;
    }

    #[tokio::test]
    async fn sqr450_missing_content_with_initialized_index() {
        use super::super::fts::{ensure_fts_table, search_episodes_fts};
        let db = single_connection("sqlite::memory:").await;
        assert!(matches!(
            ensure_fts_table(&db).await,
            Err(MemoryError::FtsUnavailable(_))
        ));
        db.execute_unprepared(CORE_SCHEMA).await.unwrap();
        db.execute_unprepared(PATH_SCHEMA).await.unwrap();
        ensure_fts_table(&db).await.unwrap();
        db.execute_unprepared("DROP TABLE memory_episode_search_doc")
            .await
            .unwrap();
        let objects = db
            .query_all_raw(Statement::from_string(
                DbBackend::Sqlite,
                "SELECT name FROM main.sqlite_schema WHERE name GLOB 'memory_episode_fts*'",
            ))
            .await
            .unwrap();
        assert_eq!(objects.len(), 5);
        assert!(matches!(
            search_episodes_fts(&db, "repo", "saved", 10, false).await,
            Err(MemoryError::Database(_))
        ));
    }

    #[tokio::test]
    async fn sqr450_rejects_changed_parent_keys() {
        let core = CORE_SCHEMA;
        for ddl in [
            core.replace("TEXT PRIMARY KEY", "TEXT COLLATE NOCASE PRIMARY KEY"),
            core.replace(
                "`source_kind`, `source_key`)",
                "`source_key`, `source_kind`)",
            ),
            core.replace(
                "`source_kind`, `source_key`)",
                "`source_kind`, `source_key` COLLATE RTRIM)",
            ),
        ] {
            assert_ne!(ddl, core);
            let db = single_connection("sqlite::memory:").await;
            db.execute_unprepared(&ddl).await.unwrap();
            db.execute_unprepared(PATH_SCHEMA).await.unwrap();
            let err = project_episodes(&db, &[episode("saved")])
                .await
                .unwrap_err();
            assert!(err.to_string().contains("unexpected Memory index layout"));
        }
    }

    async fn single_connection(url: &str) -> DatabaseConnection {
        let mut options = sea_orm::ConnectOptions::new(url);
        options.max_connections(1);
        Database::connect(options).await.unwrap()
    }

    async fn seeded_file(url: &str) -> DatabaseConnection {
        let db = single_connection(url).await;
        db.execute_unprepared(include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026092901_memory_core.sql"
        )))
        .await
        .unwrap();
        db.execute_unprepared(PATH_SCHEMA).await.unwrap();
        seed(&db).await;
        db.execute_unprepared("CREATE TABLE change_identity (change_id TEXT, repo_id TEXT);
             CREATE TABLE change_revision (change_id TEXT, commit_oid TEXT, created_op_id TEXT, visibility TEXT, revision_ordinal INTEGER);
             CREATE TABLE ai_operation_link (operation_id TEXT PRIMARY KEY, change_id TEXT, session_id TEXT, run_id TEXT, tool_invocation_id TEXT, intent_id TEXT, repo_id TEXT, worktree_id TEXT, workspace_id TEXT, lease_generation INTEGER, config_provenance_digest TEXT, redaction_version TEXT)").await.unwrap();
        db
    }

    #[tokio::test]
    async fn sqr450_first_backfill_rollback() {
        use super::super::fts::{FAIL_REBUILD, search_episodes_fts};
        for explicit in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let url = format!("sqlite://{}/db?mode=rwc", dir.path().display());
            let db = seeded_file(&url).await;
            let mut retained = episode("retained");
            retained.repo_id = "other".into();
            project_episodes(&db, &[retained]).await.unwrap();
            let before = snapshot(&db).await;
            let run = |db: DatabaseConnection| async move {
                if explicit {
                    rebuild(&db, "repo", 100).await.map(|_| ())
                } else {
                    search_episodes_fts(&db, "repo", "saved", 10, false)
                        .await
                        .map(|_| ())
                }
            };
            let err = FAIL_REBUILD.scope((), run(db.clone())).await.unwrap_err();
            assert!(
                matches!(err, MemoryError::Database(_))
                    && err.to_string().contains("injected_fts_rebuild_failure"),
                "{err}"
            );
            db.close().await.unwrap();
            let db = single_connection(&url).await;
            assert_eq!(snapshot(&db).await, before);
            assert!(
                db.query_all_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT name FROM main.sqlite_schema WHERE name GLOB 'memory_episode_fts*'"
                ))
                .await
                .unwrap()
                .is_empty()
            );
            run(db.clone()).await.unwrap();
            assert!(super::super::fts::write_index_present(&db).await.unwrap());
            db.execute_unprepared("INSERT INTO memory_episode_fts(memory_episode_fts,rank) VALUES('integrity-check',1)").await.unwrap();
            assert_eq!(
                search_episodes_fts(&db, "other", "retained", 10, false)
                    .await
                    .unwrap()
                    .hits
                    .len(),
                1
            );
            db.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn sqr450_initialized_without_fts5() {
        use std::ffi::{c_char, c_int, c_void};

        use super::super::fts::{ensure_fts_table, search_episodes_fts};
        unsafe extern "C" {
            fn sqlite3_create_module(
                db: *mut c_void,
                name: *const c_char,
                module: *const c_void,
                data: *mut c_void,
            ) -> c_int;
        }
        let dir = tempfile::tempdir().unwrap();
        let url = format!("sqlite://{}/db?mode=rwc", dir.path().display());
        let db = seeded_file(&url).await;
        ensure_fts_table(&db).await.unwrap();
        let before = snapshot(&db).await;
        db.close().await.unwrap();
        let db = single_connection(&url).await;
        {
            let mut conn = db.get_sqlite_connection_pool().acquire().await.unwrap();
            let mut handle = conn.lock_handle().await.unwrap();
            // SAFETY: the SQLx worker is locked for the call. SQLite removes
            // the named module on this connection when passed a null module.
            let rc = unsafe {
                sqlite3_create_module(
                    handle.as_raw_handle().as_ptr().cast(),
                    c"fts5".as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                )
            };
            assert_eq!(rc, 0);
        }
        let err = search_episodes_fts(&db, "repo", "saved", 10, false)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::FtsUnavailable(_))
                && err.to_string().contains("no such module: fts5"),
            "{err}"
        );
        assert!(matches!(
            project_episodes(&db, &[episode("new")]).await,
            Err(MemoryError::Database(_))
        ));
        assert!(matches!(
            rebuild(&db, "repo", 100).await,
            Err(MemoryError::Database(_))
        ));
        assert_eq!(snapshot(&db).await, before);
        db.execute_unprepared("DROP TABLE memory_episode_fts_docsize")
            .await
            .unwrap();
        assert!(matches!(
            search_episodes_fts(&db, "repo", "saved", 10, false).await,
            Err(MemoryError::Database(_))
        ));
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn sqr450_direct_replace_with_two_victims() {
        let db = database().await;
        let first = episode("originalone");
        let second = episode("originaltwo");
        project_episodes(&db, &[first.clone(), second.clone()])
            .await
            .unwrap();
        super::super::fts::ensure_fts_table(&db).await.unwrap();
        let mut merged = episode("combined");
        merged.episode_id = first.episode_id;
        merged.source_key = second.source_key;
        project_episodes(&db, std::slice::from_ref(&merged))
            .await
            .unwrap();
        db.execute_unprepared(
            "INSERT INTO memory_episode_fts(memory_episode_fts,rank) VALUES('integrity-check',1)",
        )
        .await
        .unwrap();
        let before = snapshot(&db).await;
        merged.repo_id = "foreign".into();
        assert!(project_episodes(&db, &[merged]).await.is_err());
        assert_eq!(snapshot(&db).await, before);
    }

    #[tokio::test]
    async fn sqr450_missing_module_rolls_back_each_posting_boundary() {
        use super::super::fts::{FAIL_POSTING, ensure_fts_table, fts_delete_search_docs_for_scope};
        let db = database().await;
        seed(&db).await;
        let rows: Vec<_> = (0..70).map(|i| episode(&format!("doc{i}"))).collect();
        project_episodes(&db, &rows).await.unwrap();
        ensure_fts_table(&db).await.unwrap();
        let before = snapshot(&db).await;
        for step in [1, 2, 65] {
            let error = FAIL_POSTING
                .scope(std::cell::Cell::new(step), async {
                    if step == 65 {
                        let txn = db.begin().await?;
                        fts_delete_search_docs_for_scope(&txn, "repo", None).await?;
                        txn.commit().await?;
                        Ok(())
                    } else {
                        let mut replacement = episode("saved");
                        replacement.title = "replacement".into();
                        project_episodes(&db, &[replacement]).await
                    }
                })
                .await
                .unwrap_err();
            assert!(
                matches!(error, MemoryError::Database(_))
                    && error.to_string().contains("no such module")
            );
            assert_eq!(snapshot(&db).await, before);
            db.execute_unprepared("INSERT INTO memory_episode_fts(memory_episode_fts,rank) VALUES('integrity-check',1)").await.unwrap();
        }
    }

    #[tokio::test]
    async fn sqr450_rejects_impostors_and_orphan_shadows() {
        for ddl in [
            "CREATE TABLE memory_episode_fts(title,body,paths_text)",
            "CREATE TABLE memory_episode_fts_data(id INTEGER PRIMARY KEY, block BLOB)",
            "CREATE VIRTUAL TABLE memory_episode_fts USING fts5(body,title,paths_text)",
            "CREATE TEMP TABLE memory_episode_fts(title,body,paths_text)",
        ] {
            let db = database().await;
            seed(&db).await;
            let before = snapshot(&db).await;
            db.execute_unprepared(ddl).await.unwrap();
            assert!(project_episodes(&db, &[episode("new")]).await.is_err());
            assert_eq!(snapshot(&db).await, before);
        }
    }

    #[tokio::test]
    async fn failed_batch_restores_replaced_episode_and_children() {
        let db = database().await;
        seed(&db).await;
        let before = snapshot(&db).await;
        let mut replacement = episode("saved");
        replacement.title = "replacement".to_string();
        replacement.evidence[0].ref_id = "new-source".to_string();
        replacement.paths[0].blob_oid_at_end = Some("new-blob".to_string());
        replacement.content_digest = content_digest(&replacement);
        let mut invalid = episode("invalid");
        invalid.paths[0].change_kind = "invalid-kind".to_string();
        let error = project_episodes(&db, &[replacement, invalid])
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("CHECK constraint failed"),
            "must reach the invalid path write, got {error}"
        );
        assert_eq!(
            snapshot(&db).await,
            before,
            "a rejected batch must leave the complete prior projection intact"
        );
    }

    #[tokio::test]
    async fn successful_batch_replaces_children_without_leaving_old_edges() {
        let db = database().await;
        seed(&db).await;
        let mut replacement = episode("saved");
        replacement.evidence.clear();
        replacement.paths.clear();
        replacement.title = "replacement".to_string();
        replacement.content_digest = content_digest(&replacement);
        project_episodes(&db, &[replacement]).await.unwrap();
        let current = super::super::reader::list_episodes(&db, "repo")
            .await
            .unwrap();
        assert_eq!(current.len(), 1);
        assert_eq!(current[0].title, "replacement");
        assert!(current[0].evidence.is_empty());
        assert!(current[0].paths.is_empty());
    }

    #[tokio::test]
    async fn failed_source_read_keeps_previous_generation() {
        let db = database().await;
        seed(&db).await;
        let before = snapshot(&db).await;
        // This fixture intentionally lacks change_revision: a source-read error
        // must not delete a previously successful projection.
        let error = rebuild(&db, "repo", 100).await.unwrap_err();
        assert!(
            matches!(&error, MemoryError::Change(_)),
            "must reach the source read, got {error}"
        );
        assert_eq!(snapshot(&db).await, before);
    }

    #[tokio::test]
    async fn failed_state_publication_rolls_back_projection_deletes() {
        let db = database().await;
        seed(&db).await;
        // A valid empty source window needs no Git object reads.
        db.execute_unprepared("CREATE TABLE change_identity (change_id TEXT, repo_id TEXT); CREATE TABLE change_revision (change_id TEXT, commit_oid TEXT, created_op_id TEXT, visibility TEXT, revision_ordinal INTEGER); CREATE TABLE ai_operation_link (operation_id TEXT PRIMARY KEY, change_id TEXT, session_id TEXT, run_id TEXT, tool_invocation_id TEXT, intent_id TEXT, repo_id TEXT, worktree_id TEXT, workspace_id TEXT, lease_generation INTEGER, config_provenance_digest TEXT, redaction_version TEXT)").await.unwrap();
        db.execute_unprepared("ALTER TABLE memory_projection_state ADD COLUMN guard INTEGER CONSTRAINT reject_state CHECK (fingerprint='previous-generation')").await.unwrap();
        let before = snapshot(&db).await;
        let error = rebuild(&db, "repo", 100).await.unwrap_err();
        assert!(
            error.to_string().contains("reject_state"),
            "must reach the publication failure, got {error}"
        );
        assert_eq!(snapshot(&db).await, before);
    }

    #[tokio::test]
    async fn failed_fts_rebuild_rolls_back_projection_and_state() {
        let db = database().await;
        seed(&db).await;
        super::super::fts::ensure_fts_table(&db).await.unwrap();
        // Provide valid empty commit source tables so `rebuild` reaches
        // `fts_sync_after_rebuild_in_txn`.
        db.execute_unprepared(
            "CREATE TABLE change_identity (change_id TEXT, repo_id TEXT); \
             CREATE TABLE change_revision (change_id TEXT, commit_oid TEXT, created_op_id TEXT, visibility TEXT, revision_ordinal INTEGER); \
             CREATE TABLE ai_operation_link (operation_id TEXT PRIMARY KEY, change_id TEXT, session_id TEXT, run_id TEXT, tool_invocation_id TEXT, intent_id TEXT, repo_id TEXT, worktree_id TEXT, workspace_id TEXT, lease_generation INTEGER, config_provenance_digest TEXT, redaction_version TEXT)",
        )
        .await
        .unwrap();
        let before = snapshot(&db).await;
        let error = super::super::fts::FAIL_REBUILD
            .scope((), rebuild(&db, "repo", 100))
            .await
            .unwrap_err();
        assert!(
            matches!(error, MemoryError::Database(_))
                && error.to_string().contains("injected_fts_rebuild_failure")
        );
        assert_eq!(
            snapshot(&db).await,
            before,
            "failed FTS rebuild must roll back the entire rebuild transaction"
        );
    }

    #[tokio::test]
    async fn sync_agent_runs_hard_dirent_cap_fails_closed_without_pruning() {
        let db = database().await;
        let dir = tempfile::tempdir().unwrap();
        let libra_dir = dir.path().join(".libra");
        let runs_root = libra_dir.join("sessions").join("agent-runs");
        std::fs::create_dir_all(&runs_root).unwrap();

        for id in ["run-01", "run-02", "run-03"] {
            let run_dir = runs_root.join(id);
            std::fs::create_dir_all(&run_dir).unwrap();
            std::fs::write(
                run_dir.join("state.json"),
                format!(
                    r#"{{"run_id":"{id}","kind":"review","terminal_state":"success","agents":["claude"],"created_at":"2026-09-29T10:00:00Z","updated_at":"2026-09-29T10:01:00Z"}}"#
                ),
            )
            .unwrap();
        }

        // Initial sync succeeds with 3 runs.
        let initial = sync_agent_runs_with_dir_cap(&db, &libra_dir, "repo", 10, 10, None)
            .await
            .unwrap();
        assert_eq!(initial.projected, 3);
        let before = snapshot(&db).await;

        // Add directories past cap=4: sync must fail closed without pruning prior rows.
        for id in ["run-04", "run-05"] {
            let run_dir = runs_root.join(id);
            std::fs::create_dir_all(&run_dir).unwrap();
        }
        let err = sync_agent_runs_with_dir_cap(&db, &libra_dir, "repo", 10, 4, None)
            .await
            .expect_err("exceeding hard dirent cap must fail closed");
        assert!(matches!(err, MemoryError::Projection(_)));
        assert_eq!(
            snapshot(&db).await,
            before,
            "dirent cap failure must leave previously committed agent_run episodes intact"
        );

        #[cfg(feature = "storage-redb")]
        {
            use crate::storage::runtime::{
                init_redb_repository_storage, open_git_state_store_read_write,
            };

            let rb_tmp = tempfile::tempdir().unwrap();
            let rb_libra = rb_tmp.path().join(".libra");
            let rb_runs = rb_libra.join("sessions").join("agent-runs");
            std::fs::create_dir_all(&rb_runs).unwrap();
            init_redb_repository_storage(&rb_libra).await.unwrap();
            let store = open_git_state_store_read_write(&rb_libra).await.unwrap();

            for id in ["run-01", "run-02"] {
                let run_dir = rb_runs.join(id);
                std::fs::create_dir_all(&run_dir).unwrap();
                std::fs::write(
                    run_dir.join("state.json"),
                    format!(
                        r#"{{"run_id":"{id}","kind":"review","terminal_state":"success","agents":["claude"],"created_at":"2026-09-29T10:00:00Z","updated_at":"2026-09-29T10:01:00Z"}}"#
                    ),
                )
                .unwrap();
            }
            let init_rb = sync_agent_runs_with_store_and_dir_cap(
                store.as_ref(),
                &rb_libra,
                "repo",
                5,
                5,
                None,
            )
            .await
            .unwrap();
            assert_eq!(init_rb.projected, 2);

            for id in ["run-03", "run-04", "run-05"] {
                std::fs::create_dir_all(rb_runs.join(id)).unwrap();
            }
            let err_rb = sync_agent_runs_with_store_and_dir_cap(
                store.as_ref(),
                &rb_libra,
                "repo",
                5,
                3,
                None,
            )
            .await
            .expect_err("redb sync must fail closed past dirent cap");
            assert!(matches!(err_rb, MemoryError::Projection(_)));
            let preserved = store.list_memory_episodes("repo").await.unwrap();
            assert_eq!(
                preserved.len(),
                2,
                "redb dirent cap failure must not prune previously committed episodes"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_memory_automation_permission_and_projection_stores() {
        use chrono::Utc;
        use git_internal::{
            hash::{HashKind, get_hash_kind},
            internal::object::{
                commit::Commit,
                signature::{Signature, SignatureType},
            },
        };
        use serde_json::json;

        use super::{
            super::{
                derive_commit::derive_commit_episodes_with_store,
                episode::{Episode, EvidenceEdge, Outcome, PathRow, SourceKind, content_digest},
                reader::{
                    list_episodes_bounded_with_store, list_episodes_with_store,
                    projection_is_stale_with_store, read_episode_search_doc_with_store,
                    read_episode_with_store, read_status_with_store,
                    search_episodes_by_path_with_store, search_episodes_text_with_store,
                },
            },
            meta_with_store, project_episodes_with_store, rebuild_with_store,
        };
        use crate::{
            internal::{
                ai::{
                    automation::{
                        AutomationHistory, AutomationRunResult, AutomationRunStatus,
                        dispatch_repo_hook_lifecycle_event_to_history,
                        dispatch_repo_vcs_event_to_history,
                    },
                    hooks::LifecycleEventKind,
                    permission::{
                        ApprovalProvenance, ApprovedRulesetStore, PermissionAction,
                        resolve_approval_runtime_cache,
                    },
                    projection::{
                        TaskRunIndexRow,
                        rebuild::{
                            insert_task_run_row_with_store, rebuild_task_run_index_with_store,
                            snapshot_task_run_base_commit_refs_with_store,
                        },
                        resolver::{
                            list_task_runs_with_store, resolve_latest_task_run_with_store,
                            resolve_task_run_with_store,
                        },
                    },
                },
                config::ConfigKv,
            },
            storage::{
                AiOperationLinkRecord, ChangeIdentityRecord, ChangeRevisionRecord, OperationRecord,
                OperationScopeKind, OperationScopeProvenance,
                runtime::{
                    init_redb_repository_storage, open_git_state_store_read_only,
                    open_git_state_store_read_write, open_repo_config_store_read_write,
                },
            },
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        let dot_libra = repo_dir.join(".libra");
        std::fs::create_dir_all(dot_libra.join("objects")).expect("create .libra/objects");

        let _gen = init_redb_repository_storage(&dot_libra)
            .await
            .expect("init redb repository storage");
        assert!(
            !dot_libra.join("libra.db").exists(),
            "fresh redb repo must not create libra.db"
        );

        let repo_id = "repo-rb23-redb-e2e";
        let config_store = open_repo_config_store_read_write(&dot_libra)
            .await
            .expect("open redb config store");
        ConfigKv::set_with_store(config_store.as_ref(), "libra.repoid", repo_id, false)
            .await
            .expect("seed libra.repoid in redb");

        let state_store = open_git_state_store_read_write(&dot_libra)
            .await
            .expect("open redb git state store rw");

        let _cwd_guard = crate::utils::test::ChangeDirGuard::new(&repo_dir);

        // =====================================================================
        // AC1: Memory derive, rebuild, reader, path index & search doc on Redb
        // =====================================================================
        let current_kind = get_hash_kind();
        let zero_oid = "0".repeat(current_kind.size() * 2);
        let tree_id = crate::internal::object_format::digest(current_kind, b"rb23-tree");
        let author = Signature::new(
            SignatureType::Author,
            "RB23 Tester".to_string(),
            "rb23@libra.test".to_string(),
        );
        let committer = Signature::new(
            SignatureType::Committer,
            "RB23 Tester".to_string(),
            "rb23@libra.test".to_string(),
        );
        let commit = Commit::new(
            author,
            committer,
            tree_id,
            vec![],
            "feat: redb memory derivation\n\nDetailed commit body for redb search doc.",
        );
        let objects_storage = crate::utils::client_storage::ClientStorage::init_local_existing(
            dot_libra.join("objects"),
        );
        crate::internal::object_io::save_object_to_storage(&objects_storage, &commit, &commit.id)
            .expect("save commit object");
        let commit_oid = commit.id.to_string();

        let op_id = "op-rb23-commit-1";
        let change_id = "chg-rb23-0001";
        let op = OperationRecord {
            op_id: op_id.to_string(),
            repo_id: repo_id.to_string(),
            format_version: 2,
            kind: "command".to_string(),
            status: "success".to_string(),
            command_name: Some("commit".to_string()),
            description: Some("seed commit".to_string()),
            args_digest: None,
            actor: Some("rb23-agent".to_string()),
            worktree_id: None,
            scope_kind: OperationScopeKind::Main,
            scope_provenance: OperationScopeProvenance::Declared,
            pre_view_oid: zero_oid.clone(),
            post_view_oid: commit_oid.clone(),
            restores_op_id: None,
            reverts_op_id: None,
            predecessor_map_oid: None,
            causal_context_id: None,
            restorable: true,
            control_slot: None,
            claim_owner: None,
            start_ts: 1_700_000_010,
            end_ts: Some(1_700_000_020),
        };
        state_store
            .append_operation_atomic(&op, &[], None)
            .await
            .expect("append commit operation");
        state_store
            .upsert_change_identity(&ChangeIdentityRecord {
                change_id: change_id.to_string(),
                repo_id: repo_id.to_string(),
                origin: "commit".to_string(),
                created_op_id: op_id.to_string(),
                created_at: 1_700_000_010,
            })
            .await
            .expect("upsert change_identity");
        state_store
            .upsert_change_revision(&ChangeRevisionRecord {
                change_id: change_id.to_string(),
                commit_oid: commit_oid.clone(),
                created_op_id: op_id.to_string(),
                visibility: "visible".to_string(),
                revision_ordinal: 0,
            })
            .await
            .expect("upsert change_revision");
        state_store
            .upsert_ai_operation_link(&AiOperationLinkRecord {
                operation_id: op_id.to_string(),
                session_id: Some("sess-rb23".to_string()),
                run_id: None,
                tool_invocation_id: None,
                intent_id: None,
                repo_id: repo_id.to_string(),
                worktree_id: None,
                workspace_id: None,
                lease_generation: None,
                config_provenance_digest: None,
                redaction_version: "v1".to_string(),
                change_id: Some(change_id.to_string()),
            })
            .await
            .expect("upsert ai_operation_link");

        // Derive & rebuild on Redb.
        let derived = derive_commit_episodes_with_store(state_store.as_ref(), repo_id, 50)
            .await
            .expect("derive commit episodes on redb");
        assert_eq!(derived.len(), 1);
        assert_eq!(derived[0].title, "feat: redb memory derivation");
        assert_eq!(derived[0].body, "Detailed commit body for redb search doc.");
        assert_eq!(derived[0].outcome, Outcome::Succeeded);
        assert_eq!(derived[0].actor.as_deref(), Some("rb23-agent"));
        assert_eq!(
            derived[0].anchor_commit.as_deref(),
            Some(commit_oid.as_str())
        );

        let report = rebuild_with_store(state_store.as_ref(), repo_id, 50)
            .await
            .expect("rebuild memory projection on redb");
        assert_eq!(report.projected, 1);
        assert!(!report.horizon_truncated);

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("open redb git state store ro");
        let meta_row = meta_with_store(ro_state.as_ref(), repo_id)
            .await
            .expect("read memory meta")
            .expect("meta present");
        assert!(!meta_row.0.is_empty());

        let status = read_status_with_store(ro_state.as_ref(), repo_id)
            .await
            .expect("read memory status")
            .expect("status present");
        assert!(status.is_fresh, "freshly rebuilt projection must be fresh");
        assert_eq!(
            projection_is_stale_with_store(ro_state.as_ref(), repo_id)
                .await
                .expect("stale check"),
            Some(false)
        );

        let listed = list_episodes_with_store(ro_state.as_ref(), repo_id)
            .await
            .expect("list episodes");
        assert_eq!(listed.len(), 1);
        let derived_id = listed[0].episode_id.clone();
        let search_doc = read_episode_search_doc_with_store(ro_state.as_ref(), &derived_id)
            .await
            .expect("read search doc")
            .expect("search doc populated");
        assert_eq!(search_doc.title, "feat: redb memory derivation");

        // Project two episodes sharing a code path to test MEMORY_BY_PATH index + search doc.
        let mut ep_old = Episode {
            episode_id: Episode::compute_episode_id(repo_id, SourceKind::AgentRun, "run-older"),
            repo_id: repo_id.to_string(),
            source_kind: SourceKind::AgentRun,
            source_key: "run-older".to_string(),
            outcome: Outcome::Succeeded,
            actor: Some("agent-a".to_string()),
            started_at: 100,
            ended_at: 200,
            anchor_commit: Some(commit_oid.clone()),
            change_id: None,
            title: "older path touch".to_string(),
            body: "touched storage layer".to_string(),
            content_digest: String::new(),
            producer: std::borrow::Cow::Borrowed("derived-v1"),
            rules_version: 1,
            evidence: vec![EvidenceEdge {
                kind: "operation".to_string(),
                ref_id: op_id.to_string(),
                link_confidence: "operation".to_string(),
                resolution_status: "resolved".to_string(),
            }],
            paths: vec![PathRow {
                code_path: b"src/storage/mod.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(commit_oid.clone()),
                ended_at: 200,
            }],
        };
        ep_old.content_digest = content_digest(&ep_old);

        let mut ep_new = Episode {
            episode_id: Episode::compute_episode_id(repo_id, SourceKind::AgentRun, "run-newer"),
            repo_id: repo_id.to_string(),
            source_kind: SourceKind::AgentRun,
            source_key: "run-newer".to_string(),
            outcome: Outcome::Partial,
            actor: Some("agent-b".to_string()),
            started_at: 300,
            ended_at: 500,
            anchor_commit: Some(commit_oid.clone()),
            change_id: None,
            title: "newer path touch".to_string(),
            body: "updated redb projection index".to_string(),
            content_digest: String::new(),
            producer: std::borrow::Cow::Borrowed("derived-v1"),
            rules_version: 1,
            evidence: vec![EvidenceEdge {
                kind: "commit".to_string(),
                ref_id: commit_oid.clone(),
                link_confidence: "identity".to_string(),
                resolution_status: "resolved".to_string(),
            }],
            paths: vec![PathRow {
                code_path: b"src/storage/mod.rs".to_vec(),
                change_kind: "modified".to_string(),
                blob_oid_at_end: Some(commit_oid.clone()),
                ended_at: 500,
            }],
        };
        ep_new.content_digest = content_digest(&ep_new);

        project_episodes_with_store(state_store.as_ref(), &[ep_old.clone(), ep_new.clone()])
            .await
            .expect("project episodes with paths");

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after path projection");
        let by_path = search_episodes_by_path_with_store(
            ro_state.as_ref(),
            repo_id,
            b"src/storage/mod.rs",
            None,
            None,
            None,
        )
        .await
        .expect("path search via MEMORY_BY_PATH");
        assert_eq!(by_path.len(), 2);
        assert_eq!(
            by_path[0].episode_id, ep_new.episode_id,
            "path search must order by ended_at DESC"
        );
        assert_eq!(by_path[1].episode_id, ep_old.episode_id);

        let bounded_path = search_episodes_by_path_with_store(
            ro_state.as_ref(),
            repo_id,
            b"src/storage/mod.rs",
            Some(250),
            Some(600),
            Some(1),
        )
        .await
        .expect("bounded path search");
        assert_eq!(bounded_path.len(), 1);
        assert_eq!(bounded_path[0].episode_id, ep_new.episode_id);

        let text_hits =
            search_episodes_text_with_store(ro_state.as_ref(), repo_id, "redb projection", Some(5))
                .await
                .expect("text search");
        assert_eq!(text_hits.len(), 1);
        assert_eq!(text_hits[0].episode_id, ep_new.episode_id);

        let bounded_list = list_episodes_bounded_with_store(ro_state.as_ref(), repo_id, 2)
            .await
            .expect("bounded list");
        assert_eq!(bounded_list.len(), 2);

        let single = read_episode_with_store(ro_state.as_ref(), repo_id, &ep_new.episode_id)
            .await
            .expect("read single episode")
            .expect("episode exists");
        assert_eq!(single.paths.len(), 1);
        assert_eq!(single.evidence.len(), 1);

        // Staleness detection: mutating linked op end_ts must flip freshness to stale.
        assert!(
            state_store
                .update_operation_status(
                    repo_id,
                    op_id,
                    "partial",
                    Some(&commit_oid),
                    Some(1_700_000_099),
                )
                .await
                .expect("mutate op status")
        );
        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after op mutation");
        assert_eq!(
            projection_is_stale_with_store(ro_state.as_ref(), repo_id)
                .await
                .expect("stale check after mutation"),
            Some(true)
        );

        // =====================================================================
        // AC2: Automation runtime + history log on Redb without libra.db
        // =====================================================================
        std::fs::write(
            dot_libra.join("automations.toml"),
            br#"
[[rules]]
id = "rb23_post_commit"
trigger = { kind = "vcs", event = "post_commit" }
action = { kind = "prompt", prompt = "summarize commit" }

[[rules]]
id = "rb23_session_start"
trigger = { kind = "hook", event = "session_start" }
action = { kind = "prompt", prompt = "greet session" }
"#,
        )
        .expect("write automations.toml");

        let vcs_runs = dispatch_repo_vcs_event_to_history(&repo_dir, &dot_libra, "post_commit")
            .await
            .expect("dispatch repo vcs event on redb");
        assert_eq!(vcs_runs.len(), 1);
        assert_eq!(vcs_runs[0].rule_id, "rb23_post_commit");

        let hook_runs = dispatch_repo_hook_lifecycle_event_to_history(
            &repo_dir,
            &dot_libra,
            LifecycleEventKind::SessionStart,
        )
        .await
        .expect("dispatch repo hook event on redb");
        assert_eq!(hook_runs.len(), 1);
        assert_eq!(hook_runs[0].rule_id, "rb23_session_start");

        let manual = AutomationRunResult::new(
            "rb23_manual",
            "manual",
            "prompt",
            AutomationRunStatus::Succeeded,
            "manual redb history append",
            json!({"source": "rb23"}),
            Utc::now(),
        );
        AutomationHistory::append_with_store(state_store.as_ref(), &manual)
            .await
            .expect("append manual automation log");

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after automation logs");
        let recent = AutomationHistory::list_recent_with_store(ro_state.as_ref(), 10)
            .await
            .expect("list recent automation logs");
        assert_eq!(recent.len(), 3);
        assert!(recent.iter().any(|r| r.rule_id == "rb23_post_commit"));
        assert!(recent.iter().any(|r| r.rule_id == "rb23_session_start"));
        assert!(recent.iter().any(|r| r.rule_id == "rb23_manual"));

        // =====================================================================
        // AC3: Permission approved store + runtime_cache on Redb
        // =====================================================================
        let prov = ApprovalProvenance {
            source_worktree_id: "wt-main".to_string(),
            source_session_id: "sess-rb23".to_string(),
            source_workspace_id: "ws-rb23".to_string(),
        };
        assert_eq!(
            ApprovedRulesetStore::append_with_store(
                config_store.as_ref(),
                state_store.as_ref(),
                "edit",
                "src/**",
                &prov,
            )
            .await
            .expect("append fresh approval"),
            1
        );
        assert_eq!(
            ApprovedRulesetStore::append_with_store(
                config_store.as_ref(),
                state_store.as_ref(),
                "edit",
                "src/**",
                &prov,
            )
            .await
            .expect("duplicate approval is idempotent"),
            0
        );
        assert_eq!(
            ApprovedRulesetStore::append_for_project_id_with_store(
                state_store.as_ref(),
                "legacy-rb23",
                "shell",
                "git status",
                &ApprovalProvenance::empty(),
            )
            .await
            .expect("append legacy approval"),
            1
        );
        assert_eq!(
            ApprovedRulesetStore::adopt_legacy_project_id_with_store(
                config_store.as_ref(),
                state_store.as_ref(),
                "legacy-rb23",
            )
            .await
            .expect("adopt legacy approval"),
            1
        );

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after approvals");
        let with_prov = ApprovedRulesetStore::list_with_provenance_with_store(
            config_store.as_ref(),
            ro_state.as_ref(),
        )
        .await
        .expect("list approved with provenance");
        assert_eq!(with_prov.len(), 2);
        assert!(
            with_prov
                .iter()
                .any(|r| r.permission == "edit" && r.provenance.source_session_id == "sess-rb23")
        );

        let cache = resolve_approval_runtime_cache(&repo_dir)
            .await
            .expect("resolve approval runtime cache on redb");
        assert_eq!(cache.repo_id, repo_id);
        assert_eq!(cache.scope_key, format!("repo:{repo_id}"));
        assert_eq!(cache.approved_ruleset.rules.len(), 2);
        assert!(
            cache
                .approved_ruleset
                .rules
                .iter()
                .all(|r| r.action == PermissionAction::Allow)
        );

        assert_eq!(
            ApprovedRulesetStore::remove_with_store(
                config_store.as_ref(),
                state_store.as_ref(),
                "shell",
                "git status",
            )
            .await
            .expect("remove approval"),
            1
        );
        assert_eq!(
            ApprovedRulesetStore::clear_with_store(config_store.as_ref(), state_store.as_ref())
                .await
                .expect("clear approvals"),
            1
        );
        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after clear");
        assert!(
            ApprovedRulesetStore::load_with_store(config_store.as_ref(), ro_state.as_ref())
                .await
                .expect("load empty after clear")
                .is_empty()
        );

        // =====================================================================
        // AC4: AI projection rebuild + resolver on Redb (GC-08 tagged backfill)
        // =====================================================================
        let tagged_blake3 =
            "repo-commit:blake3:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        insert_task_run_row_with_store(
            state_store.as_ref(),
            &TaskRunIndexRow::new(
                "task-rb23",
                "run-rb23-1",
                true,
                100,
                Some(tagged_blake3.to_string()),
            ),
        )
        .await
        .expect("insert tagged task run row");

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after task run insert");
        let snap = snapshot_task_run_base_commit_refs_with_store(
            ro_state.as_ref(),
            &["task-rb23".to_string()],
        )
        .await
        .expect("snapshot base_commit_ref");
        assert_eq!(snap.len(), 1);
        assert_eq!(
            snap.get("task-rb23", "run-rb23-1")
                .cloned()
                .flatten()
                .as_deref(),
            Some(tagged_blake3)
        );

        rebuild_task_run_index_with_store(
            state_store.as_ref(),
            &[
                TaskRunIndexRow::new("task-rb23", "run-rb23-1", false, 100, None),
                TaskRunIndexRow::new("task-rb23", "run-rb23-2", true, 200, None),
            ],
        )
        .await
        .expect("rebuild task run index on redb");

        let ro_state = open_git_state_store_read_only(&dot_libra)
            .await
            .expect("reopen redb git state store ro after task run rebuild");
        let resolved_1 = resolve_task_run_with_store(ro_state.as_ref(), "task-rb23", "run-rb23-1")
            .await
            .expect("resolve run-1")
            .expect("run-1 present");
        assert_eq!(
            resolved_1.base_commit_ref.as_deref(),
            Some(tagged_blake3),
            "rebuild must preserve tagged base_commit_ref via snapshot backfill"
        );
        assert!(
            resolved_1
                .typed_base_commit(HashKind::Blake3)
                .expect("typed blake3 parse")
                .is_some()
        );

        let latest = resolve_latest_task_run_with_store(ro_state.as_ref(), "task-rb23")
            .await
            .expect("resolve latest")
            .expect("latest present");
        assert_eq!(latest.run_id, "run-rb23-2");
        assert!(latest.is_latest);

        let all_runs = list_task_runs_with_store(ro_state.as_ref(), "task-rb23")
            .await
            .expect("list task runs");
        assert_eq!(all_runs.len(), 2);

        // Final strict pure-Redb invariant: `.libra/libra.db` must NEVER be created.
        assert!(
            !dot_libra.join("libra.db").exists(),
            "pure-Redb memory/automation/permission/projection workflow must never create .libra/libra.db"
        );
    }
}
