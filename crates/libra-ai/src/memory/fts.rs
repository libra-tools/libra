//! On-demand SQLite FTS5 external-content virtual table and frozen BM25 search
//! (plan-20260926 DM-08, ADR-DM-06).
//!
//! Design invariants:
//! - The content table `memory_episode_search_doc` is owned by migration
//!   `2026092902_memory_path_search` (`DM-10`). The FTS5 virtual table
//!   `memory_episode_fts` is NEVER created in migrations; it is topped up on
//!   demand on the Repository database role ONLY (verified fail-closed by
//!   checking that `memory_episode_search_doc` exists before creation).
//! - On first creation, `CREATE VIRTUAL TABLE IF NOT EXISTS memory_episode_fts`
//!   and `INSERT INTO memory_episode_fts(memory_episode_fts) VALUES('rebuild')`
//!   execute in the SAME transaction so pre-existing content rows are indexed
//!   immediately.
//! - Subsequent deletes/replacements of `memory_episode_search_doc` rows
//!   backfill old values with `('delete', rowid, title, body, paths_text)`
//!   inside the same transaction so external-content postings never corrupt.
//! - BM25 ranking is frozen at `bm25(memory_episode_fts, 8.0, 4.0, 2.0)` with
//!   tie-break `ended_at DESC, episode_id ASC` (`GC-DM-05`); weights are never
//!   caller-configurable.
//! - Query normalization enforces hard limits (4 KiB total, 256 B per term,
//!   32 terms max, non-empty, no NUL bytes) and escapes every term as a
//!   double-quoted FTS5 phrase literal with internal `"` doubled (`LBR-MEMORY-003`
//!   on violation).
//! - Deterministic test fault injection (`LIBRA_TEST=1` +
//!   `LIBRA_TEST_MEMORY_FTS_UNAVAILABLE=1`) disables FTS capability cleanly so
//!   only `search` degrades to `LBR-MEMORY-004` while all other subcommands
//!   continue functioning.

use sea_orm::{ConnectionTrait, DatabaseConnection, Statement, TransactionTrait, Value};

use super::{
    error::MemoryError,
    query::MAX_RECALL_LIMIT,
    reader::{EPISODE_SELECTOR_VERSION, EpisodeView, EvidenceView, PathView, read_episode},
};

/// Maximum raw UTF-8 byte length of a `libra memory search` query (4 KiB).
pub const MAX_FTS_QUERY_BYTES: usize = 4 * 1024;

/// Maximum UTF-8 byte length of a single whitespace-delimited search term (256 B).
pub const MAX_FTS_TERM_BYTES: usize = 256;

/// Maximum number of whitespace-delimited search terms permitted in one query.
pub const MAX_FTS_TERMS: usize = 32;

/// Maximum number of `memory_episode_search_doc` rowids fetched per keyset page
/// during scoped FTS5 external-content deletion.
pub const FTS_DELETE_ROWID_PAGE_SIZE: usize = 64;

/// Soft UTF-8 payload byte budget for materializing `(title, body, paths_text)`
/// rows in a single FTS5 external-content deletion batch (4 MiB).
///
/// A single row exceeding this budget is processed alone so peak Rust memory
/// inside the transaction stays `O(max(single_doc, FTS_DELETE_BATCH_MAX_BYTES))`
/// instead of `O(total_corpus)`.
pub const FTS_DELETE_BATCH_MAX_BYTES: usize = 4 * 1024 * 1024;

/// Frozen BM25 column weights `(title, body, paths_text)` (plan-20260926 DM-08).
pub const FROZEN_BM25_WEIGHTS: (f64, f64, f64) = (8.0, 4.0, 2.0);

/// Test-only environment variable injecting FTS5 capability failure when paired
/// with `LIBRA_TEST=1` (plan-20260926 R03).
pub const FTS_UNAVAILABLE_INJECT_ENV: &str = "LIBRA_TEST_MEMORY_FTS_UNAVAILABLE";

pub(super) const CREATE_FTS_TABLE_SQL: &str = "\
CREATE VIRTUAL TABLE IF NOT EXISTS `memory_episode_fts` USING fts5( \
    title, \
    body, \
    paths_text, \
    content='memory_episode_search_doc', \
    content_rowid='rowid', \
    tokenize='unicode61 remove_diacritics 2' \
)";

const REBUILD_FTS_SQL: &str =
    "INSERT INTO `memory_episode_fts`(`memory_episode_fts`) VALUES('rebuild')";

const INTEGRITY_CHECK_FTS_SQL: &str =
    "INSERT INTO `memory_episode_fts`(`memory_episode_fts`) VALUES('integrity-check')";

/// Frozen BM25 query SQL — weights `(8.0, 4.0, 2.0)` are hardcoded and never
/// caller-supplied; tie-break is `e.ended_at DESC, e.episode_id ASC`.
const SEARCH_FTS_SQL: &str = "\
SELECT e.episode_id, \
       bm25(`memory_episode_fts`, 8.0, 4.0, 2.0) AS score \
FROM `memory_episode_fts` \
JOIN `memory_episode_search_doc` d ON d.rowid = `memory_episode_fts`.rowid \
JOIN `memory_episode` e ON e.episode_id COLLATE BINARY = d.episode_id \
WHERE `memory_episode_fts` MATCH ? \
  AND e.repo_id COLLATE BINARY = ? \
ORDER BY score ASC, e.ended_at DESC, e.episode_id ASC \
LIMIT ?";

/// Outcome of the FTS5 `'integrity-check'` probe surfaced by `libra memory status`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum FtsIntegrityStatus {
    Ok,
    NotInitialized,
    Unavailable,
    Failed,
}

impl FtsIntegrityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NotInitialized => "not-initialized",
            Self::Unavailable => "unavailable",
            Self::Failed => "failed",
        }
    }
}

/// A single full-text search hit returned by `libra memory search`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SearchHit {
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
    pub bm25_score: f64,
    /// Non-temporal citations ONLY (`link_confidence != "temporal"`, ADR-DM-11).
    pub citations: Vec<EvidenceView>,
    /// All evidence edges; temporal edges carry `"confidence": "temporal"`.
    pub evidence: Vec<EvidenceView>,
    pub paths: Vec<PathView>,
}

/// Envelope payload returned by `libra memory search`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SearchResult {
    pub selector_version: i64,
    pub stale: bool,
    pub query: String,
    pub limit: usize,
    pub hits: Vec<SearchHit>,
}

/// Return `true` when the deterministic FTS capability failure test hook is
/// active (`LIBRA_TEST=1` and `LIBRA_TEST_MEMORY_FTS_UNAVAILABLE=1`).
pub fn is_fts_unavailable_injected() -> bool {
    std::env::var_os("LIBRA_TEST").is_some_and(|v| v == "1")
        && std::env::var_os(FTS_UNAVAILABLE_INJECT_ENV).is_some_and(|v| v == "1")
}

/// Validate a raw `libra memory search` query string against the DM-08 hard
/// bounds (4 KiB total, 256 B per term, 32 terms max, non-empty, no NUL bytes)
/// and escape every whitespace-delimited term as a double-quoted FTS5 literal
/// phrase with internal `"` doubled.
///
/// Violations return [`MemoryError::InvalidSearchQuery`] (`LBR-MEMORY-003`).
pub fn normalize_and_escape_fts_query(raw: &str) -> Result<String, MemoryError> {
    if raw.len() > MAX_FTS_QUERY_BYTES {
        return Err(MemoryError::InvalidSearchQuery(format!(
            "search query length {} exceeds maximum allowed {} bytes",
            raw.len(),
            MAX_FTS_QUERY_BYTES
        )));
    }
    if raw.contains('\0') {
        return Err(MemoryError::InvalidSearchQuery(
            "search query must not contain NUL bytes".to_string(),
        ));
    }

    let mut escaped_terms = Vec::new();
    for term in raw.split_whitespace() {
        if escaped_terms.len() >= MAX_FTS_TERMS {
            return Err(MemoryError::InvalidSearchQuery(format!(
                "search query exceeds maximum allowed {MAX_FTS_TERMS} terms"
            )));
        }
        if term.len() > MAX_FTS_TERM_BYTES {
            return Err(MemoryError::InvalidSearchQuery(format!(
                "search term byte length {} exceeds maximum allowed {MAX_FTS_TERM_BYTES} bytes",
                term.len()
            )));
        }
        let escaped = term.replace('"', "\"\"");
        escaped_terms.push(format!("\"{escaped}\""));
    }

    if escaped_terms.is_empty() {
        return Err(MemoryError::InvalidSearchQuery(
            "search query must contain at least one non-whitespace term".to_string(),
        ));
    }

    Ok(escaped_terms.join(" "))
}

async fn sqlite_table_exists<C: ConnectionTrait>(
    conn: &C,
    table_name: &str,
) -> Result<bool, MemoryError> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT 1 AS present FROM sqlite_master WHERE type = 'table' AND name = ?",
            [Value::from(table_name.to_string())],
        ))
        .await?;
    Ok(row.is_some())
}

/// Return `true` when the `memory_episode_fts` virtual table currently exists
/// in `conn`.
pub async fn fts_table_exists<C: ConnectionTrait>(conn: &C) -> Result<bool, MemoryError> {
    sqlite_table_exists(conn, "memory_episode_fts").await
}

fn invalid_index() -> MemoryError {
    MemoryError::Database(sea_orm::DbErr::Custom(
        "unexpected Memory index layout or write count; preserve the database and verify a copy with a supported FTS5 build".into(),
    ))
}

pub(super) async fn write_index_present<C: ConnectionTrait>(conn: &C) -> Result<bool, MemoryError> {
    index_present(conn, false).await
}

async fn index_present<C: ConnectionTrait>(conn: &C, search: bool) -> Result<bool, MemoryError> {
    use crate::storage::git_state_store::{MEMORY_FTS_CONFIG_SQL, MEMORY_FTS_LAYOUT_SQL};
    for sql in [MEMORY_FTS_LAYOUT_SQL, MEMORY_FTS_CONFIG_SQL] {
        let row = conn
            .query_one_raw(Statement::from_string(conn.get_database_backend(), sql))
            .await?
            .ok_or_else(invalid_index)?;
        match row.try_get_by_index::<i64>(0)? {
            0 if sql == MEMORY_FTS_LAYOUT_SQL => return Ok(false),
            // table_list cannot identify shadows without the virtual module.
            // Probe only after validating the catalog and config version.
            0 if search => {
                if let Err(err) = conn
                    .query_one_raw(Statement::from_string(
                        conn.get_database_backend(),
                        "SELECT rowid FROM main.memory_episode_fts LIMIT 0",
                    ))
                    .await
                {
                    if is_sqlite_fts5_capability_missing(&err) {
                        return Err(MemoryError::FtsUnavailable(err.to_string()));
                    }
                    return Err(MemoryError::Database(err));
                }
                return Err(invalid_index());
            }
            1 => (),
            _ => return Err(invalid_index()),
        }
    }
    Ok(true)
}

/// Return `true` when `err` indicates that SQLite lacks FTS5 module or
/// tokenizer support (as opposed to a real I/O, locking, trigger, constraint,
/// or database corruption error).
fn is_sqlite_fts5_capability_missing(err: &sea_orm::DbErr) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("no such module: fts5") || msg.contains("no such tokenizer:")
}

// A non-repository has neither content nor index. Any surviving FTS object
// without external content means the catalog is incomplete.
async fn content_present<C: ConnectionTrait>(conn: &C) -> Result<bool, MemoryError> {
    if sqlite_table_exists(conn, "memory_episode_search_doc").await? {
        return Ok(true);
    }
    if conn
        .query_one_raw(Statement::from_string(
            conn.get_database_backend(),
            "SELECT 1 FROM main.sqlite_schema WHERE lower(name) GLOB 'memory_episode_fts*' LIMIT 1",
        ))
        .await?
        .is_some()
    {
        return Err(invalid_index());
    }
    Ok(false)
}

/// Top up the `memory_episode_fts` external-content virtual table inside an
/// existing transaction on a Repository database (ADR-DM-06, GC-13).
///
/// Refuses fail-closed if `memory_episode_search_doc` does not exist (ensuring
/// config/system databases never receive the virtual table). When creating the
/// virtual table for the first time, immediately runs
/// `INSERT INTO memory_episode_fts(memory_episode_fts) VALUES('rebuild')`
/// inside the same transaction so pre-existing content rows become searchable.
///
/// Returns `Ok(true)` if the virtual table was freshly created and backfilled,
/// `Ok(false)` if it already existed.
pub async fn ensure_fts_table_in_txn<C: ConnectionTrait>(conn: &C) -> Result<bool, MemoryError> {
    if is_fts_unavailable_injected() {
        return Err(MemoryError::FtsUnavailable(
            "FTS5 capability disabled by LIBRA_TEST_MEMORY_FTS_UNAVAILABLE".to_string(),
        ));
    }

    // Repository-role guard (GC-13): only create the FTS virtual table on a
    // database that actually owns the DM-10 `memory_episode_search_doc` table.
    if !content_present(conn).await? {
        return Err(MemoryError::FtsUnavailable(
            "memory_episode_search_doc content table is absent (Repository role required)"
                .to_string(),
        ));
    }

    if index_present(conn, true).await? {
        return Ok(false);
    }

    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_string(backend, CREATE_FTS_TABLE_SQL))
        .await
        .map_err(|err| {
            if is_sqlite_fts5_capability_missing(&err) {
                MemoryError::FtsUnavailable(format!("failed to create memory_episode_fts: {err}"))
            } else {
                MemoryError::Database(err)
            }
        })?;

    // After CREATE succeeds, even capability errors must roll back the DDL.
    rebuild_index(conn).await?;
    Ok(true)
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static FAIL_REBUILD: ();
}

async fn rebuild_index<C: ConnectionTrait>(conn: &C) -> Result<(), MemoryError> {
    conn.execute_raw(Statement::from_string(
        conn.get_database_backend(),
        REBUILD_FTS_SQL,
    ))
    .await?;
    #[cfg(test)]
    if FAIL_REBUILD.try_with(|_| ()).is_ok() {
        // A real SQLite statement error after the backfill, before commit.
        conn.execute_unprepared("SELECT * FROM injected_fts_rebuild_failure")
            .await?;
    }
    Ok(())
}

/// Transactionally ensure `memory_episode_fts` exists (creating and backfilling
/// it atomically on first use).
pub async fn ensure_fts_table(conn: &DatabaseConnection) -> Result<bool, MemoryError> {
    if is_fts_unavailable_injected() {
        return Err(MemoryError::FtsUnavailable(
            "FTS5 capability disabled by LIBRA_TEST_MEMORY_FTS_UNAVAILABLE".to_string(),
        ));
    }
    let txn = conn.begin().await?;
    let created = ensure_fts_table_in_txn(&txn).await?;
    txn.commit().await?;
    Ok(created)
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static FAIL_POSTING: std::cell::Cell<usize>;
}

// A successful FTS command must affect exactly one posting. Faults are
// task-local, after the real statement, so tests also exercise rollback.
async fn execute_posting<C: ConnectionTrait>(
    conn: &C,
    stmt: Statement,
) -> Result<u64, MemoryError> {
    let result = conn.execute_raw(stmt).await?;
    #[cfg(test)]
    if FAIL_POSTING
        .try_with(|remaining| {
            remaining.set(remaining.get().saturating_sub(1));
            remaining.get() == 0
        })
        .unwrap_or(false)
    {
        return Err(sea_orm::DbErr::Exec(sea_orm::RuntimeErr::Internal(
            "no such module: fts5".into(),
        ))
        .into());
    }
    Ok(result.rows_affected())
}

/// Delete a single episode's `memory_episode_search_doc` row and, when
/// `memory_episode_fts` exists, backfill its old values with an FTS5 `'delete'`
/// command inside the caller's transaction (`DM-08` AC2).
pub(crate) async fn fts_delete_search_doc_for_episode<C: ConnectionTrait>(
    conn: &C,
    indexed: bool,
    episode_id: &str,
) -> Result<(), MemoryError> {
    let backend = conn.get_database_backend();
    let removed = if indexed {
        Some(execute_posting(
            conn,
            Statement::from_sql_and_values(
                backend,
            "INSERT INTO main.memory_episode_fts(memory_episode_fts,rowid,title,body,paths_text) \
             SELECT 'delete',rowid,title,body,paths_text FROM main.memory_episode_search_doc WHERE episode_id COLLATE BINARY=?",
                [episode_id.into()],
            ),
        ).await?)
    } else {
        None
    };
    let deleted = conn
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "DELETE FROM memory_episode_search_doc WHERE episode_id COLLATE BINARY=?",
            [episode_id.into()],
        ))
        .await?
        .rows_affected();
    if removed.is_some_and(|n| n != deleted) {
        return Err(invalid_index());
    }
    Ok(())
}

/// Telemetry returned by bounded scoped FTS deletion (used by tests to verify
/// multi-page and byte-budgeted execution).
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FtsDeleteScopeStats {
    pub(crate) pages_scanned: usize,
    pub(crate) fetch_batches: usize,
    pub(crate) docs_deleted: usize,
}

async fn delete_search_docs_sql_only<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    source_kind: Option<&str>,
) -> Result<(), MemoryError> {
    let backend = conn.get_database_backend();
    match source_kind {
        Some(kind) => {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM `memory_episode_search_doc` WHERE episode_id COLLATE BINARY IN \
                 (SELECT episode_id FROM `memory_episode` \
                  WHERE repo_id COLLATE BINARY = ? AND source_kind COLLATE BINARY = ?)",
                [
                    Value::from(repo_id.to_string()),
                    Value::from(kind.to_string()),
                ],
            ))
            .await?;
        }
        None => {
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM `memory_episode_search_doc` WHERE episode_id COLLATE BINARY IN \
                 (SELECT episode_id FROM `memory_episode` WHERE repo_id COLLATE BINARY = ?)",
                [Value::from(repo_id.to_string())],
            ))
            .await?;
        }
    }
    Ok(())
}

async fn fetch_search_doc_rowid_page<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    source_kind: Option<&str>,
    after_rowid: Option<i64>,
    page_size: usize,
) -> Result<Vec<(i64, usize)>, MemoryError> {
    let backend = conn.get_database_backend();
    let limit = i64::try_from(page_size).unwrap_or(i64::MAX);
    let (sql, values): (&str, Vec<Value>) = match (source_kind, after_rowid) {
        (Some(kind), Some(last_rowid)) => (
            "SELECT d.rowid AS rowid, \
                    length(CAST(d.title AS BLOB)) \
                    + length(CAST(d.body AS BLOB)) \
                    + length(CAST(d.paths_text AS BLOB)) AS doc_bytes \
             FROM `memory_episode_search_doc` d \
             JOIN `memory_episode` e ON e.episode_id COLLATE BINARY = d.episode_id \
             WHERE e.repo_id COLLATE BINARY = ? AND e.source_kind COLLATE BINARY = ? AND d.rowid > ? \
             ORDER BY d.rowid ASC \
             LIMIT ?",
            vec![
                Value::from(repo_id.to_string()),
                Value::from(kind.to_string()),
                Value::from(last_rowid),
                Value::from(limit),
            ],
        ),
        (Some(kind), None) => (
            "SELECT d.rowid AS rowid, \
                    length(CAST(d.title AS BLOB)) \
                    + length(CAST(d.body AS BLOB)) \
                    + length(CAST(d.paths_text AS BLOB)) AS doc_bytes \
             FROM `memory_episode_search_doc` d \
             JOIN `memory_episode` e ON e.episode_id COLLATE BINARY = d.episode_id \
             WHERE e.repo_id COLLATE BINARY = ? AND e.source_kind COLLATE BINARY = ? \
             ORDER BY d.rowid ASC \
             LIMIT ?",
            vec![
                Value::from(repo_id.to_string()),
                Value::from(kind.to_string()),
                Value::from(limit),
            ],
        ),
        (None, Some(last_rowid)) => (
            "SELECT d.rowid AS rowid, \
                    length(CAST(d.title AS BLOB)) \
                    + length(CAST(d.body AS BLOB)) \
                    + length(CAST(d.paths_text AS BLOB)) AS doc_bytes \
             FROM `memory_episode_search_doc` d \
             JOIN `memory_episode` e ON e.episode_id COLLATE BINARY = d.episode_id \
             WHERE e.repo_id COLLATE BINARY = ? AND d.rowid > ? \
             ORDER BY d.rowid ASC \
             LIMIT ?",
            vec![
                Value::from(repo_id.to_string()),
                Value::from(last_rowid),
                Value::from(limit),
            ],
        ),
        (None, None) => (
            "SELECT d.rowid AS rowid, \
                    length(CAST(d.title AS BLOB)) \
                    + length(CAST(d.body AS BLOB)) \
                    + length(CAST(d.paths_text AS BLOB)) AS doc_bytes \
             FROM `memory_episode_search_doc` d \
             JOIN `memory_episode` e ON e.episode_id COLLATE BINARY = d.episode_id \
             WHERE e.repo_id COLLATE BINARY = ? \
             ORDER BY d.rowid ASC \
             LIMIT ?",
            vec![Value::from(repo_id.to_string()), Value::from(limit)],
        ),
    };

    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(backend, sql, values))
        .await?;
    let mut page = Vec::with_capacity(rows.len());
    for row in rows {
        let rowid: i64 = row.try_get("", "rowid")?;
        let doc_bytes_i64: i64 = row.try_get("", "doc_bytes")?;
        let doc_bytes = usize::try_from(doc_bytes_i64).unwrap_or(usize::MAX);
        page.push((rowid, doc_bytes));
    }
    Ok(page)
}

/// Partition `(rowid, doc_bytes)` pairs into sub-batches whose combined payload
/// fits within `batch_max_bytes`. Any single document exceeding
/// `batch_max_bytes` is placed in its own 1-element batch so peak memory is
/// strictly bounded to `max(single_doc_bytes, batch_max_bytes)`.
fn partition_rowid_batches(page: &[(i64, usize)], batch_max_bytes: usize) -> Vec<Vec<i64>> {
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;

    for &(rowid, doc_bytes) in page {
        if !current.is_empty() && current_bytes.saturating_add(doc_bytes) > batch_max_bytes {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current.push(rowid);
        current_bytes = current_bytes.saturating_add(doc_bytes);
        if current_bytes >= batch_max_bytes {
            batches.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

async fn delete_fts_and_search_doc_batch<C: ConnectionTrait>(
    conn: &C,
    rowids: &[i64],
) -> Result<usize, MemoryError> {
    if rowids.is_empty() {
        return Ok(0);
    }
    let backend = conn.get_database_backend();
    let placeholders = rowids.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
    let values: Vec<Value> = rowids.iter().copied().map(Value::from).collect();

    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            format!(
                "SELECT rowid, title, body, paths_text \
                 FROM `memory_episode_search_doc` \
                 WHERE rowid IN ({placeholders}) \
                 ORDER BY rowid ASC"
            ),
            values.clone(),
        ))
        .await?;

    let mut deleted = 0usize;
    for old in rows {
        let rowid: i64 = old.try_get("", "rowid")?;
        let title: String = old.try_get("", "title")?;
        let body: String = old.try_get("", "body")?;
        let paths_text: String = old.try_get("", "paths_text")?;
        let result = execute_posting(
            conn,
            Statement::from_sql_and_values(
                backend,
                "INSERT INTO `memory_episode_fts` \
                 (`memory_episode_fts`, rowid, title, body, paths_text) \
                 VALUES('delete', ?, ?, ?, ?)",
                [rowid.into(), title.into(), body.into(), paths_text.into()],
            ),
        )
        .await?;
        if result != 1 {
            return Err(invalid_index());
        }
        deleted += 1;
    }
    let result = conn
        .execute_raw(Statement::from_sql_and_values(
            backend,
            format!("DELETE FROM `memory_episode_search_doc` WHERE rowid IN ({placeholders})"),
            values,
        ))
        .await?;
    if deleted != rowids.len() || result.rows_affected() != deleted as u64 {
        return Err(invalid_index());
    }
    Ok(deleted)
}

/// Delete all `memory_episode_search_doc` rows for `repo_id` (optionally scoped
/// to `source_kind`) in keyset-paginated, byte-bounded batches so peak memory
/// stays `O(batch)` even when episodes carry multi-megabyte findings bodies.
pub(crate) async fn fts_delete_search_docs_for_scope_with_budget<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    source_kind: Option<&str>,
    page_size: usize,
    batch_max_bytes: usize,
) -> Result<FtsDeleteScopeStats, MemoryError> {
    let fts_present = write_index_present(conn).await?;
    if !fts_present {
        delete_search_docs_sql_only(conn, repo_id, source_kind).await?;
        return Ok(FtsDeleteScopeStats {
            pages_scanned: 0,
            fetch_batches: 0,
            docs_deleted: 0,
        });
    }

    // Clamp page_size below SQLite's bind-variable limit while keeping keyset
    // pages compact.
    let effective_page_size = page_size.clamp(1, 500);
    let mut after_rowid: Option<i64> = None;
    let mut stats = FtsDeleteScopeStats {
        pages_scanned: 0,
        fetch_batches: 0,
        docs_deleted: 0,
    };

    loop {
        let page = fetch_search_doc_rowid_page(
            conn,
            repo_id,
            source_kind,
            after_rowid,
            effective_page_size,
        )
        .await?;
        if page.is_empty() {
            break;
        }
        stats.pages_scanned += 1;
        let last_rowid = page[page.len() - 1].0;

        for batch in partition_rowid_batches(&page, batch_max_bytes) {
            stats.fetch_batches += 1;
            stats.docs_deleted += delete_fts_and_search_doc_batch(conn, &batch).await?;
        }

        if page.len() < effective_page_size || last_rowid == i64::MAX {
            break;
        }
        after_rowid = Some(last_rowid);
    }

    Ok(stats)
}

/// Delete all `memory_episode_search_doc` rows for `repo_id` (optionally scoped
/// to `source_kind`) while backfilling FTS5 `'delete'` commands inside the
/// caller's transaction so external-content postings remain consistent.
pub(crate) async fn fts_delete_search_docs_for_scope<C: ConnectionTrait>(
    conn: &C,
    repo_id: &str,
    source_kind: Option<&str>,
) -> Result<(), MemoryError> {
    fts_delete_search_docs_for_scope_with_budget(
        conn,
        repo_id,
        source_kind,
        FTS_DELETE_ROWID_PAGE_SIZE,
        FTS_DELETE_BATCH_MAX_BYTES,
    )
    .await?;
    Ok(())
}

/// Publish after the caller has withdrawn every displaced document.
pub(crate) async fn fts_insert_search_doc<C: ConnectionTrait>(
    conn: &C,
    indexed: bool,
    episode_id: &str,
    title: &str,
    body: &str,
    paths_text: &str,
) -> Result<(), MemoryError> {
    let backend = conn.get_database_backend();
    let inserted = conn
        .execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO `memory_episode_search_doc` \
         (`episode_id`, `title`, `body`, `paths_text`) \
         VALUES (?, ?, ?, ?)",
            [
                Value::from(episode_id.to_string()),
                Value::from(title.to_string()),
                Value::from(body.to_string()),
                Value::from(paths_text.to_string()),
            ],
        ))
        .await?;

    if inserted.rows_affected() != 1 {
        return Err(invalid_index());
    }
    if indexed {
        let published = execute_posting(
            conn,
            Statement::from_sql_and_values(
                backend,
            "INSERT INTO main.memory_episode_fts(rowid,title,body,paths_text) \
             SELECT rowid,title,body,paths_text FROM main.memory_episode_search_doc WHERE episode_id COLLATE BINARY=?",
                [episode_id.into()],
            ),
        ).await?;
        if published != 1 {
            return Err(invalid_index());
        }
    }
    Ok(())
}

/// Only an absent index may stay absent on an engine without FTS5.
/// Search disablement does not change the obligations of an existing writer.
pub(crate) async fn fts_sync_after_rebuild_in_txn<C: ConnectionTrait>(
    conn: &C,
) -> Result<(), MemoryError> {
    if !content_present(conn).await? {
        return Ok(());
    }
    if write_index_present(conn).await? {
        rebuild_index(conn).await?;
    } else {
        match ensure_fts_table_in_txn(conn).await {
            Ok(_) | Err(MemoryError::FtsUnavailable(_)) => (),
            Err(other) => return Err(other),
        }
    }
    Ok(())
}

/// Run the SQLite FTS5 `'integrity-check'` command on `memory_episode_fts`
/// (`DM-08` AC8).
///
/// Never fails `memory status` when FTS capability is unavailable or not yet
/// initialized; surfaces an explicit [`FtsIntegrityStatus`].
pub async fn check_fts_integrity<C: ConnectionTrait>(
    conn: &C,
) -> Result<FtsIntegrityStatus, MemoryError> {
    if is_fts_unavailable_injected() {
        return Ok(FtsIntegrityStatus::Unavailable);
    }
    if !fts_table_exists(conn).await? {
        return Ok(FtsIntegrityStatus::NotInitialized);
    }
    let backend = conn.get_database_backend();
    match conn
        .execute_raw(Statement::from_string(backend, INTEGRITY_CHECK_FTS_SQL))
        .await
    {
        Ok(_) => Ok(FtsIntegrityStatus::Ok),
        Err(err) if is_sqlite_fts5_capability_missing(&err) => Ok(FtsIntegrityStatus::Unavailable),
        Err(_) => Ok(FtsIntegrityStatus::Failed),
    }
}

/// Execute a frozen BM25 full-text search against `memory_episode_fts` for
/// `repo_id` (`DM-08`).
///
/// Tops up `memory_episode_fts` on demand (and backfills pre-existing rows on
/// first create), validates and escapes `query` (`LBR-MEMORY-003`), enforces
/// `1..=MAX_RECALL_LIMIT`, orders by `bm25(memory_episode_fts, 8.0, 4.0, 2.0)`
/// with tie-break `ended_at DESC, episode_id ASC`, and hydrates each matching
/// Episode with `citations` (non-temporal only), `evidence`, and `paths`.
pub async fn search_episodes_fts(
    conn: &DatabaseConnection,
    repo_id: &str,
    query: &str,
    limit: usize,
    stale: bool,
) -> Result<SearchResult, MemoryError> {
    if limit == 0 || limit > MAX_RECALL_LIMIT {
        return Err(MemoryError::InvalidSearchQuery(format!(
            "search limit {limit} is outside allowed range 1..={MAX_RECALL_LIMIT}"
        )));
    }
    let escaped_query = normalize_and_escape_fts_query(query)?;
    ensure_fts_table(conn).await?;

    let backend = conn.get_database_backend();
    let rows = conn
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            SEARCH_FTS_SQL,
            [
                Value::from(escaped_query),
                Value::from(repo_id.to_string()),
                Value::from(i64::try_from(limit).unwrap_or(i64::MAX)),
            ],
        ))
        .await
        .map_err(|err| {
            if is_sqlite_fts5_capability_missing(&err) {
                MemoryError::FtsUnavailable(format!("memory FTS5 search query failed: {err}"))
            } else {
                MemoryError::Database(err)
            }
        })?;

    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let ep_id: String = row.try_get("", "episode_id")?;
        let bm25_score: f64 = row.try_get("", "score")?;
        if let Some(episode) = read_episode(conn, repo_id, &ep_id).await? {
            let view = EpisodeView::from_episode(&episode);
            hits.push(SearchHit {
                episode_id: view.episode_id,
                repo_id: view.repo_id,
                source_kind: view.source_kind,
                source_key: view.source_key,
                outcome: view.outcome,
                actor: view.actor,
                started_at: view.started_at,
                ended_at: view.ended_at,
                anchor_commit: view.anchor_commit,
                change_id: view.change_id,
                title: view.title,
                body: view.body,
                bm25_score,
                citations: view.citations,
                evidence: view.evidence,
                paths: view.paths,
            });
        }
    }

    Ok(SearchResult {
        selector_version: EPISODE_SELECTOR_VERSION,
        stale,
        query: query.to_string(),
        limit,
        hits,
    })
}

/// Format a [`SearchHit`] for human terminal output while keeping temporal
/// edges strictly out of `citations:` (`ADR-DM-11`).
pub fn render_search_hit_human(hit: &SearchHit) -> String {
    let mut lines = vec![format!(
        "{}\t{:.4}\t{}\t{}\t{}",
        hit.episode_id, hit.bm25_score, hit.source_kind, hit.outcome, hit.title
    )];
    if !hit.citations.is_empty() {
        let rendered: Vec<String> = hit
            .citations
            .iter()
            .map(|c| format!("{}:{} ({})", c.kind, c.ref_id, c.resolution_status))
            .collect();
        lines.push(format!("  citations: {}", rendered.join(", ")));
    }
    let temporal: Vec<&EvidenceView> = hit.evidence.iter().filter(|e| e.is_temporal()).collect();
    if !temporal.is_empty() {
        let rendered: Vec<String> = temporal
            .iter()
            .map(|t| {
                format!(
                    "{}:{} [confidence: {}] ({})",
                    t.kind, t.ref_id, t.confidence, t.resolution_status
                )
            })
            .collect();
        lines.push(format!("  temporal-links: {}", rendered.join(", ")));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_escaping_doubles_quotes_and_neutralizes_fts_operators() {
        let escaped =
            normalize_and_escape_fts_query(r#"foo OR "bar:baz" NOT (qux*) ^near/3"#).unwrap();
        assert_eq!(
            escaped,
            r#""foo" "OR" """bar:baz""" "NOT" "(qux*)" "^near/3""#
        );
    }

    #[test]
    fn query_bounds_reject_empty_nul_oversize_and_too_many_terms() {
        assert!(matches!(
            normalize_and_escape_fts_query(""),
            Err(MemoryError::InvalidSearchQuery(_))
        ));
        assert!(matches!(
            normalize_and_escape_fts_query("   \t\n  "),
            Err(MemoryError::InvalidSearchQuery(_))
        ));
        assert!(matches!(
            normalize_and_escape_fts_query("abc\0def"),
            Err(MemoryError::InvalidSearchQuery(_))
        ));

        let too_long_total = "a ".repeat((MAX_FTS_QUERY_BYTES / 2) + 1);
        assert!(matches!(
            normalize_and_escape_fts_query(&too_long_total),
            Err(MemoryError::InvalidSearchQuery(_))
        ));

        let exact_term = "x".repeat(MAX_FTS_TERM_BYTES);
        assert!(normalize_and_escape_fts_query(&exact_term).is_ok());

        let too_long_term = "x".repeat(MAX_FTS_TERM_BYTES + 1);
        assert!(matches!(
            normalize_and_escape_fts_query(&too_long_term),
            Err(MemoryError::InvalidSearchQuery(_))
        ));

        let exact_terms = (0..MAX_FTS_TERMS)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(normalize_and_escape_fts_query(&exact_terms).is_ok());

        let too_many_terms = (0..=MAX_FTS_TERMS)
            .map(|i| format!("t{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(matches!(
            normalize_and_escape_fts_query(&too_many_terms),
            Err(MemoryError::InvalidSearchQuery(_))
        ));
    }

    #[test]
    fn frozen_bm25_weights_are_constant() {
        assert_eq!(FROZEN_BM25_WEIGHTS, (8.0, 4.0, 2.0));
        assert!(SEARCH_FTS_SQL.contains("bm25(`memory_episode_fts`, 8.0, 4.0, 2.0)"));
        assert!(SEARCH_FTS_SQL.contains("ORDER BY score ASC, e.ended_at DESC, e.episode_id ASC"));
    }

    #[test]
    fn partition_rowid_batches_bounds_payload_and_isolates_oversized_rows() {
        assert!(partition_rowid_batches(&[], 1024).is_empty());

        // Small documents coalesce into one batch.
        assert_eq!(
            partition_rowid_batches(&[(1, 100), (2, 200), (3, 300)], 1024),
            vec![vec![1, 2, 3]]
        );

        // Oversized documents are isolated in 1-element batches while smaller
        // neighbors stay grouped within the byte budget.
        assert_eq!(
            partition_rowid_batches(
                &[
                    (1, 300),
                    (2, 300),
                    (3, 5000),
                    (4, 400),
                    (5, 400),
                    (6, 400),
                    (7, 8000),
                ],
                1000
            ),
            vec![vec![1, 2], vec![3], vec![4, 5], vec![6], vec![7]]
        );

        // Exact boundary fit flushes cleanly without overflowing.
        assert_eq!(
            partition_rowid_batches(&[(1, 500), (2, 500), (3, 1)], 1000),
            vec![vec![1, 2], vec![3]]
        );
    }

    #[test]
    fn fts_capability_error_classifier_only_matches_missing_fts5_module() {
        assert!(is_sqlite_fts5_capability_missing(&sea_orm::DbErr::Exec(
            sea_orm::RuntimeErr::Internal(
                "error returned from database: no such module: fts5".into()
            )
        )));
        assert!(is_sqlite_fts5_capability_missing(&sea_orm::DbErr::Exec(
            sea_orm::RuntimeErr::Internal("no such tokenizer: unicode61".into())
        )));

        for real_error in [
            "database disk image is malformed",
            "disk I/O error",
            "database is locked",
            "attempt to write a readonly database",
            "no such table: main.memory_episode_fts_data",
            "injected fts rebuild failure",
        ] {
            assert!(
                !is_sqlite_fts5_capability_missing(&sea_orm::DbErr::Exec(
                    sea_orm::RuntimeErr::Internal(real_error.into())
                )),
                "real DB error `{real_error}` must not be misclassified as FTS unavailable"
            );
        }
    }

    async fn setup_unit_memory_db() -> DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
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

    fn make_unit_episode(
        repo_id: &str,
        source_kind: super::super::episode::SourceKind,
        key: &str,
        title: &str,
        body: &str,
    ) -> super::super::episode::Episode {
        let mut ep = super::super::episode::Episode {
            episode_id: super::super::episode::Episode::compute_episode_id(
                repo_id,
                source_kind,
                key,
            ),
            repo_id: repo_id.to_string(),
            source_kind,
            source_key: key.to_string(),
            outcome: super::super::episode::Outcome::Succeeded,
            actor: None,
            started_at: 100,
            ended_at: 200,
            anchor_commit: None,
            change_id: None,
            title: title.to_string(),
            body: body.to_string(),
            content_digest: String::new(),
            producer: std::borrow::Cow::Borrowed("derived-v1"),
            rules_version: 1,
            evidence: Vec::new(),
            paths: Vec::new(),
        };
        ep.content_digest = super::super::episode::content_digest(&ep);
        ep
    }

    #[tokio::test]
    async fn scoped_fts_delete_paginates_and_splits_by_byte_budget() {
        let db = setup_unit_memory_db().await;
        ensure_fts_table(&db).await.unwrap();

        let mut episodes = Vec::new();
        for idx in 0..25 {
            // Mix small bodies and two bodies larger than the 512-byte test batch budget.
            let body = if idx % 10 == 0 {
                format!("oversized_target_token {}", "x".repeat(1200))
            } else {
                format!("small_target_token item_{idx}")
            };
            episodes.push(make_unit_episode(
                "repo-a",
                super::super::episode::SourceKind::Commit,
                &format!("c-{idx:03}"),
                &format!("title_{idx}"),
                &body,
            ));
        }
        // Keep one agent_session in the same repo and one commit in another repo.
        episodes.push(make_unit_episode(
            "repo-a",
            super::super::episode::SourceKind::AgentSession,
            "sess-keep",
            "session_survivor_token",
            "must remain indexed",
        ));
        episodes.push(make_unit_episode(
            "repo-b",
            super::super::episode::SourceKind::Commit,
            "c-other-repo",
            "other_repo_survivor_token",
            "must also remain indexed",
        ));
        super::super::projection::project_episodes(&db, &episodes)
            .await
            .unwrap();

        let txn = db.begin().await.unwrap();
        let stats =
            fts_delete_search_docs_for_scope_with_budget(&txn, "repo-a", Some("commit"), 7, 512)
                .await
                .unwrap();
        txn.commit().await.unwrap();

        assert_eq!(stats.docs_deleted, 25);
        assert!(
            stats.pages_scanned >= 4,
            "25 rows at page_size=7 must scan at least 4 keyset pages, got {stats:?}"
        );
        assert!(
            stats.fetch_batches > stats.pages_scanned,
            "oversized rows must trigger extra byte-bounded sub-batches, got {stats:?}"
        );

        assert_eq!(
            check_fts_integrity(&db).await.unwrap(),
            FtsIntegrityStatus::Ok
        );
        assert!(
            search_episodes_fts(&db, "repo-a", "small_target_token", 10, false)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
        assert!(
            search_episodes_fts(&db, "repo-a", "oversized_target_token", 10, false)
                .await
                .unwrap()
                .hits
                .is_empty()
        );
        assert_eq!(
            search_episodes_fts(&db, "repo-a", "session_survivor_token", 10, false)
                .await
                .unwrap()
                .hits
                .len(),
            1
        );
        assert_eq!(
            search_episodes_fts(&db, "repo-b", "other_repo_survivor_token", 10, false)
                .await
                .unwrap()
                .hits
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn fts_sync_after_rebuild_propagates_real_db_errors() {
        let db = setup_unit_memory_db().await;
        ensure_fts_table(&db).await.unwrap();
        let txn = db.begin().await.unwrap();
        let err = FAIL_REBUILD
            .scope((), fts_sync_after_rebuild_in_txn(&txn))
            .await
            .unwrap_err();
        assert!(
            matches!(err, MemoryError::Database(_))
                && err.to_string().contains("injected_fts_rebuild_failure")
        );
        txn.rollback().await.unwrap();

        // 2. Dropped shadow table (corrupt FTS5 table) must also propagate.
        let corrupt_db = setup_unit_memory_db().await;
        ensure_fts_table(&corrupt_db).await.unwrap();
        corrupt_db
            .execute_unprepared("DROP TABLE memory_episode_fts_data")
            .await
            .unwrap();
        let txn = corrupt_db.begin().await.unwrap();
        let err = fts_sync_after_rebuild_in_txn(&txn)
            .await
            .expect_err("corrupt FTS5 shadow table must propagate error");
        assert!(
            matches!(err, MemoryError::Database(_)),
            "expected MemoryError::Database, got {err}"
        );
        txn.rollback().await.unwrap();

        // 3. Non-Repository DB without memory_episode_search_doc stays a clean no-op.
        let bare_db = sea_orm::Database::connect("sqlite::memory:").await.unwrap();
        let txn = bare_db.begin().await.unwrap();
        fts_sync_after_rebuild_in_txn(&txn).await.unwrap();
        assert!(!fts_table_exists(&txn).await.unwrap());
        txn.commit().await.unwrap();
    }
}
