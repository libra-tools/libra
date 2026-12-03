//! plan-20260926 DM-11: read-side of the deterministic Episode projection.
//!
//! `libra memory status|list|show` read the zero-authority projection tables.
//! These functions never write (GC-DM-01) and never answer from a stale
//! projection (ADR-DM-10): [`projection_is_stale`] compares the stored commit
//! fingerprint against the current horizon-window operation set, and the
//! caller must fail-closed with `LBR-MEMORY-001` unless `--allow-stale`.
//!
//! `--json` output is additionally held to ER-11: no host-absolute paths leak
//! into the envelope (code paths are repository-relative byte strings).

use sea_orm::ConnectionTrait;

use super::{Episode, MemoryError, Outcome, SourceKind, commit_fingerprint, episode::producer_cow};

/// The frozen read-side selection version (GC-DM-05). Any future change to the
/// deterministic order of `list`/`show`/`recall` must bump this constant.
pub const EPISODE_SELECTOR_VERSION: i64 = 1;

/// A snapshot of the persisted `memory_projection_state` row plus the freshness
/// verdict derived from it (ADR-DM-10).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProjectionStatus {
    pub schema_version: i64,
    pub rules_version: i64,
    pub horizon_truncated: bool,
    pub revoked_count: i64,
    pub aged_out_count: i64,
    pub rebuilt_at: i64,
    /// `true` when the stored fingerprint differs from the current
    /// horizon-window operation fingerprint (or the projection was never
    /// derived). A stale projection must fail-closed (ADR-DM-10).
    pub is_fresh: bool,
}

/// A serializable, normalized view of a single Episode for `--json` / human
/// output. Paths are emitted as UTF-8 byte strings; the underlying `code_path`
/// stays byte-exact (lossless in the table) and only the presentation layer
/// normalizes control characters and host path separators.
#[derive(Clone, Debug, serde::Serialize)]
pub struct EpisodeView {
    pub episode_id: String,
    pub repo_id: String,
    pub source_kind: String,
    pub source_key: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub started_at: i64,
    pub ended_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    pub title: String,
    pub body: String,
    pub content_digest: String,
    pub producer: String,
    pub rules_version: i64,
    /// Non-temporal citations only (`link_confidence != "temporal"`, ADR-DM-11).
    pub citations: Vec<EvidenceView>,
    pub evidence: Vec<EvidenceView>,
    pub paths: Vec<PathView>,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct EvidenceView {
    pub kind: String,
    pub ref_id: String,
    /// Canonical confidence label (`"identity"`, `"operation"`, or `"temporal"`, ADR-DM-11).
    pub confidence: String,
    pub link_confidence: String,
    pub resolution_status: String,
}

impl EvidenceView {
    pub fn from_edge(edge: &super::episode::EvidenceEdge) -> Self {
        Self {
            kind: edge.kind.clone(),
            ref_id: edge.ref_id.clone(),
            confidence: edge.link_confidence.clone(),
            link_confidence: edge.link_confidence.clone(),
            resolution_status: edge.resolution_status.clone(),
        }
    }

    pub fn is_temporal(&self) -> bool {
        self.link_confidence == "temporal"
    }
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct PathView {
    /// Repository-relative code path, quoted via `quote_pathname_bytes` (GC-DM-02).
    pub code_path: String,
    /// Standard base64 encoding of the exact raw Unix bytes (always present, GC-DM-02).
    pub code_path_b64: String,
    /// Valid UTF-8 text of `code_path`, or JSON `null` when non-UTF-8 (GC-DM-02).
    pub code_path_text: Option<String>,
    pub change_kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blob_oid_at_end: Option<String>,
    pub ended_at: i64,
}

impl PathView {
    pub fn from_row(path: &super::episode::PathRow) -> Self {
        Self {
            code_path: super::paths::quote_code_path(&path.code_path),
            code_path_b64: super::paths::encode_code_path_b64(&path.code_path),
            code_path_text: super::paths::code_path_utf8_text(&path.code_path),
            change_kind: path.change_kind.clone(),
            blob_oid_at_end: path.blob_oid_at_end.clone(),
            ended_at: path.ended_at,
        }
    }
}

impl EpisodeView {
    /// Build a normalized view from a fully-materialized Episode.
    pub fn from_episode(episode: &Episode) -> Self {
        let mut sorted_rows = episode.paths.clone();
        // Deterministic presentation order (GC-DM-05): raw byte order of
        // `code_path`, then `ended_at`.
        sorted_rows.sort_by(|a, b| {
            a.code_path
                .cmp(&b.code_path)
                .then(a.ended_at.cmp(&b.ended_at))
        });
        let paths = sorted_rows.iter().map(PathView::from_row).collect();
        let evidence: Vec<EvidenceView> = episode
            .evidence
            .iter()
            .map(EvidenceView::from_edge)
            .collect();
        let citations: Vec<EvidenceView> = evidence
            .iter()
            .filter(|edge| !edge.is_temporal())
            .cloned()
            .collect();

        Self {
            episode_id: episode.episode_id.clone(),
            repo_id: episode.repo_id.clone(),
            source_kind: episode.source_kind.as_str().to_string(),
            source_key: episode.source_key.clone(),
            outcome: episode.outcome.as_str().to_string(),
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
            citations,
            evidence,
            paths,
        }
    }
}

/// Read the persisted commit-source projection state and derive the freshness
/// verdict. Returns `None` when no projection row exists for the repo (the
/// "never derived" baseline — treat as stale but report gracefully).
pub async fn read_status<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    use sea_orm::{Statement, Value};

    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT schema_version, rules_version, horizon_truncated, revoked_count, \
             aged_out_count, rebuilt_at, fingerprint FROM `memory_projection_state` \
             WHERE repo_id = ? AND source_kind = 'commit'",
            [Value::from(repo_id.to_string())],
        ))
        .await?;

    let Some(row) = row else {
        return Ok(None);
    };

    let schema_version = row.try_get("", "schema_version").unwrap_or(0);
    let rules_version = row.try_get("", "rules_version").unwrap_or(0);
    let horizon_truncated = row.try_get::<i64>("", "horizon_truncated").unwrap_or(0) == 1;
    let revoked_count = row.try_get("", "revoked_count").unwrap_or(0);
    let aged_out_count = row.try_get("", "aged_out_count").unwrap_or(0);
    let rebuilt_at = row.try_get("", "rebuilt_at").unwrap_or(0);
    let stored_fingerprint: String = row.try_get("", "fingerprint").unwrap_or_default();

    // Freshness: compare the stored fingerprint against the current
    // horizon-window operation fingerprint. We do NOT trust `rebuilt_at` or
    // `max(end_ts)` (ADR-DM-03); the operation set is the only valid oracle.
    let operations = commit_operations(conn, repo_id).await?;
    let current_fingerprint = commit_fingerprint(&operations);

    Ok(Some(ProjectionStatus {
        schema_version,
        rules_version,
        horizon_truncated,
        revoked_count,
        aged_out_count,
        rebuilt_at,
        is_fresh: stored_fingerprint == current_fingerprint,
    }))
}

/// Return `Some(true)` if the commit projection is stale, `Some(false)` if it
/// is fresh, and `None` when no projection has ever been derived (the empty
/// baseline is not a stale-error; callers must handle it as an empty window).
pub async fn projection_is_stale<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<Option<bool>, MemoryError> {
    match read_status(conn, repo_id).await? {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Read combined `commit` + `agent_session` projection state in SQLite and
/// derive overall freshness against both sources (ADR-DM-03, DM-05).
pub async fn read_status_with_capture<C1: ConnectionTrait, C2: ConnectionTrait>(
    proj_conn: &C1,
    capture_conn: Option<&C2>,
    repo_id: &str,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    use sea_orm::{Statement, Value};

    let commit_status = read_status(proj_conn, repo_id).await?;
    let session_row = proj_conn
        .query_one_raw(Statement::from_sql_and_values(
            proj_conn.get_database_backend(),
            "SELECT schema_version, rules_version, horizon_truncated, revoked_count, \
             aged_out_count, rebuilt_at, fingerprint FROM `memory_projection_state` \
             WHERE repo_id = ? AND source_kind = 'agent_session'",
            [Value::from(repo_id.to_string())],
        ))
        .await?;

    let current_session_fp = match capture_conn {
        Some(conn) => {
            super::derive_agent_session::current_agent_session_fingerprint_sqlite(conn, repo_id)
                .await?
        }
        None => super::derive_agent_session::empty_agent_session_fingerprint(),
    };

    if commit_status.is_none() && session_row.is_none() {
        return Ok(None);
    }

    let session_status = session_row.map(|row| {
        let stored_fp: String = row.try_get("", "fingerprint").unwrap_or_default();
        ProjectionStatus {
            schema_version: row.try_get("", "schema_version").unwrap_or(0),
            rules_version: row.try_get("", "rules_version").unwrap_or(0),
            horizon_truncated: row.try_get::<i64>("", "horizon_truncated").unwrap_or(0) == 1,
            revoked_count: row.try_get("", "revoked_count").unwrap_or(0),
            aged_out_count: row.try_get("", "aged_out_count").unwrap_or(0),
            rebuilt_at: row.try_get("", "rebuilt_at").unwrap_or(0),
            is_fresh: stored_fp == current_session_fp,
        }
    });

    Ok(Some(merge_projection_statuses(
        commit_status,
        session_status,
        current_session_fp == super::derive_agent_session::empty_agent_session_fingerprint(),
    )))
}

/// Return `Some(true)` if either the commit or `agent_session` projection is
/// stale, `Some(false)` if both are fresh, and `None` if never built.
pub async fn projection_is_stale_with_capture<C1: ConnectionTrait, C2: ConnectionTrait>(
    proj_conn: &C1,
    capture_conn: Option<&C2>,
    repo_id: &str,
) -> Result<Option<bool>, MemoryError> {
    match read_status_with_capture(proj_conn, capture_conn, repo_id).await? {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Read combined `commit` + `agent_session` + `agent_run` projection state in
/// SQLite and derive overall freshness against all three sources
/// (ADR-DM-03, DM-05, DM-07).
pub async fn read_status_with_sources<C1: ConnectionTrait, C2: ConnectionTrait>(
    proj_conn: &C1,
    capture_conn: Option<&C2>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon_runs: usize,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    use sea_orm::{Statement, Value};

    let base = read_status_with_capture(proj_conn, capture_conn, repo_id).await?;
    let run_row = proj_conn
        .query_one_raw(Statement::from_sql_and_values(
            proj_conn.get_database_backend(),
            "SELECT schema_version, rules_version, horizon_truncated, revoked_count, \
             aged_out_count, rebuilt_at, fingerprint FROM `memory_projection_state` \
             WHERE repo_id = ? AND source_kind = 'agent_run'",
            [Value::from(repo_id.to_string())],
        ))
        .await?;

    let current_run_fp = match libra_dir {
        Some(dir) => {
            super::derive_agent_run::current_agent_run_fingerprint(dir, horizon_runs, None)?
        }
        None => super::derive_agent_run::empty_agent_run_fingerprint(),
    };
    let run_source_empty = current_run_fp == super::derive_agent_run::empty_agent_run_fingerprint();

    if base.is_none() && run_row.is_none() {
        return Ok(None);
    }

    let run_status = run_row.map(|row| {
        let stored_fp: String = row.try_get("", "fingerprint").unwrap_or_default();
        ProjectionStatus {
            schema_version: row.try_get("", "schema_version").unwrap_or(0),
            rules_version: row.try_get("", "rules_version").unwrap_or(0),
            horizon_truncated: row.try_get::<i64>("", "horizon_truncated").unwrap_or(0) == 1,
            revoked_count: row.try_get("", "revoked_count").unwrap_or(0),
            aged_out_count: row.try_get("", "aged_out_count").unwrap_or(0),
            rebuilt_at: row.try_get("", "rebuilt_at").unwrap_or(0),
            is_fresh: stored_fp == current_run_fp,
        }
    });

    Ok(Some(merge_projection_statuses(
        base,
        run_status,
        run_source_empty,
    )))
}

/// Return `Some(true)` if any of `commit`, `agent_session`, or `agent_run`
/// projections is stale, `Some(false)` if all are fresh, and `None` if never built.
pub async fn projection_is_stale_with_sources<C1: ConnectionTrait, C2: ConnectionTrait>(
    proj_conn: &C1,
    capture_conn: Option<&C2>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon_runs: usize,
) -> Result<Option<bool>, MemoryError> {
    match read_status_with_sources(proj_conn, capture_conn, libra_dir, repo_id, horizon_runs)
        .await?
    {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Count evidence edges with `resolution_status = 'unresolved'` for `repo_id`
/// in SQLite (`ADR-DM-11`, `GC-DM-04`).
pub async fn count_unresolved_evidence<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<i64, MemoryError> {
    use sea_orm::{Statement, Value};

    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS cnt FROM `memory_episode_evidence` ev \
             JOIN `memory_episode` ep ON ep.episode_id = ev.episode_id \
             WHERE ep.repo_id = ? AND ev.resolution_status = 'unresolved'",
            [Value::from(repo_id.to_string())],
        ))
        .await?;
    Ok(row
        .and_then(|r| r.try_get::<i64>("", "cnt").ok())
        .unwrap_or(0))
}

/// Count Episodes with `outcome = 'unknown'` for `repo_id` in SQLite
/// (plan-20260926 "Outcome 映射").
pub async fn count_unknown_outcomes<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<i64, MemoryError> {
    use sea_orm::{Statement, Value};

    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT COUNT(*) AS cnt FROM `memory_episode` \
             WHERE repo_id = ? AND outcome = 'unknown'",
            [Value::from(repo_id.to_string())],
        ))
        .await?;
    Ok(row
        .and_then(|r| r.try_get::<i64>("", "cnt").ok())
        .unwrap_or(0))
}

fn merge_projection_statuses(
    commit_status: Option<ProjectionStatus>,
    session_status: Option<ProjectionStatus>,
    session_source_empty: bool,
) -> ProjectionStatus {
    match (commit_status, session_status) {
        (Some(c), Some(s)) => ProjectionStatus {
            schema_version: c.schema_version.max(s.schema_version),
            rules_version: c.rules_version.max(s.rules_version),
            horizon_truncated: c.horizon_truncated || s.horizon_truncated,
            revoked_count: c.revoked_count + s.revoked_count,
            aged_out_count: c.aged_out_count + s.aged_out_count,
            rebuilt_at: c.rebuilt_at.max(s.rebuilt_at),
            is_fresh: c.is_fresh && s.is_fresh,
        },
        (Some(mut c), None) => {
            c.is_fresh = c.is_fresh && session_source_empty;
            c
        }
        (None, Some(s)) => s,
        (None, None) => ProjectionStatus {
            schema_version: 0,
            rules_version: 0,
            horizon_truncated: false,
            revoked_count: 0,
            aged_out_count: 0,
            rebuilt_at: 0,
            is_fresh: false,
        },
    }
}

/// List every Episode currently in the projection window for `repo_id`,
/// ordered deterministically (GC-DM-05). Reads only the projected tables;
/// never writes.
pub async fn list_episodes<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
) -> Result<Vec<Episode>, MemoryError> {
    use sea_orm::{Statement, Value};

    let episode_rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT * FROM `memory_episode` WHERE repo_id = ? \
             ORDER BY source_kind ASC, source_key ASC",
            [Value::from(repo_id.to_string())],
        ))
        .await?;

    let mut episodes = Vec::new();
    for row in episode_rows {
        let episode = row_to_episode(&row)?;
        episodes.push(episode);
    }

    // Attach evidence and paths for all episodes in one pass.
    attach_evidence_and_paths(conn, repo_id, &mut episodes).await?;
    Ok(episodes)
}

/// A bounded, deterministic episode read: at most `limit` rows in projection
/// order, with evidence/paths restricted to that selected set. The original
/// [`list_episodes`] signature is unchanged.
pub async fn list_episodes_bounded<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    limit: usize,
) -> Result<Vec<Episode>, MemoryError> {
    use sea_orm::{Statement, Value};

    let episode_rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT * FROM `memory_episode` WHERE repo_id = ? \
             ORDER BY source_kind ASC, source_key ASC LIMIT ?",
            [
                Value::from(repo_id.to_string()),
                Value::from(i64::try_from(limit).unwrap_or(i64::MAX)),
            ],
        ))
        .await?;
    let mut episodes = Vec::with_capacity(episode_rows.len());
    for row in episode_rows {
        episodes.push(row_to_episode(&row)?);
    }
    attach_evidence_and_paths_for(conn, repo_id, &mut episodes).await?;
    Ok(episodes)
}

/// Attach children only for the SELECTED episode ids (bounded child reads).
async fn attach_evidence_and_paths_for<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    episodes: &mut [Episode],
) -> Result<(), MemoryError> {
    if episodes.is_empty() {
        return Ok(());
    }
    let ids: Vec<String> = episodes.iter().map(|e| e.episode_id.clone()).collect();
    let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let _ = repo_id;
    let values: Vec<sea_orm::Value> = ids
        .iter()
        .map(|id| sea_orm::Value::from(id.clone()))
        .collect();
    let mut evidence: Vec<(String, crate::internal::ai::memory::episode::EvidenceEdge)> =
        Vec::new();
    for row in conn
        .query_all_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "SELECT episode_id, kind, ref_id, link_confidence, resolution_status \
                 FROM `memory_episode_evidence` WHERE episode_id IN ({placeholders})"
            ),
            values.clone(),
        ))
        .await?
    {
        let id: String = row.try_get("", "episode_id").unwrap_or_default();
        evidence.push((
            id,
            crate::internal::ai::memory::episode::EvidenceEdge {
                kind: row.try_get("", "kind").unwrap_or_default(),
                ref_id: row.try_get("", "ref_id").unwrap_or_default(),
                link_confidence: row.try_get("", "link_confidence").unwrap_or_default(),
                resolution_status: row.try_get("", "resolution_status").unwrap_or_default(),
            },
        ));
    }
    let mut paths: Vec<(String, crate::internal::ai::memory::episode::PathRow)> = Vec::new();
    for row in conn
        .query_all_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "SELECT episode_id, code_path, change_kind, blob_oid_at_end, ended_at \
                 FROM `memory_episode_path` WHERE episode_id IN ({placeholders})"
            ),
            values,
        ))
        .await?
    {
        let id: String = row.try_get("", "episode_id").unwrap_or_default();
        paths.push((
            id,
            crate::internal::ai::memory::episode::PathRow {
                code_path: row.try_get("", "code_path").unwrap_or_default(),
                change_kind: row.try_get("", "change_kind").unwrap_or_default(),
                blob_oid_at_end: row.try_get("", "blob_oid_at_end").ok().flatten(),
                ended_at: row.try_get("", "ended_at").unwrap_or(0),
            },
        ));
    }
    let evidence_map = group_by_episode(evidence);
    let path_map = group_by_episode(paths);
    for episode in episodes.iter_mut() {
        episode.evidence = evidence_map
            .get(&episode.episode_id)
            .cloned()
            .unwrap_or_default();
        episode.paths = path_map
            .get(&episode.episode_id)
            .cloned()
            .unwrap_or_default();
    }
    Ok(())
}

fn group_by_episode<T>(items: Vec<(String, T)>) -> std::collections::HashMap<String, Vec<T>> {
    let mut map: std::collections::HashMap<String, Vec<T>> = std::collections::HashMap::new();
    for (id, item) in items {
        map.entry(id).or_default().push(item);
    }
    map
}

/// Read a single Episode by id; `None` when absent (caller must map to
/// `LBR-MEMORY-002`).
pub async fn read_episode<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    episode_id: &str,
) -> Result<Option<Episode>, MemoryError> {
    use sea_orm::{Statement, Value};

    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT * FROM `memory_episode` WHERE repo_id = ? AND episode_id = ?",
            [
                Value::from(repo_id.to_string()),
                Value::from(episode_id.to_string()),
            ],
        ))
        .await?;

    let Some(row) = row else {
        return Ok(None);
    };
    let mut episode = row_to_episode(&row)?;
    attach_evidence_and_paths(conn, repo_id, std::slice::from_mut(&mut episode)).await?;
    Ok(Some(episode))
}

fn row_to_episode(row: &sea_orm::QueryResult) -> Result<Episode, MemoryError> {
    let source_kind_str: String = row.try_get("", "source_kind").unwrap_or_default();
    let outcome_str: String = row.try_get("", "outcome").unwrap_or_default();
    let source_kind =
        SourceKind::try_from(source_kind_str.as_str()).map_err(MemoryError::Projection)?;
    let outcome = Outcome::try_from(outcome_str.as_str()).map_err(MemoryError::Projection)?;

    let actor: Option<String> = row.try_get("", "actor").ok().flatten();
    let anchor_commit: Option<String> = row.try_get("", "anchor_commit").ok().flatten();
    let change_id: Option<String> = row.try_get("", "change_id").ok().flatten();
    let producer: String = row.try_get("", "producer").unwrap_or_default();

    Ok(Episode {
        episode_id: row.try_get("", "episode_id").unwrap_or_default(),
        repo_id: row.try_get("", "repo_id").unwrap_or_default(),
        source_kind,
        source_key: row.try_get("", "source_key").unwrap_or_default(),
        outcome,
        actor,
        started_at: row.try_get("", "started_at").unwrap_or(0),
        ended_at: row.try_get("", "ended_at").unwrap_or(0),
        anchor_commit,
        change_id,
        title: row.try_get("", "title").unwrap_or_default(),
        body: row.try_get("", "body").unwrap_or_default(),
        content_digest: row.try_get("", "content_digest").unwrap_or_default(),
        producer: producer_cow(producer),
        rules_version: row.try_get("", "rules_version").unwrap_or(0),
        evidence: Vec::new(),
        paths: Vec::new(),
    })
}

async fn attach_evidence_and_paths<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    episodes: &mut [Episode],
) -> Result<(), MemoryError> {
    use std::collections::HashMap;

    use sea_orm::Statement;

    if episodes.is_empty() {
        return Ok(());
    }

    use crate::internal::ai::memory::episode::{EvidenceEdge, PathRow};
    let ids: Vec<String> = episodes.iter().map(|e| e.episode_id.clone()).collect();

    let mut evidence_map: HashMap<String, Vec<EvidenceEdge>> = HashMap::new();
    for row in conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT episode_id, kind, ref_id, link_confidence, resolution_status \
             FROM `memory_episode_evidence` WHERE episode_id IN (SELECT episode_id \
             FROM `memory_episode` WHERE repo_id = ?)",
            [sea_orm::Value::from(repo_id.to_string())],
        ))
        .await?
        .into_iter()
        // Filter through the repo's episodes by id to avoid cross-repo bleed.
        .filter(|row| {
            let id: Option<String> = row.try_get("", "episode_id").ok().flatten();
            id.as_ref().is_some_and(|i| ids.contains(i))
        })
    {
        let id: String = row.try_get("", "episode_id").unwrap_or_default();
        let edge = EvidenceEdge {
            kind: row.try_get("", "kind").unwrap_or_default(),
            ref_id: row.try_get("", "ref_id").unwrap_or_default(),
            link_confidence: row.try_get("", "link_confidence").unwrap_or_default(),
            resolution_status: row.try_get("", "resolution_status").unwrap_or_default(),
        };
        evidence_map.entry(id).or_default().push(edge);
    }

    let mut path_map: HashMap<String, Vec<PathRow>> = HashMap::new();
    let path_rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT episode_id, code_path, change_kind, blob_oid_at_end, ended_at \
             FROM `memory_episode_path` WHERE episode_id IN (SELECT episode_id \
             FROM `memory_episode` WHERE repo_id = ?)",
            [sea_orm::Value::from(repo_id.to_string())],
        ))
        .await?;
    for row in path_rows {
        let id: Option<String> = row.try_get("", "episode_id").ok().flatten();
        if !id.as_ref().is_some_and(|i| ids.contains(i)) {
            continue;
        }
        let id = id.unwrap_or_default();
        let code_path: Vec<u8> = row.try_get("", "code_path").unwrap_or_default();
        let change_kind: String = row.try_get("", "change_kind").unwrap_or_default();
        let blob_oid_at_end: Option<String> = row.try_get("", "blob_oid_at_end").ok().flatten();
        let ended_at = row.try_get("", "ended_at").unwrap_or(0);
        path_map.entry(id).or_default().push(PathRow {
            code_path,
            change_kind,
            blob_oid_at_end,
            ended_at,
        });
    }

    for episode in episodes.iter_mut() {
        if let Some(edges) = evidence_map.remove(&episode.episode_id) {
            episode.evidence = edges;
        }
        if let Some(paths) = path_map.remove(&episode.episode_id) {
            episode.paths = paths;
        }
    }

    Ok(())
}

/// Read the horizon-window operation set, reused for the freshness oracle.
/// (The projection layer keeps the canonical implementation; this mirrors it
/// so the reader can compute the fingerprint without exposing private state.)
async fn commit_operations<C: ConnectionTrait>(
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
    // Keep each IN clause well below SQLite's bind-variable limit while
    // preserving the canonical op-id ordering across batches.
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

/// Present a stored `code_path` byte string for human / `paths_text` output
/// via `quote_pathname_bytes(..., true)` (GC-DM-02). The underlying bytes in
/// `memory_episode_path.code_path` stay byte-exact.
pub fn render_code_path(code_path: &[u8]) -> String {
    super::paths::quote_code_path(code_path)
}

/// Normalize a code path for presentation: strip control characters and any
/// host-absolute / `./` prefix so the `--json` envelope never leaks a local
/// workspace prefix (ER-11). The stored bytes stay byte-exact.
pub fn normalize_path_text(text: &str) -> String {
    let trimmed = text.trim_start_matches("./");
    trimmed
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

// ---------------------------------------------------------------------------
// Backend-agnostic `GitStateStore` read-side (RB-23).
// ---------------------------------------------------------------------------

fn from_storage_source_kind(kind: crate::storage::MemorySourceKind) -> SourceKind {
    match kind {
        crate::storage::MemorySourceKind::Commit => SourceKind::Commit,
        crate::storage::MemorySourceKind::AgentSession => SourceKind::AgentSession,
        crate::storage::MemorySourceKind::AgentRun => SourceKind::AgentRun,
        crate::storage::MemorySourceKind::BridgeOperation => SourceKind::BridgeOperation,
    }
}

fn from_storage_outcome(outcome: crate::storage::MemoryOutcome) -> Outcome {
    match outcome {
        crate::storage::MemoryOutcome::Succeeded => Outcome::Succeeded,
        crate::storage::MemoryOutcome::Failed => Outcome::Failed,
        crate::storage::MemoryOutcome::Aborted => Outcome::Aborted,
        crate::storage::MemoryOutcome::Partial => Outcome::Partial,
        crate::storage::MemoryOutcome::Unknown => Outcome::Unknown,
    }
}

fn record_to_episode(record: crate::storage::MemoryEpisodeRecord) -> Episode {
    Episode {
        episode_id: record.episode_id,
        repo_id: record.repo_id,
        source_kind: from_storage_source_kind(record.source_kind),
        source_key: record.source_key,
        outcome: from_storage_outcome(record.outcome),
        actor: record.actor,
        started_at: record.started_at,
        ended_at: record.ended_at,
        anchor_commit: record.anchor_commit,
        change_id: record.change_id,
        title: record.title,
        body: record.body,
        content_digest: record.content_digest,
        producer: producer_cow(record.producer),
        rules_version: record.rules_version,
        evidence: Vec::new(),
        paths: Vec::new(),
    }
}

async fn attach_children_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    episodes: &mut [Episode],
) -> Result<(), MemoryError> {
    use crate::internal::ai::memory::episode::{EvidenceEdge, PathRow};

    for episode in episodes.iter_mut() {
        let ev_rows = state_store
            .list_memory_episode_evidence(&episode.episode_id)
            .await?;
        episode.evidence = ev_rows
            .into_iter()
            .map(|row| EvidenceEdge {
                kind: row.kind.as_str().to_string(),
                ref_id: row.ref_id,
                link_confidence: row.link_confidence.as_str().to_string(),
                resolution_status: row.resolution_status.as_str().to_string(),
            })
            .collect();

        let path_rows = state_store
            .list_memory_episode_paths(&episode.episode_id)
            .await?;
        episode.paths = path_rows
            .into_iter()
            .map(|row| PathRow {
                code_path: row.code_path,
                change_kind: row.change_kind.as_str().to_string(),
                blob_oid_at_end: row.blob_oid_at_end,
                ended_at: row.ended_at,
            })
            .collect();
    }
    Ok(())
}

/// Read the persisted commit-source projection state and derive freshness via
/// [`crate::storage::GitStateStore`].
pub async fn read_status_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    let Some(state) = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::Commit)
        .await?
    else {
        return Ok(None);
    };
    let operations = super::projection::commit_operations_with_store(state_store, repo_id).await?;
    let current_fingerprint = commit_fingerprint(&operations);
    Ok(Some(ProjectionStatus {
        schema_version: state.schema_version,
        rules_version: state.rules_version,
        horizon_truncated: state.horizon_truncated,
        revoked_count: state.revoked_count,
        aged_out_count: state.aged_out_count,
        rebuilt_at: state.rebuilt_at,
        is_fresh: state.fingerprint == current_fingerprint,
    }))
}

/// Return `Some(true)` if the commit projection is stale, `Some(false)` if it
/// is fresh, and `None` when no projection has ever been derived.
pub async fn projection_is_stale_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Option<bool>, MemoryError> {
    match read_status_with_store(state_store, repo_id).await? {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Read combined `commit` + `agent_session` projection state via
/// [`crate::storage::GitStateStore`] + optional [`crate::storage::CaptureStore`]
/// (Redb and SQLite, DM-05).
pub async fn read_status_with_stores(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    repo_id: &str,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    let commit_status = read_status_with_store(state_store, repo_id).await?;
    let session_record = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::AgentSession)
        .await?;

    let current_session_fp = match capture_store {
        Some(store) => {
            super::derive_agent_session::current_agent_session_fingerprint_with_store(
                store, repo_id,
            )
            .await?
        }
        None => super::derive_agent_session::empty_agent_session_fingerprint(),
    };

    if commit_status.is_none() && session_record.is_none() {
        return Ok(None);
    }

    let session_status = session_record.map(|state| ProjectionStatus {
        schema_version: state.schema_version,
        rules_version: state.rules_version,
        horizon_truncated: state.horizon_truncated,
        revoked_count: state.revoked_count,
        aged_out_count: state.aged_out_count,
        rebuilt_at: state.rebuilt_at,
        is_fresh: state.fingerprint == current_session_fp,
    });

    Ok(Some(merge_projection_statuses(
        commit_status,
        session_status,
        current_session_fp == super::derive_agent_session::empty_agent_session_fingerprint(),
    )))
}

/// Return `Some(true)` if either the commit or `agent_session` projection is
/// stale on a [`crate::storage::GitStateStore`] + optional
/// [`crate::storage::CaptureStore`].
pub async fn projection_is_stale_with_stores(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    repo_id: &str,
) -> Result<Option<bool>, MemoryError> {
    match read_status_with_stores(state_store, capture_store, repo_id).await? {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Read combined `commit` + `agent_session` + `agent_run` projection state via
/// [`crate::storage::GitStateStore`] + optional [`crate::storage::CaptureStore`]
/// + optional `<libra_dir>` (Redb and SQLite, DM-05, DM-07).
pub async fn read_status_with_stores_and_runs(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon_runs: usize,
) -> Result<Option<ProjectionStatus>, MemoryError> {
    let base = read_status_with_stores(state_store, capture_store, repo_id).await?;
    let run_record = state_store
        .get_memory_projection_state(repo_id, crate::storage::MemorySourceKind::AgentRun)
        .await?;

    let current_run_fp = match libra_dir {
        Some(dir) => {
            super::derive_agent_run::current_agent_run_fingerprint(dir, horizon_runs, None)?
        }
        None => super::derive_agent_run::empty_agent_run_fingerprint(),
    };
    let run_source_empty = current_run_fp == super::derive_agent_run::empty_agent_run_fingerprint();

    if base.is_none() && run_record.is_none() {
        return Ok(None);
    }

    let run_status = run_record.map(|state| ProjectionStatus {
        schema_version: state.schema_version,
        rules_version: state.rules_version,
        horizon_truncated: state.horizon_truncated,
        revoked_count: state.revoked_count,
        aged_out_count: state.aged_out_count,
        rebuilt_at: state.rebuilt_at,
        is_fresh: state.fingerprint == current_run_fp,
    });

    Ok(Some(merge_projection_statuses(
        base,
        run_status,
        run_source_empty,
    )))
}

/// Return `Some(true)` if any of `commit`, `agent_session`, or `agent_run`
/// projections is stale on [`crate::storage::GitStateStore`].
pub async fn projection_is_stale_with_stores_and_runs(
    state_store: &dyn crate::storage::GitStateStore,
    capture_store: Option<&dyn crate::storage::CaptureStore>,
    libra_dir: Option<&std::path::Path>,
    repo_id: &str,
    horizon_runs: usize,
) -> Result<Option<bool>, MemoryError> {
    match read_status_with_stores_and_runs(
        state_store,
        capture_store,
        libra_dir,
        repo_id,
        horizon_runs,
    )
    .await?
    {
        Some(status) => Ok(Some(!status.is_fresh)),
        None => Ok(None),
    }
}

/// Count unresolved evidence edges and unknown outcomes on a
/// [`crate::storage::GitStateStore`] (`ADR-DM-11`, Outcome mapping).
pub async fn count_diagnostics_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<(i64, i64), MemoryError> {
    let episodes = state_store.list_memory_episodes(repo_id).await?;
    let mut unresolved = 0_i64;
    let mut unknown = 0_i64;
    for ep in &episodes {
        if ep.outcome == crate::storage::MemoryOutcome::Unknown {
            unknown += 1;
        }
        let edges = state_store
            .list_memory_episode_evidence(&ep.episode_id)
            .await?;
        for edge in edges {
            if edge.resolution_status == crate::storage::MemoryResolutionStatus::Unresolved {
                unresolved += 1;
            }
        }
    }
    Ok((unresolved, unknown))
}

/// List every Episode currently in the projection window for `repo_id` via
/// [`crate::storage::GitStateStore`], ordered deterministically by
/// `(source_kind ASC, source_key ASC)`.
pub async fn list_episodes_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
) -> Result<Vec<Episode>, MemoryError> {
    let mut episodes: Vec<Episode> = state_store
        .list_memory_episodes(repo_id)
        .await?
        .into_iter()
        .map(record_to_episode)
        .collect();
    episodes.sort_by(|a, b| {
        a.source_kind
            .as_str()
            .cmp(b.source_kind.as_str())
            .then_with(|| a.source_key.cmp(&b.source_key))
    });
    attach_children_with_store(state_store, &mut episodes).await?;
    Ok(episodes)
}

/// Bounded deterministic episode read via [`crate::storage::GitStateStore`]:
/// at most `limit` rows in projection order, attaching children only for the
/// selected set.
pub async fn list_episodes_bounded_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    limit: usize,
) -> Result<Vec<Episode>, MemoryError> {
    let mut episodes: Vec<Episode> = state_store
        .list_memory_episodes(repo_id)
        .await?
        .into_iter()
        .map(record_to_episode)
        .collect();
    episodes.sort_by(|a, b| {
        a.source_kind
            .as_str()
            .cmp(b.source_kind.as_str())
            .then_with(|| a.source_key.cmp(&b.source_key))
    });
    episodes.truncate(limit);
    attach_children_with_store(state_store, &mut episodes).await?;
    Ok(episodes)
}

/// Read a single Episode by id for `repo_id` via [`crate::storage::GitStateStore`].
pub async fn read_episode_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    episode_id: &str,
) -> Result<Option<Episode>, MemoryError> {
    let Some(record) = state_store.get_memory_episode(episode_id).await? else {
        return Ok(None);
    };
    if record.repo_id != repo_id {
        return Ok(None);
    }
    let mut episode = record_to_episode(record);
    attach_children_with_store(state_store, std::slice::from_mut(&mut episode)).await?;
    Ok(Some(episode))
}

/// Query projected Episodes touching `code_path` via the `MEMORY_BY_PATH`
/// secondary index on [`crate::storage::GitStateStore`], ordered strictly by
/// `(ended_at DESC, episode_id ASC)` and filtered to `repo_id`.
pub async fn search_episodes_by_path_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    code_path: &[u8],
    since_ended_at: Option<i64>,
    until_ended_at: Option<i64>,
    limit: Option<usize>,
) -> Result<Vec<Episode>, MemoryError> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let path_rows = state_store
        .query_memory_paths_by_path(code_path, since_ended_at, until_ended_at, None)
        .await?;
    let mut out = Vec::new();
    for path_row in path_rows {
        if let Some(episode) =
            read_episode_with_store(state_store, repo_id, &path_row.episode_id).await?
        {
            out.push(episode);
            if let Some(cap) = limit
                && out.len() >= cap
            {
                break;
            }
        }
    }
    Ok(out)
}

/// Read the projected search document row for `episode_id` from
/// `memory_episode_search_doc`.
pub async fn read_episode_search_doc_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    episode_id: &str,
) -> Result<Option<crate::storage::MemoryEpisodeSearchDocRecord>, MemoryError> {
    Ok(state_store
        .get_memory_episode_search_doc(episode_id)
        .await?)
}

/// Full-text substring search across `memory_episode_search_doc` for `repo_id`,
/// ordered deterministically by `(ended_at DESC, episode_id ASC)`.
pub async fn search_episodes_text_with_store(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    query: &str,
    limit: Option<usize>,
) -> Result<Vec<Episode>, MemoryError> {
    if limit == Some(0) {
        return Ok(Vec::new());
    }
    let needle = query.trim().to_ascii_lowercase();
    let docs = state_store.list_memory_episode_search_docs().await?;
    let mut matched = Vec::new();
    for doc in docs {
        let matches_query = needle.is_empty()
            || doc.title.to_ascii_lowercase().contains(&needle)
            || doc.body.to_ascii_lowercase().contains(&needle)
            || doc.paths_text.to_ascii_lowercase().contains(&needle);
        if !matches_query {
            continue;
        }
        if let Some(episode) =
            read_episode_with_store(state_store, repo_id, &doc.episode_id).await?
        {
            matched.push(episode);
        }
    }
    matched.sort_by(|a, b| {
        b.ended_at
            .cmp(&a.ended_at)
            .then_with(|| a.episode_id.cmp(&b.episode_id))
    });
    if let Some(cap) = limit {
        matched.truncate(cap);
    }
    Ok(matched)
}
