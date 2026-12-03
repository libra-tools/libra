//! Terminal `agent_session` Episode derivation (plan-20260926 DM-05).
//!
//! Derives Episodes from terminal `agent_session` rows and their associated
//! `agent_checkpoint` rows across both SQLite and backend-agnostic
//! [`crate::storage::CaptureStore`] (Redb / SQLite).
//!
//! Invariants:
//! - Only terminal emitting states produce an Episode (`stopped` with
//!   `stopped_at IS NOT NULL` -> `succeeded`; `quarantined` -> `aborted`; any
//!   unrecognized stored string -> `unknown`; `pending`/`active`/`condensed`
//!   and `stopped` with `stopped_at IS NULL` do NOT emit).
//! - Selected checkpoint is `max(created_at)`, tie-break `checkpoint_id ASC`.
//! - `anchor_commit` is the selected checkpoint's `parent_commit` (SQL `NULL`
//!   stays `None`; `tree_oid` is NEVER treated as a code tree, ADR-DM-04).
//! - `paths` is ALWAYS empty (`ADR-DM-04`), so `agent_session` Episodes never
//!   enter `memory_episode_path` or `recall --path`.
//! - Every checkpoint edge is tagged `link_confidence = "temporal"` (ADR-DM-11).
//! - Session titles and checkpoint descriptions pass through
//!   [`render_untrusted_findings`] before entering the projection (GC-DM-02).

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap, HashSet},
};

use sea_orm::{ConnectionTrait, Statement, Value};
use sha2::{Digest, Sha256};

use super::{
    episode::{DEFAULT_EPISODE_PRODUCER, Episode, EvidenceEdge, Outcome, SourceKind},
    error::MemoryError,
};
use crate::internal::ai::review::sink::render_untrusted_findings;

/// Normalized raw session row used across SQLite and [`crate::storage::CaptureStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawAgentSession {
    pub session_id: String,
    pub agent_kind: String,
    pub state: String,
    pub started_at: i64,
    pub last_event_at: i64,
    pub stopped_at: Option<i64>,
    pub sync_revision: i64,
    pub repo_id: Option<String>,
}

/// Normalized raw checkpoint row used across SQLite and [`crate::storage::CaptureStore`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RawAgentCheckpoint {
    pub checkpoint_id: String,
    pub session_id: String,
    pub scope: String,
    pub parent_commit: Option<String>,
    pub description: Option<String>,
    pub created_at: i64,
    pub sync_revision: i64,
}

/// Result of deriving `agent_session` Episodes within `horizon`.
#[derive(Clone, Debug)]
pub struct AgentSessionDerivation {
    /// Projected Episodes inside the top-`horizon` window.
    pub episodes: Vec<Episode>,
    /// All `session_id`s for this repository that satisfy the terminal emitting
    /// predicate BEFORE horizon truncation (used to classify `revoked` vs
    /// `aged_out` during reconciliation).
    pub all_emitting_session_ids: HashSet<String>,
    /// Deterministic set fingerprint covering every session in scope and all of
    /// its checkpoints (ADR-DM-03).
    pub fingerprint: String,
    /// `true` when more emitting sessions exist than fit in `horizon`.
    pub horizon_truncated: bool,
}

/// Frozen `Outcome` mapping for `agent_session.state` (plan-20260926 DM-05).
///
/// - `pending` / `active` / `condensed` -> `None` (do not emit)
/// - `stopped` with `stopped_at: Some(_)` -> `Some(Outcome::Succeeded)`
/// - `stopped` with `stopped_at: None` -> `None` (do not emit)
/// - `quarantined` -> `Some(Outcome::Aborted)`
/// - any other stored string -> `Some(Outcome::Unknown)`
pub fn map_agent_session_outcome(state: &str, stopped_at: Option<i64>) -> Option<Outcome> {
    match state {
        "pending" | "active" | "condensed" => None,
        "stopped" => stopped_at.map(|_| Outcome::Succeeded),
        "quarantined" => Some(Outcome::Aborted),
        _ => Some(Outcome::Unknown),
    }
}

fn push_fp_str(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(&(value.len() as u64).to_le_bytes());
    buf.extend_from_slice(value.as_bytes());
}

fn push_fp_opt_str(buf: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            push_fp_str(buf, v);
        }
    }
}

fn push_fp_i64(buf: &mut Vec<u8>, value: i64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_fp_opt_i64(buf: &mut Vec<u8>, value: Option<i64>) {
    match value {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            push_fp_i64(buf, v);
        }
    }
}

/// Deterministic set fingerprint over every derivation input of each session
/// `(session_id, agent_kind, state, started_at, last_event_at, stopped_at, sync_revision)`
/// plus every checkpoint
/// `(checkpoint_id, scope, parent_commit, description, created_at, sync_revision)`
/// for each session using unambiguous length-prefixed framing (plan-20260926
/// "Horizon 窗口", ADR-DM-03).
///
/// Detects:
/// - `stop -> resume` (`state`, `stopped_at`, `sync_revision` changes)
/// - same-second second terminalization (`sync_revision` changes)
/// - in-place checkpoint upserts mutating `scope`, `description`, `parent_commit`,
///   `created_at`, or `sync_revision` under the same `checkpoint_id`
/// - checkpoints appended after terminalization even without a `sync_revision` bump
/// - session metadata mutations (`agent_kind`, `started_at`, `last_event_at`),
///   deletions, or new terminalizations
pub fn agent_session_fingerprint(
    sessions: &[RawAgentSession],
    checkpoints_by_session: &BTreeMap<String, Vec<RawAgentCheckpoint>>,
) -> String {
    let mut session_entries: Vec<Vec<u8>> = sessions
        .iter()
        .map(|session| {
            let mut cp_entries: Vec<Vec<u8>> = checkpoints_by_session
                .get(&session.session_id)
                .map(|cps| {
                    cps.iter()
                        .map(|cp| {
                            let mut cp_buf = Vec::with_capacity(
                                cp.checkpoint_id.len()
                                    + cp.scope.len()
                                    + cp.parent_commit.as_ref().map_or(0, String::len)
                                    + cp.description.as_ref().map_or(0, String::len)
                                    + 48,
                            );
                            push_fp_str(&mut cp_buf, &cp.checkpoint_id);
                            push_fp_str(&mut cp_buf, &cp.scope);
                            push_fp_opt_str(&mut cp_buf, cp.parent_commit.as_deref());
                            push_fp_opt_str(&mut cp_buf, cp.description.as_deref());
                            push_fp_i64(&mut cp_buf, cp.created_at);
                            push_fp_i64(&mut cp_buf, cp.sync_revision);
                            cp_buf
                        })
                        .collect()
                })
                .unwrap_or_default();
            cp_entries.sort();

            let mut sess_buf = Vec::with_capacity(
                session.session_id.len() + session.agent_kind.len() + session.state.len() + 64,
            );
            push_fp_str(&mut sess_buf, &session.session_id);
            push_fp_str(&mut sess_buf, &session.agent_kind);
            push_fp_str(&mut sess_buf, &session.state);
            push_fp_i64(&mut sess_buf, session.started_at);
            push_fp_i64(&mut sess_buf, session.last_event_at);
            push_fp_opt_i64(&mut sess_buf, session.stopped_at);
            push_fp_i64(&mut sess_buf, session.sync_revision);
            sess_buf.extend_from_slice(&(cp_entries.len() as u64).to_le_bytes());
            for cp_entry in cp_entries {
                sess_buf.extend_from_slice(&(cp_entry.len() as u64).to_le_bytes());
                sess_buf.extend_from_slice(&cp_entry);
            }
            sess_buf
        })
        .collect();
    session_entries.sort();

    let mut hasher = Sha256::new();
    hasher.update((session_entries.len() as u64).to_le_bytes());
    for entry in session_entries {
        hasher.update((entry.len() as u64).to_le_bytes());
        hasher.update(&entry);
    }
    format!("{:x}", hasher.finalize())
}

/// Select the canonical checkpoint for an `agent_session`: max `created_at`,
/// tie-broken by `checkpoint_id ASC` (plan-20260926 DM-05).
pub fn select_session_checkpoint(
    checkpoints: &[RawAgentCheckpoint],
) -> Option<&RawAgentCheckpoint> {
    checkpoints.iter().min_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.checkpoint_id.cmp(&b.checkpoint_id))
    })
}

/// Pure derivation from raw session & checkpoint slices for `repo_id` within `horizon`.
pub fn derive_agent_session_episodes_from_raw(
    repo_id: &str,
    horizon: usize,
    all_sessions: Vec<RawAgentSession>,
    checkpoints_by_session: BTreeMap<String, Vec<RawAgentCheckpoint>>,
) -> AgentSessionDerivation {
    // Filter to sessions belonging to `repo_id` (legacy unscoped rows with
    // `repo_id IS NULL` inside this repo's private capture DB are included).
    let scoped_sessions: Vec<RawAgentSession> = all_sessions
        .into_iter()
        .filter(|session| {
            session
                .repo_id
                .as_deref()
                .is_none_or(|stored| stored == repo_id)
        })
        .collect();

    let fingerprint = agent_session_fingerprint(&scoped_sessions, &checkpoints_by_session);

    // Keep only emitting sessions and compute their sort key:
    // `COALESCE(stopped_at, last_event_at) DESC, session_id ASC`.
    let mut emitting: Vec<(RawAgentSession, Outcome, i64)> = scoped_sessions
        .into_iter()
        .filter_map(|session| {
            let outcome = map_agent_session_outcome(&session.state, session.stopped_at)?;
            let ended_at = session.stopped_at.unwrap_or(session.last_event_at);
            Some((session, outcome, ended_at))
        })
        .collect();

    let all_emitting_session_ids: HashSet<String> = emitting
        .iter()
        .map(|(session, _, _)| session.session_id.clone())
        .collect();

    emitting.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.session_id.cmp(&b.0.session_id))
    });

    let horizon_truncated = emitting.len() > horizon;
    emitting.truncate(horizon);

    let mut episodes = Vec::with_capacity(emitting.len());
    for (session, outcome, ended_at) in emitting {
        let mut checkpoints = checkpoints_by_session
            .get(&session.session_id)
            .cloned()
            .unwrap_or_default();
        checkpoints.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.checkpoint_id.cmp(&b.checkpoint_id))
        });

        let selected = select_session_checkpoint(&checkpoints);
        let title = render_untrusted_findings(&format!("{} session", session.agent_kind));
        let body = build_session_body(&checkpoints, selected);
        let anchor_commit = selected.and_then(|cp| cp.parent_commit.clone());

        let evidence: Vec<EvidenceEdge> = checkpoints
            .iter()
            .map(|cp| EvidenceEdge {
                kind: "checkpoint".to_string(),
                ref_id: cp.checkpoint_id.clone(),
                link_confidence: "temporal".to_string(),
                resolution_status: "resolved".to_string(),
            })
            .collect();

        let mut episode = Episode {
            episode_id: Episode::compute_episode_id(
                repo_id,
                SourceKind::AgentSession,
                &session.session_id,
            ),
            repo_id: repo_id.to_string(),
            source_kind: SourceKind::AgentSession,
            source_key: session.session_id.clone(),
            outcome,
            actor: None,
            started_at: session.started_at,
            ended_at,
            anchor_commit,
            change_id: None,
            title,
            body,
            content_digest: String::new(),
            producer: Cow::Borrowed(DEFAULT_EPISODE_PRODUCER),
            rules_version: 1,
            evidence,
            // ADR-DM-04: `agent_session` never emits path rows.
            paths: Vec::new(),
        };
        episode.content_digest = super::episode::content_digest(&episode);
        episodes.push(episode);
    }

    AgentSessionDerivation {
        episodes,
        all_emitting_session_ids,
        fingerprint,
        horizon_truncated,
    }
}

fn build_session_body(
    checkpoints: &[RawAgentCheckpoint],
    selected: Option<&RawAgentCheckpoint>,
) -> String {
    let mut header = format!("checkpoints: {}", checkpoints.len());
    if let Some(cp) = selected {
        header.push_str(&format!("; scope: {}", cp.scope));
    }
    let normalized_header = render_untrusted_findings(&header);
    let Some(desc) = selected
        .and_then(|cp| cp.description.as_deref())
        .filter(|d| !d.is_empty())
    else {
        return normalized_header;
    };
    let normalized_desc = render_untrusted_findings(desc);
    if normalized_desc.is_empty() {
        normalized_header
    } else {
        format!("{normalized_header}\n\n{normalized_desc}")
    }
}

async fn sqlite_table_exists<C: ConnectionTrait>(
    conn: &C,
    table: &str,
) -> Result<bool, MemoryError> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ?",
            [Value::from(table.to_string())],
        ))
        .await?;
    Ok(row.is_some())
}

fn decode_required_col<T: sea_orm::TryGetable>(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
) -> Result<T, MemoryError> {
    row.try_get("", column).map_err(|err| {
        MemoryError::Projection(format!(
            "failed to decode required column `{table}.{column}`: {err}"
        ))
    })
}

fn ensure_sqlite_type(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
    type_alias: &str,
    expected: &[&str],
) -> Result<(), MemoryError> {
    let actual: String = row.try_get("", type_alias).map_err(|err| {
        MemoryError::Projection(format!(
            "failed to inspect SQLite storage type for `{table}.{column}`: {err}"
        ))
    })?;
    if !expected.contains(&actual.as_str()) {
        return Err(MemoryError::Projection(format!(
            "invalid SQLite storage type for `{table}.{column}`: expected {}, found `{actual}`",
            expected.join(" or ")
        )));
    }
    Ok(())
}

fn decode_required_non_empty_text(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
    type_alias: &str,
) -> Result<String, MemoryError> {
    ensure_sqlite_type(row, table, column, type_alias, &["text"])?;
    let value: String = decode_required_col(row, table, column)?;
    if value.is_empty() {
        return Err(MemoryError::Projection(format!(
            "required column `{table}.{column}` must not be empty"
        )));
    }
    Ok(value)
}

fn decode_required_i64(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
    type_alias: &str,
) -> Result<i64, MemoryError> {
    ensure_sqlite_type(row, table, column, type_alias, &["integer"])?;
    decode_required_col(row, table, column)
}

fn decode_optional_text(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
    type_alias: &str,
) -> Result<Option<String>, MemoryError> {
    ensure_sqlite_type(row, table, column, type_alias, &["null", "text"])?;
    row.try_get("", column).map_err(|err| {
        MemoryError::Projection(format!(
            "failed to decode optional column `{table}.{column}`: {err}"
        ))
    })
}

fn decode_optional_i64(
    row: &sea_orm::QueryResult,
    table: &str,
    column: &str,
    type_alias: &str,
) -> Result<Option<i64>, MemoryError> {
    ensure_sqlite_type(row, table, column, type_alias, &["null", "integer"])?;
    row.try_get("", column).map_err(|err| {
        MemoryError::Projection(format!(
            "failed to decode optional column `{table}.{column}`: {err}"
        ))
    })
}

async fn sqlite_column_exists<C: ConnectionTrait>(
    conn: &C,
    table: &str,
    column: &str,
) -> Result<bool, MemoryError> {
    let rows = conn
        .query_all_raw(Statement::from_string(
            conn.get_database_backend(),
            format!("PRAGMA table_info(`{table}`)"),
        ))
        .await?;
    for row in rows {
        let name: String = decode_required_col(&row, "PRAGMA table_info", "name")?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Load raw `agent_session` and `agent_checkpoint` rows from a SQLite capture
/// (or combined repository) database connection.
pub async fn load_raw_agent_sessions_sqlite<C: ConnectionTrait>(
    conn: &C,
) -> Result<
    (
        Vec<RawAgentSession>,
        BTreeMap<String, Vec<RawAgentCheckpoint>>,
    ),
    MemoryError,
> {
    if !sqlite_table_exists(conn, "agent_session").await? {
        return Ok((Vec::new(), BTreeMap::new()));
    }
    let has_repo_id = sqlite_column_exists(conn, "agent_session", "repo_id").await?;
    let has_sync_rev = sqlite_column_exists(conn, "agent_session", "sync_revision").await?;

    let select_sql = match (has_repo_id, has_sync_rev) {
        (true, true) => {
            "SELECT session_id, agent_kind, state, started_at, last_event_at, stopped_at, \
                    sync_revision, repo_id, \
                    typeof(session_id) AS session_id_type, \
                    typeof(agent_kind) AS agent_kind_type, \
                    typeof(state) AS state_type, \
                    typeof(started_at) AS started_at_type, \
                    typeof(last_event_at) AS last_event_at_type, \
                    typeof(stopped_at) AS stopped_at_type, \
                    typeof(sync_revision) AS sync_revision_type, \
                    typeof(repo_id) AS repo_id_type \
             FROM `agent_session`"
        }
        (false, true) => {
            "SELECT session_id, agent_kind, state, started_at, last_event_at, stopped_at, \
                    sync_revision, NULL AS repo_id, \
                    typeof(session_id) AS session_id_type, \
                    typeof(agent_kind) AS agent_kind_type, \
                    typeof(state) AS state_type, \
                    typeof(started_at) AS started_at_type, \
                    typeof(last_event_at) AS last_event_at_type, \
                    typeof(stopped_at) AS stopped_at_type, \
                    typeof(sync_revision) AS sync_revision_type, \
                    'null' AS repo_id_type \
             FROM `agent_session`"
        }
        (true, false) => {
            "SELECT session_id, agent_kind, state, started_at, last_event_at, stopped_at, \
                    0 AS sync_revision, repo_id, \
                    typeof(session_id) AS session_id_type, \
                    typeof(agent_kind) AS agent_kind_type, \
                    typeof(state) AS state_type, \
                    typeof(started_at) AS started_at_type, \
                    typeof(last_event_at) AS last_event_at_type, \
                    typeof(stopped_at) AS stopped_at_type, \
                    'integer' AS sync_revision_type, \
                    typeof(repo_id) AS repo_id_type \
             FROM `agent_session`"
        }
        (false, false) => {
            "SELECT session_id, agent_kind, state, started_at, last_event_at, stopped_at, \
                    0 AS sync_revision, NULL AS repo_id, \
                    typeof(session_id) AS session_id_type, \
                    typeof(agent_kind) AS agent_kind_type, \
                    typeof(state) AS state_type, \
                    typeof(started_at) AS started_at_type, \
                    typeof(last_event_at) AS last_event_at_type, \
                    typeof(stopped_at) AS stopped_at_type, \
                    'integer' AS sync_revision_type, \
                    'null' AS repo_id_type \
             FROM `agent_session`"
        }
    };

    let backend = conn.get_database_backend();
    let session_rows = conn
        .query_all_raw(Statement::from_string(backend, select_sql))
        .await?;

    let mut sessions = Vec::with_capacity(session_rows.len());
    for row in session_rows {
        sessions.push(RawAgentSession {
            session_id: decode_required_non_empty_text(
                &row,
                "agent_session",
                "session_id",
                "session_id_type",
            )?,
            agent_kind: decode_required_non_empty_text(
                &row,
                "agent_session",
                "agent_kind",
                "agent_kind_type",
            )?,
            state: decode_required_non_empty_text(&row, "agent_session", "state", "state_type")?,
            started_at: decode_required_i64(
                &row,
                "agent_session",
                "started_at",
                "started_at_type",
            )?,
            last_event_at: decode_required_i64(
                &row,
                "agent_session",
                "last_event_at",
                "last_event_at_type",
            )?,
            stopped_at: decode_optional_i64(
                &row,
                "agent_session",
                "stopped_at",
                "stopped_at_type",
            )?,
            sync_revision: decode_required_i64(
                &row,
                "agent_session",
                "sync_revision",
                "sync_revision_type",
            )?,
            repo_id: decode_optional_text(&row, "agent_session", "repo_id", "repo_id_type")?,
        });
    }

    let mut checkpoints_by_session: BTreeMap<String, Vec<RawAgentCheckpoint>> = BTreeMap::new();
    if sqlite_table_exists(conn, "agent_checkpoint").await? {
        let has_cp_sync_rev =
            sqlite_column_exists(conn, "agent_checkpoint", "sync_revision").await?;
        let cp_sql = if has_cp_sync_rev {
            "SELECT checkpoint_id, session_id, scope, parent_commit, description, created_at, \
                    sync_revision, \
                    typeof(checkpoint_id) AS checkpoint_id_type, \
                    typeof(session_id) AS session_id_type, \
                    typeof(scope) AS scope_type, \
                    typeof(parent_commit) AS parent_commit_type, \
                    typeof(description) AS description_type, \
                    typeof(created_at) AS created_at_type, \
                    typeof(sync_revision) AS sync_revision_type \
             FROM `agent_checkpoint`"
        } else {
            "SELECT checkpoint_id, session_id, scope, parent_commit, description, created_at, \
                    0 AS sync_revision, \
                    typeof(checkpoint_id) AS checkpoint_id_type, \
                    typeof(session_id) AS session_id_type, \
                    typeof(scope) AS scope_type, \
                    typeof(parent_commit) AS parent_commit_type, \
                    typeof(description) AS description_type, \
                    typeof(created_at) AS created_at_type, \
                    'integer' AS sync_revision_type \
             FROM `agent_checkpoint`"
        };
        let cp_rows = conn
            .query_all_raw(Statement::from_string(backend, cp_sql))
            .await?;
        for row in cp_rows {
            let cp = RawAgentCheckpoint {
                checkpoint_id: decode_required_non_empty_text(
                    &row,
                    "agent_checkpoint",
                    "checkpoint_id",
                    "checkpoint_id_type",
                )?,
                session_id: decode_required_non_empty_text(
                    &row,
                    "agent_checkpoint",
                    "session_id",
                    "session_id_type",
                )?,
                scope: decode_required_non_empty_text(
                    &row,
                    "agent_checkpoint",
                    "scope",
                    "scope_type",
                )?,
                parent_commit: decode_optional_text(
                    &row,
                    "agent_checkpoint",
                    "parent_commit",
                    "parent_commit_type",
                )?,
                description: decode_optional_text(
                    &row,
                    "agent_checkpoint",
                    "description",
                    "description_type",
                )?,
                created_at: decode_required_i64(
                    &row,
                    "agent_checkpoint",
                    "created_at",
                    "created_at_type",
                )?,
                sync_revision: decode_required_i64(
                    &row,
                    "agent_checkpoint",
                    "sync_revision",
                    "sync_revision_type",
                )?,
            };
            checkpoints_by_session
                .entry(cp.session_id.clone())
                .or_default()
                .push(cp);
        }
    }

    Ok((sessions, checkpoints_by_session))
}

/// Derive `agent_session` Episodes and set fingerprint from a SQLite capture
/// (or combined repository) connection.
pub async fn derive_agent_session_episodes<C: ConnectionTrait>(
    capture_conn: &C,
    repo_id: &str,
    horizon: usize,
) -> Result<AgentSessionDerivation, MemoryError> {
    let (sessions, checkpoints) = load_raw_agent_sessions_sqlite(capture_conn).await?;
    Ok(derive_agent_session_episodes_from_raw(
        repo_id,
        horizon,
        sessions,
        checkpoints,
    ))
}

/// Compute the current `agent_session` set fingerprint from SQLite for freshness checks.
pub async fn current_agent_session_fingerprint_sqlite<C: ConnectionTrait>(
    capture_conn: &C,
    repo_id: &str,
) -> Result<String, MemoryError> {
    let (sessions, checkpoints) = load_raw_agent_sessions_sqlite(capture_conn).await?;
    let scoped: Vec<RawAgentSession> = sessions
        .into_iter()
        .filter(|s| s.repo_id.as_deref().is_none_or(|stored| stored == repo_id))
        .collect();
    Ok(agent_session_fingerprint(&scoped, &checkpoints))
}

/// Load raw `agent_session` and `agent_checkpoint` rows from a backend-agnostic
/// [`crate::storage::CaptureStore`] in a single bulk pass (works on both Redb
/// and SQLite, avoiding per-session N+1 checkpoint reads and preserving
/// unrecognized future `agent_session.state` strings for `Outcome::Unknown` parity).
pub async fn load_raw_agent_sessions_with_store(
    capture_store: &dyn crate::storage::CaptureStore,
) -> Result<
    (
        Vec<RawAgentSession>,
        BTreeMap<String, Vec<RawAgentCheckpoint>>,
    ),
    MemoryError,
> {
    let (session_records, checkpoint_records) = capture_store
        .list_sessions_and_checkpoints_for_memory()
        .await?;
    let sessions: Vec<RawAgentSession> = session_records
        .into_iter()
        .map(|rec| RawAgentSession {
            session_id: rec.session_id,
            agent_kind: rec.agent_kind,
            state: rec.state,
            started_at: rec.started_at,
            last_event_at: rec.last_event_at,
            stopped_at: rec.stopped_at,
            sync_revision: rec.sync_revision,
            repo_id: rec.repo_id,
        })
        .collect();

    let mut grouped: HashMap<String, Vec<RawAgentCheckpoint>> =
        HashMap::with_capacity(sessions.len());
    for cp in checkpoint_records {
        grouped
            .entry(cp.session_id.clone())
            .or_default()
            .push(RawAgentCheckpoint {
                checkpoint_id: cp.checkpoint_id,
                session_id: cp.session_id,
                scope: cp.scope,
                parent_commit: cp.parent_commit,
                description: cp.description,
                created_at: cp.created_at,
                sync_revision: cp.sync_revision,
            });
    }
    let checkpoints_by_session: BTreeMap<String, Vec<RawAgentCheckpoint>> =
        grouped.into_iter().collect();

    Ok((sessions, checkpoints_by_session))
}

/// Derive `agent_session` Episodes and set fingerprint from a
/// [`crate::storage::CaptureStore`] (supports both Redb and SQLite).
pub async fn derive_agent_session_episodes_with_store(
    capture_store: &dyn crate::storage::CaptureStore,
    repo_id: &str,
    horizon: usize,
) -> Result<AgentSessionDerivation, MemoryError> {
    let (sessions, checkpoints) = load_raw_agent_sessions_with_store(capture_store).await?;
    Ok(derive_agent_session_episodes_from_raw(
        repo_id,
        horizon,
        sessions,
        checkpoints,
    ))
}

/// Compute the current `agent_session` set fingerprint from a
/// [`crate::storage::CaptureStore`] for freshness checks.
pub async fn current_agent_session_fingerprint_with_store(
    capture_store: &dyn crate::storage::CaptureStore,
    repo_id: &str,
) -> Result<String, MemoryError> {
    let (sessions, checkpoints) = load_raw_agent_sessions_with_store(capture_store).await?;
    let scoped: Vec<RawAgentSession> = sessions
        .into_iter()
        .filter(|s| s.repo_id.as_deref().is_none_or(|stored| stored == repo_id))
        .collect();
    Ok(agent_session_fingerprint(&scoped, &checkpoints))
}

/// Empty-source fingerprint matching a repository with zero captured sessions.
pub fn empty_agent_session_fingerprint() -> String {
    agent_session_fingerprint(&[], &BTreeMap::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(id: &str, state: &str, stopped_at: Option<i64>) -> RawAgentSession {
        RawAgentSession {
            session_id: id.to_string(),
            agent_kind: "claude_code".to_string(),
            state: state.to_string(),
            started_at: 100,
            last_event_at: 150,
            stopped_at,
            sync_revision: 1,
            repo_id: Some("repo-1".to_string()),
        }
    }

    fn sample_checkpoint(
        cp_id: &str,
        session_id: &str,
        parent_commit: Option<&str>,
        description: Option<&str>,
        created_at: i64,
    ) -> RawAgentCheckpoint {
        RawAgentCheckpoint {
            checkpoint_id: cp_id.to_string(),
            session_id: session_id.to_string(),
            scope: "committed".to_string(),
            parent_commit: parent_commit.map(str::to_string),
            description: description.map(str::to_string),
            created_at,
            sync_revision: 0,
        }
    }

    #[test]
    fn checkpoint_edges_are_temporal() {
        let session = sample_session("sess-1", "stopped", Some(200));
        let mut cps = BTreeMap::new();
        cps.insert(
            "sess-1".to_string(),
            vec![
                sample_checkpoint("cp-a", "sess-1", Some("deadbeef"), Some("first"), 110),
                sample_checkpoint("cp-b", "sess-1", Some("cafebabe"), Some("second"), 120),
            ],
        );

        let derived = derive_agent_session_episodes_from_raw("repo-1", 100, vec![session], cps);
        assert_eq!(derived.episodes.len(), 1);
        let ep = &derived.episodes[0];
        assert!(
            ep.paths.is_empty(),
            "ADR-DM-04: agent_session emits no paths"
        );
        assert_eq!(ep.evidence.len(), 2);
        for edge in &ep.evidence {
            assert_eq!(edge.kind, "checkpoint");
            assert_eq!(edge.link_confidence, "temporal");
            assert_eq!(edge.resolution_status, "resolved");
        }
        // ADR-DM-11: temporal edges must never appear in citations.
        let view = super::super::reader::EpisodeView::from_episode(ep);
        assert!(view.citations.is_empty());
        assert_eq!(view.evidence.len(), 2);
        assert!(view.evidence.iter().all(|e| e.confidence == "temporal"));
    }

    #[test]
    fn description_control_char_canary() {
        let session = sample_session("sess-ctrl", "stopped", Some(200));
        let mut cps = BTreeMap::new();
        cps.insert(
            "sess-ctrl".to_string(),
            vec![sample_checkpoint(
                "cp-ctrl",
                "sess-ctrl",
                None,
                Some("\u{1b}[31mred\u{1b}[0m \u{1b}]0;title\u{07}visible\u{0008}text"),
                120,
            )],
        );

        let derived = derive_agent_session_episodes_from_raw("repo-1", 100, vec![session], cps);
        assert_eq!(derived.episodes.len(), 1);
        let body = &derived.episodes[0].body;
        assert!(
            !body.contains('\u{1b}') && !body.contains('\u{07}') && !body.contains('\u{08}'),
            "control/ANSI/OSC bytes must be stripped via render_untrusted_findings: {body:?}"
        );
        assert!(
            body.contains("visible") && body.contains("text"),
            "visible text must survive normalization: {body:?}"
        );
    }

    #[test]
    fn session_outcome_mapping_table_is_exact() {
        assert_eq!(map_agent_session_outcome("pending", None), None);
        assert_eq!(map_agent_session_outcome("active", None), None);
        assert_eq!(map_agent_session_outcome("condensed", Some(10)), None);
        assert_eq!(map_agent_session_outcome("stopped", None), None);
        assert_eq!(
            map_agent_session_outcome("stopped", Some(200)),
            Some(Outcome::Succeeded)
        );
        assert_eq!(
            map_agent_session_outcome("quarantined", None),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_session_outcome("quarantined", Some(200)),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_session_outcome("future_unknown_state", Some(200)),
            Some(Outcome::Unknown)
        );
    }

    #[test]
    fn fingerprint_detects_same_second_terminalization_and_late_checkpoint() {
        let s1 = sample_session("sess-1", "stopped", Some(500));
        let mut s2 = s1.clone();
        s2.sync_revision = 2; // Same stopped_at second, bumped sync_revision.

        let fp1 = agent_session_fingerprint(std::slice::from_ref(&s1), &BTreeMap::new());
        let fp2 = agent_session_fingerprint(&[s2], &BTreeMap::new());
        assert_ne!(
            fp1, fp2,
            "same-second second terminalization must change fingerprint"
        );

        let mut cps = BTreeMap::new();
        cps.insert(
            "sess-1".to_string(),
            vec![sample_checkpoint("cp-late", "sess-1", None, None, 505)],
        );
        let fp_with_cp = agent_session_fingerprint(&[s1], &cps);
        assert_ne!(
            fp1, fp_with_cp,
            "checkpoint appended after terminalization must change fingerprint"
        );
    }

    #[test]
    fn fingerprint_covers_all_session_and_checkpoint_derivation_inputs() {
        let base_session = sample_session("sess-fp", "stopped", Some(500));
        let base_cp = sample_checkpoint(
            "cp-1",
            "sess-fp",
            Some("1111111111111111111111111111111111111111"),
            Some("initial body"),
            450,
        );
        let fp_of = |session: RawAgentSession, cp: RawAgentCheckpoint| {
            let mut cps = BTreeMap::new();
            cps.insert(session.session_id.clone(), vec![cp]);
            agent_session_fingerprint(&[session], &cps)
        };

        let baseline = fp_of(base_session.clone(), base_cp.clone());

        // Checkpoint scope change under identical checkpoint_id.
        let mut cp_scope = base_cp.clone();
        cp_scope.scope = "temporary".to_string();
        assert_ne!(
            baseline,
            fp_of(base_session.clone(), cp_scope),
            "checkpoint scope mutation must flip fingerprint"
        );

        // Checkpoint description change under identical checkpoint_id.
        let mut cp_desc = base_cp.clone();
        cp_desc.description = Some("updated body".to_string());
        assert_ne!(
            baseline,
            fp_of(base_session.clone(), cp_desc),
            "checkpoint description mutation must flip fingerprint"
        );

        // Checkpoint description None vs Some("").
        let mut cp_none = base_cp.clone();
        cp_none.description = None;
        let mut cp_empty = base_cp.clone();
        cp_empty.description = Some(String::new());
        assert_ne!(
            fp_of(base_session.clone(), cp_none),
            fp_of(base_session.clone(), cp_empty),
            "None vs Some(\"\") description must stay distinct"
        );

        // Checkpoint sync_revision change under identical checkpoint_id.
        let mut cp_rev = base_cp.clone();
        cp_rev.sync_revision = 7;
        assert_ne!(
            baseline,
            fp_of(base_session.clone(), cp_rev),
            "checkpoint sync_revision bump must flip fingerprint"
        );

        // Session derivation inputs (`agent_kind`, `started_at`, `last_event_at`).
        let mut s_kind = base_session.clone();
        s_kind.agent_kind = "codex".to_string();
        assert_ne!(baseline, fp_of(s_kind, base_cp.clone()));

        let mut s_start = base_session.clone();
        s_start.started_at = 101;
        assert_ne!(baseline, fp_of(s_start, base_cp.clone()));

        let mut s_last = base_session.clone();
        s_last.last_event_at = 151;
        assert_ne!(baseline, fp_of(s_last, base_cp));
    }
}
