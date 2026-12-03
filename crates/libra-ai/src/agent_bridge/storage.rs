//! Bridge durable storage (plan-20260818 LB-02 / ADR-LB-02 / ADR-LB-03).
//!
//! Row types and service operations over the `agent_bridge_*` tables created
//! by migration `2026081801`. This is the server-side durable projection
//! (GC-LB-09): a bridge ack only means these rows are committed, never that
//! the Harness raw transcript has been taken over by Libra.
//!
//! All idempotency and fail-closed semantics live here so LB-03 (ingress) can
//! build on a correct store: `(bridge_session_id, event_seq)` and
//! `operation_id` retries are no-ops when the digest matches and hard
//! conflicts when it does not; scope is always supplied by the caller from
//! the trusted handshake/context, never self-reported.

use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement, Value};
use sha2::{Digest, Sha256};

use super::ingress::BridgeSource;
use crate::storage::{
    AgentBridgeCheckpointRecord, AgentBridgeOperationRecord, AgentBridgeSessionRecord,
    AgentBridgeStore, BridgeEventAppendInput, BridgeEventStatus, BridgeLinkSourceType,
    BridgeLinkWrite, BridgeOperationStatus, BridgeSessionOpenInput, BridgeSessionState,
    StorageResult,
};

/// 256 KiB — the v1 per-event payload cap (mirrors `MAX_EVENT_BYTES`).
pub const MAX_EVENT_PAYLOAD_BYTES: usize = 256 * 1024;

/// SHA-256 hex digest of a payload (lowercase, 64 chars).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex(hasher.finalize().as_slice())
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

// ---------------------------------------------------------------------------
// Row types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct BridgeSessionRow {
    pub bridge_session_id: String,
    pub repository_id: String,
    pub worktree_id: Option<String>,
    pub workspace_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub agent_id: Option<String>,
    pub session_state: String,
    pub last_event_seq: i64,
    pub last_acked_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventStatus {
    /// Newly persisted.
    Accepted,
    /// A replay whose digest matches the existing row — no-op success.
    Duplicate,
    /// A replay at a used sequence whose digest differs — fail-closed.
    DigestConflict,
    /// Rejected for a validation reason (oversize, bad schema).
    Rejected,
}

#[derive(Debug, Clone)]
pub struct AppendOutcome {
    pub per_event: Vec<EventStatus>,
    pub last_acked_seq: i64,
}

// ---------------------------------------------------------------------------
// Session lifecycle
// ---------------------------------------------------------------------------

/// Create (or return the existing) bridge session. Idempotent by
/// `bridge_session_id`; a conflicting scope never overwrites an existing row
/// (GC-LB-06). Returns the row plus a bool indicating it was newly created.
// The explicit scope/context parameters (repository/worktree/workspace/
// parent/agent/now) are intentional: the bridge never trusts a self-reported
// scope, so each is passed in from the verified handshake/context rather than
// bundled into a caller-controlled struct.
#[allow(clippy::too_many_arguments)]
pub async fn open_session<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
    repository_id: &str,
    worktree_id: Option<&str>,
    workspace_id: Option<&str>,
    parent_session_id: Option<&str>,
    agent_id: Option<&str>,
    now_ms: i64,
) -> Result<(BridgeSessionRow, bool), DbErr> {
    open_session_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        bridge_session_id,
        repository_id,
        worktree_id,
        workspace_id,
        parent_session_id,
        agent_id,
        now_ms,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn open_session_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
    repository_id: &str,
    worktree_id: Option<&str>,
    workspace_id: Option<&str>,
    parent_session_id: Option<&str>,
    agent_id: Option<&str>,
    now_ms: i64,
) -> Result<(BridgeSessionRow, bool), DbErr> {
    let existing = get_session_for_source(conn, source, bridge_session_id).await?;
    if let Some(row) = existing {
        // Idempotent open: return the existing row. A scope mismatch is the
        // caller's job to detect before calling (LB-03 checks it fail-closed).
        return Ok((row, false));
    }

    let tables = source.tables();
    let sql = format!(
        "INSERT INTO {} \
         (bridge_session_id, source, repository_id, worktree_id, workspace_id, \
          parent_session_id, agent_id, session_state, schema_version, \
          last_event_seq, last_acked_seq, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'open', 1, 0, 0, ?, ?) \
         ON CONFLICT(bridge_session_id) DO NOTHING",
        tables.session
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [
            bridge_session_id.into(),
            source.as_str().into(),
            repository_id.into(),
            worktree_id.map(Value::from).unwrap_or(Value::String(None)),
            workspace_id.map(Value::from).unwrap_or(Value::String(None)),
            parent_session_id
                .map(Value::from)
                .unwrap_or(Value::String(None)),
            agent_id.map(Value::from).unwrap_or(Value::String(None)),
            now_ms.into(),
            now_ms.into(),
        ],
    );
    let affected = conn.execute_raw(stmt).await?;
    let created = affected.rows_affected() > 0;

    let row = get_session_for_source(conn, source, bridge_session_id)
        .await?
        .ok_or_else(|| {
            DbErr::Custom(
                "bridge session insert was not durable: read-after-write returned no row".into(),
            )
        })?;
    Ok((row, created))
}

pub async fn get_session<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
) -> Result<Option<BridgeSessionRow>, DbErr> {
    get_session_for_source(conn, BridgeSource::DeepseekHarness, bridge_session_id).await
}

pub async fn get_session_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
) -> Result<Option<BridgeSessionRow>, DbErr> {
    let sql = format!(
        "SELECT bridge_session_id, repository_id, worktree_id, workspace_id, \
                parent_session_id, agent_id, session_state, last_event_seq, last_acked_seq \
         FROM {} WHERE bridge_session_id = ?",
        source.tables().session
    );
    let stmt =
        Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [bridge_session_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows.into_iter().next().map(|row| BridgeSessionRow {
        bridge_session_id: row
            .try_get::<String>("", "bridge_session_id")
            .unwrap_or_default(),
        repository_id: row
            .try_get::<String>("", "repository_id")
            .unwrap_or_default(),
        worktree_id: row
            .try_get::<Option<String>>("", "worktree_id")
            .ok()
            .flatten(),
        workspace_id: row
            .try_get::<Option<String>>("", "workspace_id")
            .ok()
            .flatten(),
        parent_session_id: row
            .try_get::<Option<String>>("", "parent_session_id")
            .ok()
            .flatten(),
        agent_id: row.try_get::<Option<String>>("", "agent_id").ok().flatten(),
        session_state: row
            .try_get::<String>("", "session_state")
            .unwrap_or_default(),
        last_event_seq: row.try_get::<i64>("", "last_event_seq").unwrap_or(0),
        last_acked_seq: row.try_get::<i64>("", "last_acked_seq").unwrap_or(0),
    }))
}

/// Transition a session to a terminal/visible state (`flushing`/`closed`).
/// `flushing` is entered before a bounded drain; `closed` is final.
pub async fn set_session_state<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
    state: &str,
    now_ms: i64,
) -> Result<(), DbErr> {
    set_session_state_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        bridge_session_id,
        state,
        now_ms,
    )
    .await
}

pub async fn set_session_state_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
    state: &str,
    now_ms: i64,
) -> Result<(), DbErr> {
    let sql = format!(
        "UPDATE {} SET session_state = ?, updated_at = ? WHERE bridge_session_id = ?",
        source.tables().session
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [state.into(), now_ms.into(), bridge_session_id.into()],
    );
    conn.execute_raw(stmt).await?;
    Ok(())
}

/// Advance the highest acked sequence. Only monotonic (never rewinds).
pub async fn mark_acked<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
    seq: i64,
    now_ms: i64,
) -> Result<(), DbErr> {
    mark_acked_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        bridge_session_id,
        seq,
        now_ms,
    )
    .await
}

pub async fn mark_acked_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
    seq: i64,
    now_ms: i64,
) -> Result<(), DbErr> {
    let sql = format!(
        "UPDATE {} \
         SET last_acked_seq = MAX(last_acked_seq, ?), updated_at = ? \
         WHERE bridge_session_id = ?",
        source.tables().session
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [seq.into(), now_ms.into(), bridge_session_id.into()],
    );
    conn.execute_raw(stmt).await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Event append (the idempotent/conflict core, consumed by LB-03)
// ---------------------------------------------------------------------------

/// Append a batch of events idempotently. For each event:
/// - an unused `(bridge_session_id, event_seq)` is inserted -> `Accepted`;
/// - an existing sequence with the SAME digest is a no-op -> `Duplicate`;
/// - an existing sequence with a DIFFERENT digest -> `DigestConflict`
///   (fail-closed; the batch is not partially claimed as success).
///
/// Returns per-event status plus the session's highest acked sequence so far.
pub async fn append_events<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
    events: &[AppendEvent],
    now_ms: i64,
) -> Result<AppendOutcome, DbErr> {
    append_events_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        bridge_session_id,
        events,
        now_ms,
    )
    .await
}

pub async fn append_events_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
    events: &[AppendEvent],
    now_ms: i64,
) -> Result<AppendOutcome, DbErr> {
    let tables = source.tables();
    let event_table = tables.event.ok_or_else(|| {
        DbErr::Custom(format!(
            "bridge source '{}' does not have an event table",
            source.as_str()
        ))
    })?;
    let insert_sql = format!(
        "INSERT INTO {event_table} \
         (bridge_session_id, event_seq, event_type, payload_sha256, payload, operation_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT(bridge_session_id, event_seq) DO NOTHING"
    );
    let mut statuses = Vec::with_capacity(events.len());
    for ev in events {
        // Validate bounded payload before any write (GC-LB-11 / ADR-LB-03).
        if ev.payload.len() > MAX_EVENT_PAYLOAD_BYTES {
            statuses.push(EventStatus::Rejected);
            continue;
        }
        let digest = sha256_hex(ev.payload.as_bytes());

        // Try insert; on unique-conflict the DO NOTHING leaves the row intact
        // and reports 0 affected rows.
        let insert = Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            &insert_sql,
            [
                bridge_session_id.into(),
                ev.event_seq.into(),
                ev.event_type.clone().into(),
                digest.clone().into(),
                ev.payload.clone().into(),
                ev.operation_id
                    .clone()
                    .map(Value::from)
                    .unwrap_or(Value::String(None)),
                now_ms.into(),
            ],
        );
        let affected = conn.execute_raw(insert).await?;

        if affected.rows_affected() > 0 {
            statuses.push(EventStatus::Accepted);
            continue;
        }

        // Existing row: compare digest to distinguish replay from conflict.
        let existing =
            get_event_digest_for_table(conn, event_table, bridge_session_id, ev.event_seq).await?;
        match existing {
            Some(existing_digest) if existing_digest == digest => {
                statuses.push(EventStatus::Duplicate);
            }
            Some(_) => statuses.push(EventStatus::DigestConflict),
            None => {
                // Row disappeared between the conflict and the read (should
                // not happen inside one connection's transaction).
                statuses.push(EventStatus::Rejected);
            }
        }
    }

    // Track the highest event sequence present in the batch (accepted or an
    // idempotent replay) so `last_event_seq` reflects reality; it is
    // independent of the contiguous ack cursor (`last_acked_seq`).
    let max_present = events
        .iter()
        .zip(statuses.iter())
        .filter(|(_, s)| matches!(s, EventStatus::Accepted | EventStatus::Duplicate))
        .map(|(e, _)| e.event_seq)
        .max();
    if let Some(seq) = max_present {
        let update_sql = format!(
            "UPDATE {} \
             SET last_event_seq = MAX(last_event_seq, ?), updated_at = ? \
             WHERE bridge_session_id = ?",
            tables.session
        );
        let stmt = Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            &update_sql,
            [seq.into(), now_ms.into(), bridge_session_id.into()],
        );
        conn.execute_raw(stmt).await?;
    }

    let last_acked = get_session_for_source(conn, source, bridge_session_id)
        .await?
        .map(|s| s.last_acked_seq)
        .unwrap_or(0);

    Ok(AppendOutcome {
        per_event: statuses,
        last_acked_seq: last_acked,
    })
}

#[derive(Debug, Clone)]
pub struct AppendEvent {
    pub event_seq: i64,
    pub event_type: String,
    pub payload: String,
    pub operation_id: Option<String>,
}

async fn get_event_digest_for_table<C: ConnectionTrait>(
    conn: &C,
    event_table: &str,
    bridge_session_id: &str,
    event_seq: i64,
) -> Result<Option<String>, DbErr> {
    let sql = format!(
        "SELECT payload_sha256 FROM {event_table} WHERE bridge_session_id = ? AND event_seq = ?"
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [bridge_session_id.into(), event_seq.into()],
    );
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|r| r.try_get::<String>("", "payload_sha256").ok()))
}

/// Query the highest accepted sequence for a session (the durable cursor a
/// peer resumes from).
pub async fn last_accepted_seq<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
) -> Result<i64, DbErr> {
    last_accepted_seq_for_source(conn, BridgeSource::DeepseekHarness, bridge_session_id).await
}

pub async fn last_accepted_seq_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
) -> Result<i64, DbErr> {
    let event_table = source.tables().event.ok_or_else(|| {
        DbErr::Custom(format!(
            "bridge source '{}' does not have an event table",
            source.as_str()
        ))
    })?;
    let sql = format!(
        "SELECT COALESCE(MAX(event_seq), 0) AS last_seq FROM {event_table} WHERE bridge_session_id = ?"
    );
    let stmt =
        Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [bridge_session_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|r| r.try_get::<i64>("", "last_seq").ok())
        .unwrap_or(0))
}

/// Compute the highest contiguous accepted sequence (the durable ack cursor):
/// the largest `n` such that every sequence `1..=n` has an event row. A gap in
/// the middle stops the cursor so a peer never believes a later event is acked
/// when an earlier one is missing.
pub async fn contiguous_acked_seq<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
) -> Result<i64, DbErr> {
    contiguous_acked_seq_for_source(conn, BridgeSource::DeepseekHarness, bridge_session_id).await
}

pub async fn contiguous_acked_seq_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
) -> Result<i64, DbErr> {
    let event_table = source.tables().event.ok_or_else(|| {
        DbErr::Custom(format!(
            "bridge source '{}' does not have an event table",
            source.as_str()
        ))
    })?;
    let sql = format!(
        "SELECT event_seq FROM {event_table} WHERE bridge_session_id = ? ORDER BY event_seq ASC"
    );
    let stmt =
        Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [bridge_session_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    let mut expect = 1i64;
    for row in rows {
        let seq: i64 = row.try_get("", "event_seq").unwrap_or(0);
        if seq == expect {
            expect += 1;
        } else if seq > expect {
            // Gap: stop at the last contiguous value.
            break;
        }
        // seq < expect is a duplicate — already counted; continue.
    }
    Ok(expect - 1)
}

// ---------------------------------------------------------------------------
// Operation registry (idempotent by operation_id + digest conflict)
// ---------------------------------------------------------------------------

/// The current durable result of an operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationResult {
    /// The method the operation was first recorded with.
    pub method: String,
    /// Current operation row status.
    pub status: String,
    /// Result payload or raw replay identity.
    pub result_digest: Option<String>,
    /// Whether the result is an immutable terminal outcome.
    pub terminal_outcome: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingOperation {
    /// The method the first request used.
    pub method: String,
    /// The digest of the first request's parameters.
    pub params_digest: String,
    /// The session the first request came from.
    pub bridge_session_id: String,
    /// The repository the first request was bound to.
    pub repository_id: String,
}

/// Record a bridge operation. Returns `Ok((true, None))` on insert, or
/// `Ok((false, Some(existing)))` when the same `operation_id` was already
/// recorded (the caller compares the method, scope and digest to decide
/// replay vs conflict).
// Explicit scope parameters as in `open_session` (GC-LB-06).
#[allow(clippy::too_many_arguments)]
pub async fn upsert_operation<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
    bridge_session_id: &str,
    method: &str,
    params_digest: &str,
    repository_id: &str,
    workspace_id: Option<&str>,
    now_ms: i64,
) -> Result<(bool, Option<ExistingOperation>), DbErr> {
    upsert_operation_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        operation_id,
        bridge_session_id,
        method,
        params_digest,
        repository_id,
        workspace_id,
        now_ms,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn upsert_operation_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
    bridge_session_id: &str,
    method: &str,
    params_digest: &str,
    repository_id: &str,
    workspace_id: Option<&str>,
    now_ms: i64,
) -> Result<(bool, Option<ExistingOperation>), DbErr> {
    let table = source.tables().operation;
    let insert_sql = format!(
        "INSERT INTO {table} \
         (operation_id, bridge_session_id, method, params_digest, repository_id, workspace_id, \
          status, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'pending', ?) \
         ON CONFLICT(operation_id) DO NOTHING"
    );
    let insert = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &insert_sql,
        [
            operation_id.into(),
            bridge_session_id.into(),
            method.into(),
            params_digest.into(),
            repository_id.into(),
            workspace_id.map(Value::from).unwrap_or(Value::String(None)),
            now_ms.into(),
        ],
    );
    let affected = conn.execute_raw(insert).await?;
    if affected.rows_affected() > 0 {
        return Ok((true, None));
    }
    let select_sql = format!(
        "SELECT method, params_digest, bridge_session_id, repository_id \
         FROM {table} WHERE operation_id = ?"
    );
    let stmt =
        Statement::from_sql_and_values(DatabaseBackend::Sqlite, &select_sql, [operation_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    let existing = rows.into_iter().next().and_then(|row| {
        Some(ExistingOperation {
            method: row.try_get::<String>("", "method").ok()?,
            params_digest: row.try_get::<String>("", "params_digest").ok()?,
            bridge_session_id: row.try_get::<String>("", "bridge_session_id").ok()?,
            repository_id: row.try_get::<String>("", "repository_id").ok()?,
        })
    });
    Ok((false, existing))
}

/// Mark an operation that never started, without touching a row that already
/// carries an intent or a result.
///
/// The statement is conditional, so a refusal recorded by one request cannot
/// erase the intent or the success another request recorded meanwhile.
pub async fn finish_operation_if_not_started<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    finish_operation_if_not_started_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        operation_id,
        status,
        result_digest,
        now_ms,
    )
    .await
}

pub async fn finish_operation_if_not_started_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let sql = format!(
        "UPDATE {} SET status = ?, result_digest = ?, completed_at = ? \
         WHERE operation_id = ? AND status = 'pending' AND result_digest IS NULL",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [
            status.into(),
            result_digest
                .map(Value::from)
                .unwrap_or(Value::String(None)),
            now_ms.into(),
            operation_id.into(),
        ],
    );
    let result = conn.execute_raw(stmt).await?;
    Ok(result.rows_affected() > 0)
}

/// Mark an operation applied unless a terminal outcome was already recorded.
///
/// Terminal records are typed JSON outcomes produced only by the listed
/// non-idempotent VCS methods. `checkpoint.create` stores a caller-provided raw
/// checkpoint ID, so it is deliberately excluded from marker recognition.
pub async fn finish_operation_unless_terminal<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    finish_operation_unless_terminal_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        operation_id,
        status,
        result_digest,
        now_ms,
    )
    .await
}

pub async fn finish_operation_unless_terminal_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let sql = format!(
        "UPDATE {} SET status = ?, result_digest = ?, completed_at = ? \
         WHERE operation_id = ? AND NOT (
             method IN ('commit.create', 'checkpoint.restore', 'review.run', \
                        'vcs.stage', 'vcs.unstage', 'vcs.commit') \
             AND CASE WHEN json_valid(result_digest) THEN \
                 json_type(result_digest, '$.vcsWriteOutcome') IS NOT NULL \
                 ELSE 0 END)",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [
            status.into(),
            result_digest
                .map(Value::from)
                .unwrap_or(Value::String(None)),
            now_ms.into(),
            operation_id.into(),
        ],
    );
    let result = conn.execute_raw(stmt).await?;
    Ok(result.rows_affected() > 0)
}

/// Mark an operation failed without erasing a result that was already published.
///
/// Two states are final and are never downgraded: an applied operation (a
/// later failure in optional bookkeeping, such as an association link, must
/// not hide the published result) and a recorded terminal outcome (the
/// operation already has its final answer).
pub async fn fail_operation_keep_result<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    fail_operation_keep_result_for_source(conn, BridgeSource::DeepseekHarness, operation_id, now_ms)
        .await
}

pub async fn fail_operation_keep_result_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let sql = format!(
        "UPDATE {} SET status = 'failed', completed_at = ? \
         WHERE operation_id = ? AND status <> 'applied' AND NOT (
             method IN ('commit.create', 'checkpoint.restore', 'review.run', \
                        'vcs.stage', 'vcs.unstage', 'vcs.commit') \
             AND CASE WHEN json_valid(result_digest) THEN \
                 json_type(result_digest, '$.vcsWriteOutcome') IS NOT NULL \
                 ELSE 0 END)",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [now_ms.into(), operation_id.into()],
    );
    let result = conn.execute_raw(stmt).await?;
    Ok(result.rows_affected() > 0)
}

/// Record an immutable terminal outcome, but only if the operation has not
/// already reached one.
pub async fn finish_operation_terminal<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
    result_digest: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    finish_operation_terminal_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        operation_id,
        result_digest,
        now_ms,
    )
    .await
}

pub async fn finish_operation_terminal_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
    result_digest: &str,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let sql = format!(
        "UPDATE {} \
         SET status = 'failed', result_digest = ?, completed_at = ? \
         WHERE operation_id = ? AND NOT (
             method IN ('commit.create', 'checkpoint.restore', 'review.run', \
                        'vcs.stage', 'vcs.unstage', 'vcs.commit') \
             AND CASE WHEN json_valid(result_digest) THEN \
                 json_type(result_digest, '$.vcsWriteOutcome') IS NOT NULL \
                 ELSE 0 END)",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [result_digest.into(), now_ms.into(), operation_id.into()],
    );
    let result = conn.execute_raw(stmt).await?;
    Ok(result.rows_affected() > 0)
}

pub async fn get_operation_status<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
) -> Result<Option<String>, DbErr> {
    get_operation_status_for_source(conn, BridgeSource::DeepseekHarness, operation_id).await
}

pub async fn get_operation_status_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
) -> Result<Option<String>, DbErr> {
    let sql = format!(
        "SELECT status FROM {} WHERE operation_id = ?",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [operation_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|r| r.try_get::<String>("", "status").ok()))
}

/// Read when the operation row was first recorded, in Unix milliseconds.
pub async fn get_operation_created_at<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
) -> Result<Option<i64>, DbErr> {
    get_operation_created_at_for_source(conn, BridgeSource::DeepseekHarness, operation_id).await
}

pub async fn get_operation_created_at_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
) -> Result<Option<i64>, DbErr> {
    let sql = format!(
        "SELECT created_at FROM {} WHERE operation_id = ?",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [operation_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows
        .into_iter()
        .next()
        .and_then(|row| row.try_get::<i64>("", "created_at").ok()))
}

fn has_terminal_outcome(method: &str, status: &str, result_digest: Option<&str>) -> bool {
    if status != "failed"
        || !matches!(
            method,
            "commit.create"
                | "checkpoint.restore"
                | "review.run"
                | "vcs.stage"
                | "vcs.unstage"
                | "vcs.commit"
        )
    {
        return false;
    }
    result_digest
        .and_then(|digest| serde_json::from_str::<serde_json::Value>(digest).ok())
        .and_then(|value| value.get("vcsWriteOutcome").cloned())
        .is_some()
}

/// Read an operation's status and replay payload. The terminal flag is
/// derived from the typed result AND method, because `result_digest` also stores
/// raw caller-controlled checkpoint IDs.
pub async fn get_operation_result<C: ConnectionTrait>(
    conn: &C,
    operation_id: &str,
) -> Result<Option<OperationResult>, DbErr> {
    get_operation_result_for_source(conn, BridgeSource::DeepseekHarness, operation_id).await
}

pub async fn get_operation_result_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    operation_id: &str,
) -> Result<Option<OperationResult>, DbErr> {
    let sql = format!(
        "SELECT status, result_digest, method FROM {} WHERE operation_id = ?",
        source.tables().operation
    );
    let stmt = Statement::from_sql_and_values(DatabaseBackend::Sqlite, &sql, [operation_id.into()]);
    let rows = conn.query_all_raw(stmt).await?;
    Ok(rows.into_iter().next().map(|row| {
        let status = row.try_get::<String>("", "status").unwrap_or_default();
        let result_digest = row
            .try_get::<Option<String>>("", "result_digest")
            .ok()
            .flatten();
        let method = row.try_get::<String>("", "method").unwrap_or_default();
        let terminal_outcome = has_terminal_outcome(&method, &status, result_digest.as_deref());
        OperationResult {
            method,
            status,
            result_digest,
            terminal_outcome,
        }
    }))
}

/// Outcome of an association-link insert, mirroring the event/operation
/// idempotency + conflict discipline (GC-LB-09): a retry that points the same
/// source at the same target is a success no-op; pointing it at a DIFFERENT
/// target is a conflict and must fail closed, never silently overwrite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkOutcome {
    /// The link was newly created.
    Inserted,
    /// The link already pointed at exactly this target — idempotent no-op.
    Existing,
    /// The source already points at a different target; the requested retarget
    /// was refused (no last-writer-wins).
    Conflict { stored_target_id: String },
}

/// How many targets one association source may point at.
///
/// The `agent_bridge_link` table stores edges keyed by
/// `(source_type, source_id, target_type, target_id)`, so the *cardinality* of
/// a relation is a service-level decision. Getting it wrong in either direction
/// is a real defect: too strict and legitimate provenance (a checkpoint's
/// several evidence ids) is refused as a conflict; too loose and a silent
/// retarget replaces the recorded truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkSingularity {
    /// At most one target for this source, whatever its type. Used by
    /// `evidence.append` / `provenance.append`, whose contract is that one
    /// evidence source names exactly one object.
    BySource,
    /// At most one target per relation kind: a mutation result has one
    /// operation, one workspace, one parent session — but the relation kinds
    /// coexist.
    ByRelation,
    /// Many targets are legitimate (a result's evidence ids).
    Multi,
}

/// Insert an association link idempotently, honouring the relation's
/// cardinality.
///
/// Re-inserting exactly the same edge is always an idempotent no-op. Pointing a
/// *singular* relation at a different target is reported as
/// `LinkOutcome::Conflict` and never silently overwrites (GC-LB-09).
///
/// # Arguments
///
/// * `singularity` - How many targets this relation may have.
///
/// # Returns
///
/// `Inserted` for a new edge, `Existing` for an exact replay, or `Conflict`
/// carrying the target already recorded for a singular relation.
// Explicit scope parameters as in `open_session` (GC-LB-06).
#[allow(clippy::too_many_arguments)]
pub async fn insert_link<C: ConnectionTrait>(
    conn: &C,
    bridge_session_id: &str,
    source_type: &str,
    source_id: &str,
    target_type: &str,
    target_id: &str,
    singularity: LinkSingularity,
    now_ms: i64,
) -> Result<LinkOutcome, DbErr> {
    insert_link_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        bridge_session_id,
        source_type,
        source_id,
        target_type,
        target_id,
        singularity,
        now_ms,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn insert_link_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    bridge_session_id: &str,
    source_type: &str,
    source_id: &str,
    target_type: &str,
    target_id: &str,
    singularity: LinkSingularity,
    now_ms: i64,
) -> Result<LinkOutcome, DbErr> {
    let table = source.tables().link;
    if singularity != LinkSingularity::Multi {
        // Singular relation: an already-recorded target decides the outcome
        // before anything is written.
        let (sql, values): (String, Vec<Value>) = match singularity {
            LinkSingularity::BySource => (
                format!("SELECT target_id FROM {table} WHERE source_type = ? AND source_id = ?"),
                vec![source_type.into(), source_id.into()],
            ),
            _ => (
                format!(
                    "SELECT target_id FROM {table} \
                     WHERE source_type = ? AND source_id = ? AND target_type = ?"
                ),
                vec![source_type.into(), source_id.into(), target_type.into()],
            ),
        };
        let rows = conn
            .query_all_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                &sql,
                values,
            ))
            .await?;
        if let Some(stored) = rows
            .into_iter()
            .next()
            .and_then(|r| r.try_get::<String>("", "target_id").ok())
        {
            return Ok(if stored == target_id {
                LinkOutcome::Existing
            } else {
                LinkOutcome::Conflict {
                    stored_target_id: stored,
                }
            });
        }
    }
    let insert_sql = format!(
        "INSERT INTO {table} \
         (bridge_session_id, source_type, source_id, target_type, target_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?) \
         ON CONFLICT(source_type, source_id, target_type, target_id) DO NOTHING"
    );
    let insert = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &insert_sql,
        [
            bridge_session_id.into(),
            source_type.into(),
            source_id.into(),
            target_type.into(),
            target_id.into(),
            now_ms.into(),
        ],
    );
    let affected = conn.execute_raw(insert).await?;
    Ok(if affected.rows_affected() > 0 {
        LinkOutcome::Inserted
    } else {
        LinkOutcome::Existing
    })
}

/// Register a bridge checkpoint, optionally linking it to an existing
/// `agent_checkpoint` catalog row. Returns `true` when newly created.
pub async fn insert_checkpoint<C: ConnectionTrait>(
    conn: &C,
    checkpoint_id: &str,
    bridge_session_id: &str,
    agent_checkpoint_id: Option<&str>,
    target_oid: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    insert_checkpoint_for_source(
        conn,
        BridgeSource::DeepseekHarness,
        checkpoint_id,
        bridge_session_id,
        agent_checkpoint_id,
        target_oid,
        now_ms,
    )
    .await
}

pub async fn insert_checkpoint_for_source<C: ConnectionTrait>(
    conn: &C,
    source: BridgeSource,
    checkpoint_id: &str,
    bridge_session_id: &str,
    agent_checkpoint_id: Option<&str>,
    target_oid: Option<&str>,
    now_ms: i64,
) -> Result<bool, DbErr> {
    let sql = format!(
        "INSERT INTO {} \
         (checkpoint_id, bridge_session_id, agent_checkpoint_id, target_oid, created_at) \
         VALUES (?, ?, ?, ?, ?) \
         ON CONFLICT(checkpoint_id) DO NOTHING",
        source.tables().checkpoint
    );
    let insert = Statement::from_sql_and_values(
        DatabaseBackend::Sqlite,
        &sql,
        [
            checkpoint_id.into(),
            bridge_session_id.into(),
            agent_checkpoint_id
                .map(Value::from)
                .unwrap_or(Value::String(None)),
            target_oid.map(Value::from).unwrap_or(Value::String(None)),
            now_ms.into(),
        ],
    );
    let affected = conn.execute_raw(insert).await?;
    Ok(affected.rows_affected() > 0)
}

// ---------------------------------------------------------------------------
// Backend-agnostic `AgentBridgeStore` helpers (`RB-25`, works on Redb & SQLite)
// ---------------------------------------------------------------------------

fn session_row_from_record(rec: AgentBridgeSessionRecord) -> BridgeSessionRow {
    BridgeSessionRow {
        bridge_session_id: rec.bridge_session_id,
        repository_id: rec.repository_id,
        worktree_id: rec.worktree_id,
        workspace_id: rec.workspace_id,
        parent_session_id: rec.parent_session_id,
        agent_id: rec.agent_id,
        session_state: rec.session_state.as_str().to_string(),
        last_event_seq: rec.last_event_seq,
        last_acked_seq: rec.last_acked_seq,
    }
}

fn event_status_from_store(status: BridgeEventStatus) -> EventStatus {
    match status {
        BridgeEventStatus::Accepted => EventStatus::Accepted,
        BridgeEventStatus::Duplicate => EventStatus::Duplicate,
        BridgeEventStatus::DigestConflict => EventStatus::DigestConflict,
        BridgeEventStatus::Rejected => EventStatus::Rejected,
    }
}

fn has_vcs_write_outcome_marker(method: &str, result_digest: Option<&str>) -> bool {
    if !matches!(
        method,
        "commit.create"
            | "checkpoint.restore"
            | "review.run"
            | "vcs.stage"
            | "vcs.unstage"
            | "vcs.commit"
    ) {
        return false;
    }
    result_digest
        .and_then(|digest| serde_json::from_str::<serde_json::Value>(digest).ok())
        .and_then(|value| value.get("vcsWriteOutcome").cloned())
        .is_some_and(|v| !v.is_null())
}

/// Create (or return the existing) bridge session via [`AgentBridgeStore`].
#[allow(clippy::too_many_arguments)]
pub async fn open_session_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
    repository_id: &str,
    worktree_id: Option<&str>,
    workspace_id: Option<&str>,
    parent_session_id: Option<&str>,
    agent_id: Option<&str>,
    now_ms: i64,
) -> StorageResult<(BridgeSessionRow, bool)> {
    let (rec, created) = store
        .open_bridge_session(&BridgeSessionOpenInput {
            bridge_session_id: bridge_session_id.to_string(),
            repository_id: repository_id.to_string(),
            worktree_id: worktree_id.map(str::to_string),
            workspace_id: workspace_id.map(str::to_string),
            parent_session_id: parent_session_id.map(str::to_string),
            agent_id: agent_id.map(str::to_string),
            now_ms,
        })
        .await?;
    Ok((session_row_from_record(rec), created))
}

/// Fetch one bridge session row via [`AgentBridgeStore`].
pub async fn get_session_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
) -> StorageResult<Option<BridgeSessionRow>> {
    if bridge_session_id.is_empty() || bridge_session_id.contains('\0') {
        return Ok(None);
    }
    Ok(store
        .get_bridge_session(bridge_session_id)
        .await?
        .map(session_row_from_record))
}

/// Transition a bridge session state (`open`/`flushing`/`closed`/`quarantined`)
/// via [`AgentBridgeStore`].
pub async fn set_session_state_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
    state: &str,
    now_ms: i64,
) -> StorageResult<()> {
    let parsed = BridgeSessionState::parse(state)?;
    store
        .set_bridge_session_state(bridge_session_id, parsed, now_ms)
        .await
}

/// Atomically append a batch of events and advance `last_event_seq` plus the
/// contiguous `last_acked_seq` cursor in a single write transaction via
/// [`AgentBridgeStore::append_and_ack_events`].
pub async fn append_and_ack_events_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
    events: &[AppendEvent],
    now_ms: i64,
) -> StorageResult<AppendOutcome> {
    let inputs: Vec<BridgeEventAppendInput> = events
        .iter()
        .map(|ev| BridgeEventAppendInput {
            event_seq: ev.event_seq,
            event_type: ev.event_type.clone(),
            payload: ev.payload.clone(),
            operation_id: ev.operation_id.clone(),
        })
        .collect();
    let outcome = store
        .append_and_ack_events(bridge_session_id, &inputs, now_ms)
        .await?;
    Ok(AppendOutcome {
        per_event: outcome
            .per_event
            .into_iter()
            .map(event_status_from_store)
            .collect(),
        last_acked_seq: outcome.last_acked_seq,
    })
}

/// Query the highest accepted sequence for a session via [`AgentBridgeStore`].
pub async fn last_accepted_seq_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
) -> StorageResult<i64> {
    if bridge_session_id.is_empty() || bridge_session_id.contains('\0') {
        return Ok(0);
    }
    let events = store.list_bridge_events(bridge_session_id).await?;
    Ok(events.iter().map(|e| e.event_seq).max().unwrap_or(0))
}

/// Compute the highest contiguous accepted sequence (`1..=n`) for a session
/// via [`AgentBridgeStore`].
pub async fn contiguous_acked_seq_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
) -> StorageResult<i64> {
    if bridge_session_id.is_empty() || bridge_session_id.contains('\0') {
        return Ok(0);
    }
    let events = store.list_bridge_events(bridge_session_id).await?;
    let mut expect = 1i64;
    for ev in events {
        if ev.event_seq == expect {
            expect += 1;
        } else if ev.event_seq > expect {
            break;
        }
    }
    Ok(expect - 1)
}

/// Record a bridge operation idempotently via [`AgentBridgeStore`].
#[allow(clippy::too_many_arguments)]
pub async fn upsert_operation_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
    bridge_session_id: &str,
    method: &str,
    params_digest: &str,
    repository_id: &str,
    workspace_id: Option<&str>,
    now_ms: i64,
) -> StorageResult<(bool, Option<ExistingOperation>)> {
    if let Some(existing) = store.get_bridge_operation(operation_id).await? {
        return Ok((
            false,
            Some(ExistingOperation {
                method: existing.method,
                params_digest: existing.params_digest,
                bridge_session_id: existing.bridge_session_id,
                repository_id: existing.repository_id,
            }),
        ));
    }
    store
        .put_bridge_operation(&AgentBridgeOperationRecord {
            operation_id: operation_id.to_string(),
            bridge_session_id: bridge_session_id.to_string(),
            method: method.to_string(),
            params_digest: params_digest.to_string(),
            repository_id: repository_id.to_string(),
            workspace_id: workspace_id.map(str::to_string),
            status: BridgeOperationStatus::Pending,
            result_digest: None,
            created_at: now_ms,
            completed_at: None,
        })
        .await?;
    Ok((true, None))
}

/// Mark an operation that never started (`status == pending && result_digest.is_none()`)
/// via [`AgentBridgeStore`].
pub async fn finish_operation_if_not_started_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> StorageResult<bool> {
    let Some(mut row) = store.get_bridge_operation(operation_id).await? else {
        return Ok(false);
    };
    if row.status != BridgeOperationStatus::Pending || row.result_digest.is_some() {
        return Ok(false);
    }
    row.status = BridgeOperationStatus::parse(status)?;
    row.result_digest = result_digest.map(str::to_string);
    row.completed_at = Some(now_ms);
    store.put_bridge_operation(&row).await?;
    Ok(true)
}

/// Mark an operation completed unless a terminal VCS write outcome was already
/// recorded via [`AgentBridgeStore`].
pub async fn finish_operation_unless_terminal_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
    status: &str,
    result_digest: Option<&str>,
    now_ms: i64,
) -> StorageResult<bool> {
    let Some(mut row) = store.get_bridge_operation(operation_id).await? else {
        return Ok(false);
    };
    if has_vcs_write_outcome_marker(&row.method, row.result_digest.as_deref()) {
        return Ok(false);
    }
    row.status = BridgeOperationStatus::parse(status)?;
    row.result_digest = result_digest.map(str::to_string);
    row.completed_at = Some(now_ms);
    store.put_bridge_operation(&row).await?;
    Ok(true)
}

/// Mark an operation failed without downgrading an applied or terminal outcome
/// via [`AgentBridgeStore`].
pub async fn fail_operation_keep_result_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
    now_ms: i64,
) -> StorageResult<bool> {
    let Some(mut row) = store.get_bridge_operation(operation_id).await? else {
        return Ok(false);
    };
    if row.status == BridgeOperationStatus::Applied
        || has_vcs_write_outcome_marker(&row.method, row.result_digest.as_deref())
    {
        return Ok(false);
    }
    row.status = BridgeOperationStatus::Failed;
    row.completed_at = Some(now_ms);
    store.put_bridge_operation(&row).await?;
    Ok(true)
}

/// Record an immutable terminal outcome unless the operation already has one
/// via [`AgentBridgeStore`].
pub async fn finish_operation_terminal_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
    result_digest: &str,
    now_ms: i64,
) -> StorageResult<bool> {
    let Some(mut row) = store.get_bridge_operation(operation_id).await? else {
        return Ok(false);
    };
    if has_vcs_write_outcome_marker(&row.method, row.result_digest.as_deref()) {
        return Ok(false);
    }
    row.status = BridgeOperationStatus::Failed;
    row.result_digest = Some(result_digest.to_string());
    row.completed_at = Some(now_ms);
    store.put_bridge_operation(&row).await?;
    Ok(true)
}

/// Read an operation's status string via [`AgentBridgeStore`].
pub async fn get_operation_status_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
) -> StorageResult<Option<String>> {
    if operation_id.is_empty() || operation_id.contains('\0') {
        return Ok(None);
    }
    Ok(store
        .get_bridge_operation(operation_id)
        .await?
        .map(|row| row.status.as_str().to_string()))
}

/// Read when the operation row was first recorded (Unix milliseconds) via
/// [`AgentBridgeStore`].
pub async fn get_operation_created_at_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
) -> StorageResult<Option<i64>> {
    if operation_id.is_empty() || operation_id.contains('\0') {
        return Ok(None);
    }
    Ok(store
        .get_bridge_operation(operation_id)
        .await?
        .map(|row| row.created_at))
}

/// Read an operation's durable status and replay payload via [`AgentBridgeStore`].
pub async fn get_operation_result_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    operation_id: &str,
) -> StorageResult<Option<OperationResult>> {
    if operation_id.is_empty() || operation_id.contains('\0') {
        return Ok(None);
    }
    Ok(store.get_bridge_operation(operation_id).await?.map(|row| {
        let status = row.status.as_str().to_string();
        let terminal_outcome =
            has_terminal_outcome(&row.method, &status, row.result_digest.as_deref());
        OperationResult {
            method: row.method,
            status,
            result_digest: row.result_digest,
            terminal_outcome,
        }
    }))
}

/// Insert an association link idempotently via [`AgentBridgeStore`], enforcing
/// singular-relation conflict detection (GC-LB-09).
#[allow(clippy::too_many_arguments)]
pub async fn insert_link_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    bridge_session_id: &str,
    source_type: &str,
    source_id: &str,
    target_type: &str,
    target_id: &str,
    singularity: LinkSingularity,
    now_ms: i64,
) -> StorageResult<LinkOutcome> {
    let parsed_source = BridgeLinkSourceType::parse(source_type)?;
    if singularity != LinkSingularity::Multi {
        let existing = store.list_bridge_links(bridge_session_id).await?;
        let found = existing.into_iter().find(|link| match singularity {
            LinkSingularity::BySource => {
                link.source_type == parsed_source && link.source_id == source_id
            }
            LinkSingularity::ByRelation => {
                link.source_type == parsed_source
                    && link.source_id == source_id
                    && link.target_type == target_type
            }
            LinkSingularity::Multi => false,
        });
        if let Some(link) = found {
            return Ok(if link.target_id == target_id {
                LinkOutcome::Existing
            } else {
                LinkOutcome::Conflict {
                    stored_target_id: link.target_id,
                }
            });
        }
    }
    let (_rec, inserted) = store
        .insert_bridge_link(&BridgeLinkWrite {
            bridge_session_id: bridge_session_id.to_string(),
            source_type: parsed_source,
            source_id: source_id.to_string(),
            target_type: target_type.to_string(),
            target_id: target_id.to_string(),
            created_at: now_ms,
        })
        .await?;
    Ok(if inserted {
        LinkOutcome::Inserted
    } else {
        LinkOutcome::Existing
    })
}

/// Register a bridge checkpoint idempotently via [`AgentBridgeStore`].
/// Returns `true` when newly created.
pub async fn insert_checkpoint_with_store<S: AgentBridgeStore + ?Sized>(
    store: &S,
    checkpoint_id: &str,
    bridge_session_id: &str,
    agent_checkpoint_id: Option<&str>,
    target_oid: Option<&str>,
    now_ms: i64,
) -> StorageResult<bool> {
    if store.get_bridge_checkpoint(checkpoint_id).await?.is_some() {
        return Ok(false);
    }
    store
        .put_bridge_checkpoint(&AgentBridgeCheckpointRecord {
            checkpoint_id: checkpoint_id.to_string(),
            bridge_session_id: bridge_session_id.to_string(),
            agent_checkpoint_id: agent_checkpoint_id.map(str::to_string),
            target_oid: target_oid.map(str::to_string),
            created_at: now_ms,
        })
        .await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use sea_orm::Database;

    use super::*;

    /// A path that looks like the terminal marker is not a terminal outcome.
    #[tokio::test]
    async fn a_path_named_like_the_terminal_marker_is_not_one() {
        let conn = Database::connect("sqlite::memory:").await.expect("connect");
        crate::internal::db::migration::run_builtin_migrations(&conn)
            .await
            .expect("migrations");
        open_session(&conn, "s1", "repo-1", None, None, None, None, 1)
            .await
            .expect("open the session");
        conn.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO agent_bridge_operation \
             (operation_id, bridge_session_id, method, params_digest, repository_id, status, \
              result_digest, created_at) \
             VALUES ('op-path', 's1', 'vcs.stage', 'digest', 'repo-1', 'pending', ?, 1)",
            [r#"{"vcsWriteIntent":true,"paths":["vcsWriteOutcome"]}"#.into()],
        ))
        .await
        .expect("insert the operation");

        // The intent names a path that looks like the terminal marker; the
        // completion write must still be accepted.
        let applied = finish_operation_unless_terminal(
            &conn,
            "op-path",
            "applied",
            Some(r#"{"outcome":"applied"}"#),
            2,
        )
        .await
        .expect("apply the operation");
        assert!(
            applied,
            "a path named like the terminal marker must not block the completion write"
        );
    }

    /// A caller-provided checkpoint ID that looks like terminal JSON stays a
    /// raw identity and cannot block a later completion update.
    #[tokio::test]
    async fn a_json_shaped_checkpoint_id_is_not_a_terminal_outcome() {
        let conn = Database::connect("sqlite::memory:").await.expect("connect");
        crate::internal::db::migration::run_builtin_migrations(&conn)
            .await
            .expect("migrations");
        open_session(&conn, "s1", "repo-1", None, None, None, None, 1)
            .await
            .expect("open the session");
        let forged_id = r#"{"vcsWriteOutcome":"forged","outcome":"applied"}"#;
        conn.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO agent_bridge_operation \
             (operation_id, bridge_session_id, method, params_digest, repository_id, status, \
              result_digest, created_at) \
             VALUES ('op-json-id', 's1', 'checkpoint.create', 'digest', 'repo-1', 'pending', ?, 1)",
            [forged_id.into()],
        ))
        .await
        .expect("insert the raw identity");
        let applied =
            finish_operation_unless_terminal(&conn, "op-json-id", "applied", Some(forged_id), 2)
                .await
                .expect("complete the operation");
        assert!(applied, "raw checkpoint identity is not terminal");
        let outcome = get_operation_result(&conn, "op-json-id")
            .await
            .expect("read operation")
            .expect("operation exists");
        assert!(!outcome.terminal_outcome);
        assert_eq!(outcome.result_digest.as_deref(), Some(forged_id));
    }

    /// The operation-row transitions preserve a recorded terminal outcome.
    #[tokio::test]
    async fn a_terminal_outcome_survives_later_failure_writes() {
        let conn = Database::connect("sqlite::memory:").await.expect("connect");
        crate::internal::db::migration::run_builtin_migrations(&conn)
            .await
            .expect("migrations");
        open_session(&conn, "s1", "repo-1", None, None, None, None, 1)
            .await
            .expect("open the session");
        conn.execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO agent_bridge_operation \
             (operation_id, bridge_session_id, method, params_digest, repository_id, status, \
              created_at) \
             VALUES ('op-terminal', 's1', 'vcs.stage', 'digest', 'repo-1', 'pending', 1)",
            [],
        ))
        .await
        .expect("insert the operation");
        let terminal = r#"{"vcsWriteOutcome":"indeterminate","operationId":"op-terminal"}"#;
        assert!(
            finish_operation_terminal(&conn, "op-terminal", terminal, 1)
                .await
                .expect("record the terminal outcome"),
            "the first terminal write wins"
        );

        // A later failure write must not erase it.
        fail_operation_keep_result(&conn, "op-terminal", 2)
            .await
            .expect("fail the operation");
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT result_digest FROM agent_bridge_operation WHERE operation_id = ?",
                ["op-terminal".into()],
            ))
            .await
            .expect("read the operation")
            .expect("the operation row");
        let digest: Option<String> = row.try_get_by_index(0).expect("digest");
        assert_eq!(
            digest.as_deref(),
            Some(terminal),
            "a recorded terminal outcome must survive a later failure write"
        );

        // A later success write must not erase it either.
        finish_operation_unless_terminal(&conn, "op-terminal", "applied", Some("result"), 3)
            .await
            .expect("apply the operation");
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "SELECT result_digest FROM agent_bridge_operation WHERE operation_id = ?",
                ["op-terminal".into()],
            ))
            .await
            .expect("read the operation")
            .expect("the operation row");
        let digest: Option<String> = row.try_get_by_index(0).expect("digest");
        assert_eq!(
            digest.as_deref(),
            Some(terminal),
            "a recorded terminal outcome must survive a later success write"
        );
    }
}
