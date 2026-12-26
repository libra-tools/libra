//! On-demand read-only session detail loader for the Sessions surface.
//!
//! Fetches full metadata for the currently selected session off the GPUI main
//! thread: session record & lifecycle receipts, checkpoint catalog rows,
//! checkpoint `metadata.json` diagnostics/usage/redaction stats,
//! `events/lifecycle.jsonl` hook records, and bounded redacted transcript
//! turns/tool calls/touched files.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
};

#[cfg(feature = "storage-sqlite")]
use sea_orm::ConnectionTrait;

use super::sessions::{folder_label, redact};
#[cfg(feature = "storage-redb")]
use crate::storage::{CaptureStore, RedbCaptureStore};
use crate::{
    internal::ai::{
        checkpoint_reader::{read_checkpoint_object_bounded, read_tree_object, subtree},
        observed_agents::redaction::Redactor,
    },
    storage::StorageBackendKind,
};

/// Upper bounds for on-demand detail loading (bounded memory & latency).
const CHECKPOINT_DETAIL_CAP: usize = 30;
const METADATA_BLOB_CAP: u64 = 1024 * 1024;
const LIFECYCLE_BLOB_CAP: u64 = 256 * 1024;
const TRANSCRIPT_READ_CAP: u64 = 4 * 1024 * 1024;
const MAX_TURNS: usize = 60;
const MAX_EVENTS_PER_TURN: usize = 24;
const MAX_LIFECYCLE_EVENTS: usize = 40;
const MAX_FILES: usize = 80;
const TEXT_EXCERPT_CAP: usize = 2_400;
const TOOL_OUTPUT_CAP: usize = 1_200;

/// One checkpoint recorded under a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCheckpointDetail {
    pub checkpoint_id: String,
    pub scope: String,
    pub created_at: i64,
    pub parent_commit: Option<String>,
    pub traces_commit: String,
    pub tree_oid: String,
    pub model: Option<String>,
    pub description: Option<String>,
    pub transcript_completeness: String,
    pub partial_reason: Option<String>,
    pub transcript_bytes: u64,
    pub bytes_scanned: u64,
    pub bytes_redacted: u64,
    pub redaction_matches: usize,
    pub warnings: Vec<String>,
}

/// One captured lifecycle hook event from `events/lifecycle.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionLifecycleEvent {
    pub timestamp: String,
    pub kind: String,
    pub channel: Option<String>,
    pub checkpoint_id: String,
    pub excerpt: Option<String>,
}

/// One file path touched or referenced during the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFileTouch {
    pub path: String,
    pub source: String,
    pub note: String,
}

/// One event inside a conversation turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEventDetail {
    Reasoning {
        status: String,
        provider: String,
        text: String,
    },
    Tool {
        name: String,
        input: String,
        output: String,
        status: String,
    },
    Assistant {
        text: String,
        model: String,
    },
    Note {
        label: String,
        text: String,
    },
}

/// One reconstructed conversation turn from redacted transcript or lifecycle hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionTurnDetail {
    pub id: String,
    pub n: usize,
    pub time: String,
    pub user: String,
    pub events: Vec<SessionEventDetail>,
}

/// Full on-demand read-only detail payload for one captured session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDetail {
    pub session_id: String,
    pub provider_session_id: String,
    pub agent_kind: String,
    pub state: String,
    pub scope_state: String,
    pub parent_commit: Option<String>,
    pub working_dir_label: String,
    pub started_at: i64,
    pub last_event_at: i64,
    pub stopped_at: Option<i64>,
    pub receipt_count: usize,
    pub finalizer_status: Option<String>,
    pub model: Option<String>,
    pub derived_title: Option<String>,
    pub summary_excerpt: Option<String>,
    pub usage_input: Option<i64>,
    pub usage_output: Option<i64>,
    pub usage_cached: Option<i64>,
    pub usage_reasoning: Option<i64>,
    pub tool_call_count: usize,
    pub checkpoints: Vec<SessionCheckpointDetail>,
    pub lifecycle_events: Vec<SessionLifecycleEvent>,
    pub diagnostics: Vec<String>,
    pub files: Vec<SessionFileTouch>,
    pub turns: Vec<SessionTurnDetail>,
    pub transcript_source: String,
    pub transcript_truncated: bool,
    pub error: Option<String>,
}

/// Short readable session identifier that strips the `<agent>__` prefix so
/// sibling sessions never collide onto the same 8-char prefix (`codex__0`).
pub fn short_session_id(id: &str) -> String {
    let core = id
        .split_once("__")
        .map(|(_, rest)| rest)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(id);
    core.chars().take(8).collect()
}

struct RawSessionMeta {
    session_id: String,
    provider_session_id: String,
    agent_kind: String,
    state: String,
    scope_state: String,
    parent_commit: Option<String>,
    working_dir: String,
    metadata_json: String,
    started_at: i64,
    last_event_at: i64,
    stopped_at: Option<i64>,
}

struct RawCheckpointRow {
    checkpoint_id: String,
    scope: String,
    parent_commit: Option<String>,
    tree_oid: String,
    metadata_blob_oid: String,
    traces_commit: String,
    description: Option<String>,
    created_at: i64,
}

/// Read full read-only detail for one session on the background worker thread.
pub async fn read_session_detail(
    scope: &crate::internal::worktree_scope::RequestScope,
    session_id: &str,
) -> SessionDetail {
    let backend = match crate::storage::runtime::detect_repo_backend(&scope.storage) {
        Ok(b) => b,
        Err(err) => {
            return empty_error_detail(
                session_id,
                format!("repository backend could not be detected: {err}"),
            );
        }
    };

    let loaded = match backend {
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                match crate::internal::ai::capture::store::open_readonly(
                    &scope.storage,
                    super::repo::READ_BUSY_TIMEOUT,
                )
                .await
                {
                    Ok(conn) => {
                        let result = load_raw_sqlite_with_conn(&conn, session_id).await;
                        conn.close().await.ok();
                        result
                    }
                    Err(err) => Err(format!("capture catalog could not be opened: {err}")),
                }
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err("this Libra binary was compiled without `storage-sqlite`".to_string())
            }
        }
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                load_raw_redb(&scope.storage, session_id).await
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                Err("this Libra binary was compiled without `storage-redb`".to_string())
            }
        }
    };

    let (raw_session, raw_checkpoints) = match loaded {
        Ok(pair) => pair,
        Err(msg) => return empty_error_detail(session_id, msg),
    };

    let storage = scope.storage.clone();
    tokio::task::spawn_blocking(move || build_detail(&storage, raw_session, raw_checkpoints))
        .await
        .unwrap_or_else(|_| empty_error_detail(session_id, "session detail worker task failed"))
}

fn empty_error_detail(session_id: &str, error: impl Into<String>) -> SessionDetail {
    SessionDetail {
        session_id: session_id.to_string(),
        provider_session_id: short_session_id(session_id),
        agent_kind: String::new(),
        state: String::new(),
        scope_state: String::new(),
        parent_commit: None,
        working_dir_label: String::new(),
        started_at: 0,
        last_event_at: 0,
        stopped_at: None,
        receipt_count: 0,
        finalizer_status: None,
        model: None,
        derived_title: None,
        summary_excerpt: None,
        usage_input: None,
        usage_output: None,
        usage_cached: None,
        usage_reasoning: None,
        tool_call_count: 0,
        checkpoints: Vec::new(),
        lifecycle_events: Vec::new(),
        diagnostics: Vec::new(),
        files: Vec::new(),
        turns: Vec::new(),
        transcript_source: "none".to_string(),
        transcript_truncated: false,
        error: Some(error.into()),
    }
}

#[cfg(feature = "storage-sqlite")]
async fn load_raw_sqlite_with_conn(
    conn: &sea_orm::DatabaseConnection,
    session_id: &str,
) -> Result<(RawSessionMeta, Vec<RawCheckpointRow>), String> {
    let row = conn
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT session_id, agent_kind, provider_session_id, state, working_dir, \
                    parent_commit, metadata_json, started_at, last_event_at, stopped_at, \
                    scope_state \
               FROM agent_session WHERE session_id = ? LIMIT 1"
                .to_string(),
            [session_id.into()],
        ))
        .await
        .map_err(|err| format!("session row could not be read: {err}"))?
        .ok_or_else(|| "session was not found in the capture catalog".to_string())?;

    let raw_session = RawSessionMeta {
        session_id: row.try_get("", "session_id").unwrap_or_default(),
        provider_session_id: row.try_get("", "provider_session_id").unwrap_or_default(),
        agent_kind: row.try_get("", "agent_kind").unwrap_or_default(),
        state: row.try_get("", "state").unwrap_or_default(),
        scope_state: row.try_get("", "scope_state").unwrap_or_default(),
        parent_commit: row
            .try_get::<Option<String>>("", "parent_commit")
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty()),
        working_dir: row.try_get("", "working_dir").unwrap_or_default(),
        metadata_json: row.try_get("", "metadata_json").unwrap_or_default(),
        started_at: row.try_get("", "started_at").unwrap_or(0),
        last_event_at: row.try_get("", "last_event_at").unwrap_or(0),
        stopped_at: row.try_get::<Option<i64>>("", "stopped_at").ok().flatten(),
    };

    let cp_rows = conn
        .query_all_raw(sea_orm::Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "SELECT checkpoint_id, scope, parent_commit, tree_oid, metadata_blob_oid, \
                        traces_commit, description, created_at \
                   FROM agent_checkpoint \
                  WHERE session_id = ? \
                  ORDER BY created_at DESC, checkpoint_id DESC \
                  LIMIT {CHECKPOINT_DETAIL_CAP}"
            ),
            [session_id.into()],
        ))
        .await
        .map_err(|err| format!("checkpoints could not be read: {err}"))?;

    let mut checkpoints = Vec::with_capacity(cp_rows.len());
    for cp in cp_rows {
        checkpoints.push(RawCheckpointRow {
            checkpoint_id: cp.try_get("", "checkpoint_id").unwrap_or_default(),
            scope: cp.try_get("", "scope").unwrap_or_default(),
            parent_commit: cp
                .try_get::<Option<String>>("", "parent_commit")
                .ok()
                .flatten()
                .filter(|v| !v.trim().is_empty()),
            tree_oid: cp.try_get("", "tree_oid").unwrap_or_default(),
            metadata_blob_oid: cp.try_get("", "metadata_blob_oid").unwrap_or_default(),
            traces_commit: cp.try_get("", "traces_commit").unwrap_or_default(),
            description: cp
                .try_get::<Option<String>>("", "description")
                .ok()
                .flatten()
                .filter(|v| !v.trim().is_empty()),
            created_at: cp.try_get("", "created_at").unwrap_or(0),
        });
    }
    // Keep chronological order (oldest -> newest) for timelines.
    checkpoints.reverse();
    Ok((raw_session, checkpoints))
}

#[cfg(feature = "storage-redb")]
async fn load_raw_redb(
    storage: &Path,
    session_id: &str,
) -> Result<(RawSessionMeta, Vec<RawCheckpointRow>), String> {
    let capture_path = crate::storage::runtime::resolve_repo_capture_redb_path(storage)
        .map_err(|err| format!("capture store path could not be resolved: {err}"))?;
    let store = RedbCaptureStore::open_read_only(&capture_path)
        .await
        .map_err(|err| format!("capture store could not be opened: {err}"))?;
    let session = store
        .get_session(session_id)
        .await
        .map_err(|err| format!("session record could not be read: {err}"))?
        .ok_or_else(|| "session was not found in the capture store".to_string())?;
    let mut cps = store
        .list_checkpoints_by_session(session_id)
        .await
        .map_err(|err| format!("checkpoints could not be read: {err}"))?;
    cps.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.checkpoint_id.cmp(&a.checkpoint_id))
    });
    cps.truncate(CHECKPOINT_DETAIL_CAP);
    cps.reverse();

    let raw_session = RawSessionMeta {
        session_id: session.session_id,
        provider_session_id: session.provider_session_id,
        agent_kind: session.agent_kind.as_str().to_string(),
        state: session.state.as_str().to_string(),
        scope_state: format!("{:?}", session.scope_state).to_lowercase(),
        parent_commit: session.parent_commit.filter(|v| !v.trim().is_empty()),
        working_dir: session.working_dir,
        metadata_json: session.metadata_json,
        started_at: session.started_at,
        last_event_at: session.last_event_at,
        stopped_at: session.stopped_at,
    };
    let checkpoints = cps
        .into_iter()
        .map(|cp| RawCheckpointRow {
            checkpoint_id: cp.checkpoint_id,
            scope: cp.scope.as_str().to_string(),
            parent_commit: cp.parent_commit.filter(|v| !v.trim().is_empty()),
            tree_oid: cp.tree_oid,
            metadata_blob_oid: cp.metadata_blob_oid,
            traces_commit: cp.traces_commit,
            description: cp.description.filter(|v| !v.trim().is_empty()),
            created_at: cp.created_at,
        })
        .collect();
    Ok((raw_session, checkpoints))
}

fn build_detail(
    storage: &Path,
    raw: RawSessionMeta,
    raw_checkpoints: Vec<RawCheckpointRow>,
) -> SessionDetail {
    let redactor = Redactor::new_default();
    let (receipt_count, finalizer_status) = parse_session_metadata_json(&raw.metadata_json);

    let mut checkpoints = Vec::with_capacity(raw_checkpoints.len());
    let mut lifecycle_events: Vec<SessionLifecycleEvent> = Vec::new();
    let mut diagnostics_set: BTreeSet<String> = BTreeSet::new();
    let mut diagnostics: Vec<String> = Vec::new();
    let mut best_model: Option<String> = None;
    let mut best_parent_commit: Option<String> = raw.parent_commit.clone();
    let mut usage_input: Option<i64> = None;
    let mut usage_output: Option<i64> = None;
    let mut usage_cached: Option<i64> = None;
    let mut usage_reasoning: Option<i64> = None;
    let mut extracted_title: Option<String> = None;
    let mut file_touches: Vec<SessionFileTouch> = Vec::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();

    for cp in &raw_checkpoints {
        if best_parent_commit.is_none() && cp.parent_commit.is_some() {
            best_parent_commit = cp.parent_commit.clone();
        }
        let meta_json = read_blob_bytes(storage, &cp.metadata_blob_oid, METADATA_BLOB_CAP)
            .ok()
            .and_then(|(bytes, _)| serde_json::from_slice::<serde_json::Value>(&bytes).ok());

        let parsed_meta = meta_json
            .as_ref()
            .map(|v| parse_checkpoint_metadata(v, &redactor))
            .unwrap_or_default();

        if let Some(m) = parsed_meta.model.as_ref() {
            best_model = Some(m.clone());
        }
        if let Some(t) = parsed_meta.title.as_ref() {
            extracted_title = Some(t.clone());
        }
        if parsed_meta.input_tokens.is_some() {
            usage_input = parsed_meta.input_tokens;
        }
        if parsed_meta.output_tokens.is_some() {
            usage_output = parsed_meta.output_tokens;
        }
        for path in parsed_meta.modified_files {
            if seen_files.insert(path.clone()) && file_touches.len() < MAX_FILES {
                file_touches.push(SessionFileTouch {
                    path,
                    source: "checkpoint extraction".to_string(),
                    note: format!("checkpoint {}", short_session_id(&cp.checkpoint_id)),
                });
            }
        }
        for warning in &parsed_meta.warnings {
            if diagnostics_set.insert(warning.clone()) {
                diagnostics.push(warning.clone());
            }
        }

        // Read `events/lifecycle.jsonl` from this checkpoint tree (best-effort).
        if lifecycle_events.len() < MAX_LIFECYCLE_EVENTS
            && let Some(events) = read_checkpoint_lifecycle_events(
                storage,
                &cp.tree_oid,
                &cp.checkpoint_id,
                &redactor,
            )
        {
            for ev in events {
                if lifecycle_events.len() >= MAX_LIFECYCLE_EVENTS {
                    break;
                }
                lifecycle_events.push(ev);
            }
        }

        checkpoints.push(SessionCheckpointDetail {
            checkpoint_id: cp.checkpoint_id.clone(),
            scope: cp.scope.clone(),
            created_at: cp.created_at,
            parent_commit: cp.parent_commit.clone(),
            traces_commit: cp.traces_commit.clone(),
            tree_oid: cp.tree_oid.clone(),
            model: parsed_meta.model,
            description: cp.description.as_deref().map(|d| redact(&redactor, d)),
            transcript_completeness: parsed_meta.completeness,
            partial_reason: parsed_meta.partial_reason,
            transcript_bytes: parsed_meta.transcript_bytes,
            bytes_scanned: parsed_meta.bytes_scanned,
            bytes_redacted: parsed_meta.bytes_redacted,
            redaction_matches: parsed_meta.redaction_matches,
            warnings: parsed_meta.warnings,
        });
    }

    // Attempt to read the latest non-empty redacted transcript from the newest
    // checkpoint first (walking backwards until a non-empty transcript is found).
    let mut turns: Vec<SessionTurnDetail> = Vec::new();
    let mut transcript_source = "none".to_string();
    let mut transcript_truncated = false;
    let mut tool_call_count = 0usize;

    for cp in raw_checkpoints.iter().rev() {
        if let Some((text, truncated)) =
            read_checkpoint_transcript_text(storage, &cp.tree_oid, &cp.checkpoint_id)
        {
            if text.trim().is_empty() {
                continue;
            }
            let parsed = parse_transcript_jsonl(
                &text,
                &raw.agent_kind,
                best_model.as_deref().unwrap_or(""),
                &redactor,
            );
            transcript_truncated = truncated || parsed.truncated;
            tool_call_count = parsed.tool_call_count;
            if best_model.is_none() && parsed.model.is_some() {
                best_model = parsed.model;
            }
            if usage_input.is_none() || parsed.input_tokens.is_some() {
                usage_input = parsed.input_tokens.or(usage_input);
            }
            if usage_output.is_none() || parsed.output_tokens.is_some() {
                usage_output = parsed.output_tokens.or(usage_output);
            }
            usage_cached = parsed.cached_tokens;
            usage_reasoning = parsed.reasoning_tokens;
            for file in parsed.files {
                if seen_files.insert(file.path.clone()) && file_touches.len() < MAX_FILES {
                    file_touches.push(file);
                }
            }
            if !parsed.turns.is_empty() {
                turns = parsed.turns;
                transcript_source = format!(
                    "transcript (checkpoint {})",
                    short_session_id(&cp.checkpoint_id)
                );
                break;
            }
        }
    }

    // Fallback: when full transcript is absent (`source_absent`), surface real
    // captured messages from `events/lifecycle.jsonl` (e.g., Codex `turn_end`
    // hook `assistant_message`) so the user sees actual session substance.
    if turns.is_empty() {
        let hook_turns = synthesize_turns_from_lifecycle(&lifecycle_events);
        if !hook_turns.is_empty() {
            turns = hook_turns;
            transcript_source = "lifecycle hooks".to_string();
        }
    }

    let derived_title = extracted_title
        .or_else(|| derive_title_from_turns(&turns))
        .or_else(|| {
            lifecycle_events
                .iter()
                .find_map(|ev| ev.excerpt.as_deref().and_then(first_clean_line))
        });

    let summary_excerpt = turns
        .iter()
        .rev()
        .find_map(|t| {
            t.events.iter().rev().find_map(|e| match e {
                SessionEventDetail::Assistant { text, .. } if !text.trim().is_empty() => {
                    Some(clip_chars(text.trim(), 240))
                }
                _ => None,
            })
        })
        .or_else(|| {
            turns
                .iter()
                .find(|t| !t.user.trim().is_empty())
                .map(|t| clip_chars(t.user.trim(), 240))
        });

    SessionDetail {
        session_id: raw.session_id,
        provider_session_id: raw.provider_session_id,
        agent_kind: raw.agent_kind,
        state: raw.state,
        scope_state: raw.scope_state,
        parent_commit: best_parent_commit,
        working_dir_label: folder_label(&raw.working_dir),
        started_at: raw.started_at,
        last_event_at: raw.last_event_at,
        stopped_at: raw.stopped_at,
        receipt_count,
        finalizer_status,
        model: best_model,
        derived_title,
        summary_excerpt,
        usage_input,
        usage_output,
        usage_cached,
        usage_reasoning,
        tool_call_count,
        checkpoints,
        lifecycle_events,
        diagnostics,
        files: file_touches,
        turns,
        transcript_source,
        transcript_truncated,
        error: None,
    }
}

fn parse_session_metadata_json(raw: &str) -> (usize, Option<String>) {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
        return (0, None);
    };
    let entries = val
        .get("capture_catalog_receipts_v1")
        .and_then(|v| v.get("entries"))
        .and_then(serde_json::Value::as_array);
    let count = entries.map(Vec::len).unwrap_or(0);
    let finalizer = entries.and_then(|arr| {
        arr.iter().rev().find_map(|entry| {
            let fin = entry.get("finalizer")?;
            if fin.is_null() {
                return None;
            }
            let status = fin.get("status").and_then(serde_json::Value::as_str)?;
            let stage = fin.get("stage").and_then(serde_json::Value::as_str);
            let reason = fin
                .get("quarantine_reason")
                .and_then(serde_json::Value::as_str);
            match (stage, reason) {
                (_, Some(r)) if !r.is_empty() => Some(format!("{status} ({r})")),
                (Some(s), _) => Some(format!("{status} · {s}")),
                _ => Some(status.to_string()),
            }
        })
    });
    (count, finalizer)
}

#[derive(Default)]
struct ParsedCheckpointMeta {
    model: Option<String>,
    title: Option<String>,
    completeness: String,
    partial_reason: Option<String>,
    transcript_bytes: u64,
    bytes_scanned: u64,
    bytes_redacted: u64,
    redaction_matches: usize,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    modified_files: Vec<String>,
    warnings: Vec<String>,
}

fn parse_checkpoint_metadata(v: &serde_json::Value, redactor: &Redactor) -> ParsedCheckpointMeta {
    let mut out = ParsedCheckpointMeta {
        completeness: "unknown".to_string(),
        ..Default::default()
    };

    if let Some(m) = v
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("unknown"))
    {
        out.model = Some(m.to_string());
    }

    if let Some(ts) = v.get("transcript_snapshot") {
        if let Some(comp) = ts.get("completeness").and_then(serde_json::Value::as_str) {
            out.completeness = comp.to_string();
        }
        out.partial_reason = ts
            .get("partial_reason")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned);
        out.transcript_bytes = ts
            .get("transcript_redacted_bytes")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
    }

    if let Some(rr) = v.get("redaction_report") {
        out.bytes_scanned = rr
            .get("bytes_scanned")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        out.bytes_redacted = rr
            .get("bytes_redacted")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        out.redaction_matches = rr
            .get("matches")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
    }

    if let Some(ext) = v.get("extraction") {
        if out.model.is_none()
            && let Some(m) = ext
                .get("model")
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("unknown"))
        {
            out.model = Some(m.to_string());
        }
        if let Some(t) = ext
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
        {
            out.title = Some(clip_chars(&redact(redactor, t), 140));
        }
        if let Some(tu) = ext.get("token_usage") {
            let inp = tu.get("input_tokens").and_then(serde_json::Value::as_i64);
            let outp = tu.get("output_tokens").and_then(serde_json::Value::as_i64);
            if inp.unwrap_or(0) > 0 || outp.unwrap_or(0) > 0 {
                out.input_tokens = inp;
                out.output_tokens = outp;
            }
        }
        if let Some(files) = ext
            .get("modified_files")
            .and_then(serde_json::Value::as_array)
        {
            for item in files {
                if let Some(p) = item.as_str().filter(|s| !s.trim().is_empty()) {
                    out.modified_files.push(p.to_string());
                }
            }
        }
        if let Some(warns) = ext.get("warnings").and_then(serde_json::Value::as_array) {
            for w in warns {
                if let Some(text) = w.as_str().filter(|s| !s.trim().is_empty()) {
                    out.warnings.push(clip_chars(&redact(redactor, text), 260));
                }
            }
        }
    }

    if out.input_tokens.is_none()
        && let Some(ua) = v.get("usage_attribution")
    {
        let tu = ua
            .get("aggregate_token_usage")
            .filter(|x| !x.is_null())
            .or_else(|| ua.get("parent_token_usage").filter(|x| !x.is_null()));
        if let Some(tu) = tu {
            let inp = tu.get("input_tokens").and_then(serde_json::Value::as_i64);
            let outp = tu.get("output_tokens").and_then(serde_json::Value::as_i64);
            if inp.unwrap_or(0) > 0 || outp.unwrap_or(0) > 0 {
                out.input_tokens = inp;
                out.output_tokens = outp;
            }
        }
    }

    out
}

fn read_blob_bytes(storage: &Path, oid_str: &str, cap: u64) -> Result<(Vec<u8>, bool), String> {
    let oid = crate::internal::object_format::parse_repo_oid(oid_str)
        .map_err(|_| "invalid object id".to_string())?;
    match read_checkpoint_object_bounded(storage, &oid, cap) {
        Ok(pair) => Ok(pair),
        Err(_) => {
            // Fallback for packed objects via strictly read-only existing ClientStorage lookup.
            let client = libra_core::utils::client_storage::ClientStorage::init_local_existing(
                storage.join("objects"),
            );
            let bytes = client
                .get(&oid)
                .map_err(|err| format!("object {oid_str} unreadable: {err}"))?;
            let cap_usize = usize::try_from(cap).unwrap_or(usize::MAX);
            if bytes.len() > cap_usize {
                Ok((bytes[..cap_usize].to_vec(), true))
            } else {
                Ok((bytes, false))
            }
        }
    }
}

fn resolve_checkpoint_dir_tree(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
) -> Option<git_internal::internal::object::tree::Tree> {
    if checkpoint_id.len() < 3 {
        return None;
    }
    let root = read_tree_object(storage, tree_oid).ok()?;
    let cp_root = subtree(storage, &root, "checkpoint").ok()?;
    let prefix = &checkpoint_id[..2];
    let rest = &checkpoint_id[2..];
    let bucket = subtree(storage, &cp_root, prefix).ok()?;
    subtree(storage, &bucket, rest).ok()
}

fn read_checkpoint_lifecycle_events(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
    redactor: &Redactor,
) -> Option<Vec<SessionLifecycleEvent>> {
    let cp_dir = resolve_checkpoint_dir_tree(storage, tree_oid, checkpoint_id)?;
    let events_dir = subtree(storage, &cp_dir, "events").ok()?;
    let mut out = Vec::new();
    for item in &events_dir.tree_items {
        if !item.name.ends_with(".jsonl") {
            continue;
        }
        let Ok((bytes, _)) = read_blob_bytes(storage, &item.id.to_string(), LIFECYCLE_BLOB_CAP)
        else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        out.extend(parse_lifecycle_jsonl(&text, checkpoint_id, redactor));
    }
    Some(out)
}

fn parse_lifecycle_jsonl(
    text: &str,
    checkpoint_id: &str,
    redactor: &Redactor,
) -> Vec<SessionLifecycleEvent> {
    let mut events = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let kind = val
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("event")
            .to_string();
        let timestamp = val
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .map(short_iso_time)
            .unwrap_or_else(|| "—".to_string());
        let channel = val
            .get("provenance")
            .and_then(|p| p.get("channel"))
            .and_then(serde_json::Value::as_str)
            .map(ToOwned::to_owned);
        let raw_msg = val
            .get("assistant_message")
            .or_else(|| val.get("prompt"))
            .or_else(|| val.get("user_message"))
            .or_else(|| val.get("message"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let excerpt = raw_msg.map(|m| clip_chars(&redact(redactor, m), TEXT_EXCERPT_CAP));

        events.push(SessionLifecycleEvent {
            timestamp,
            kind,
            channel,
            checkpoint_id: checkpoint_id.to_string(),
            excerpt,
        });
    }
    events
}

fn read_checkpoint_transcript_text(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
) -> Option<(String, bool)> {
    let cp_dir = resolve_checkpoint_dir_tree(storage, tree_oid, checkpoint_id)?;
    let tr_dir = subtree(storage, &cp_dir, "transcript").ok()?;
    let mut items = tr_dir.tree_items.clone();
    items.sort_by(|a, b| a.name.cmp(&b.name));

    let mut combined = Vec::new();
    let mut truncated = false;
    let max_bytes = usize::try_from(TRANSCRIPT_READ_CAP).unwrap_or(4 * 1024 * 1024);

    for item in items {
        if !item.name.contains(".jsonl") {
            continue;
        }
        let remaining = max_bytes.saturating_sub(combined.len());
        if remaining == 0 {
            truncated = true;
            break;
        }
        // Never splice across an unreadable part. Let the caller fall back to
        // an older checkpoint or lifecycle events instead.
        let (bytes, was_truncated) =
            read_blob_bytes(storage, &item.id.to_string(), remaining as u64).ok()?;
        if was_truncated {
            truncated = true;
        }
        combined.extend_from_slice(&bytes);
        if !combined.ends_with(b"\n") && !combined.is_empty() {
            combined.push(b'\n');
        }
    }
    if combined.is_empty() {
        return None;
    }
    Some((String::from_utf8_lossy(&combined).into_owned(), truncated))
}

#[derive(Default)]
struct ParsedTranscript {
    turns: Vec<SessionTurnDetail>,
    files: Vec<SessionFileTouch>,
    model: Option<String>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    cached_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
    tool_call_count: usize,
    truncated: bool,
}

fn parse_transcript_jsonl(
    text: &str,
    agent_kind: &str,
    default_model: &str,
    redactor: &Redactor,
) -> ParsedTranscript {
    let mut out = ParsedTranscript::default();
    let mut pending_tools: HashMap<String, (usize, usize)> = HashMap::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut active_model = default_model.to_string();
    let provider_label = super::sessions::agent_label(agent_kind);

    let ensure_turn = |turns: &mut Vec<SessionTurnDetail>, time: &str| -> Option<usize> {
        if turns.is_empty() {
            turns.push(SessionTurnDetail {
                id: "turn-1".to_string(),
                n: 1,
                time: time.to_string(),
                user: String::new(),
                events: Vec::new(),
            });
        }
        Some(turns.len() - 1)
    };

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let ts = val
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .map(short_iso_time)
            .unwrap_or_else(|| "—".to_string());
        let top_type = val
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");

        match top_type {
            // Codex format: `session_meta` / `turn_context`
            "session_meta" | "turn_context" => {
                if let Some(m) = val
                    .get("payload")
                    .and_then(|p| p.get("model"))
                    .and_then(serde_json::Value::as_str)
                    .filter(|m| !m.trim().is_empty() && !m.eq_ignore_ascii_case("unknown"))
                {
                    active_model = m.to_string();
                    out.model = Some(m.to_string());
                }
            }
            // Codex format: `event_msg` (`token_count`, `user_message`, `agent_message`)
            "event_msg" => {
                let Some(payload) = val.get("payload") else {
                    continue;
                };
                let ptype = payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                if ptype == "token_count"
                    && let Some(tu) = payload.get("info").and_then(|i| i.get("total_token_usage"))
                {
                    out.input_tokens = tu
                        .get("input_tokens")
                        .and_then(serde_json::Value::as_i64)
                        .or(out.input_tokens);
                    out.output_tokens = tu
                        .get("output_tokens")
                        .and_then(serde_json::Value::as_i64)
                        .or(out.output_tokens);
                    out.cached_tokens = tu
                        .get("cached_input_tokens")
                        .and_then(serde_json::Value::as_i64)
                        .or(out.cached_tokens);
                    out.reasoning_tokens = tu
                        .get("reasoning_output_tokens")
                        .and_then(serde_json::Value::as_i64)
                        .or(out.reasoning_tokens);
                }
            }
            // Codex format: `response_item`
            "response_item" => {
                let Some(payload) = val.get("payload") else {
                    continue;
                };
                let ptype = payload
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                match ptype {
                    "message" => {
                        let role = payload
                            .get("role")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        let text = extract_content_text(payload.get("content"));
                        if text.trim().is_empty() {
                            continue;
                        }
                        if role == "user" {
                            if is_injected_harness_boilerplate(&text) {
                                continue;
                            }
                            if out.turns.len() >= MAX_TURNS {
                                out.truncated = true;
                                continue;
                            }
                            let n = out.turns.len() + 1;
                            out.turns.push(SessionTurnDetail {
                                id: format!("turn-{n}"),
                                n,
                                time: ts,
                                user: clip_chars(&redact(redactor, text.trim()), TEXT_EXCERPT_CAP),
                                events: Vec::new(),
                            });
                        } else if role == "assistant"
                            && let Some(t_idx) = ensure_turn(&mut out.turns, &ts)
                            && out.turns[t_idx].events.len() < MAX_EVENTS_PER_TURN
                        {
                            out.turns[t_idx].events.push(SessionEventDetail::Assistant {
                                text: clip_chars(&redact(redactor, text.trim()), TEXT_EXCERPT_CAP),
                                model: active_model.clone(),
                            });
                        }
                    }
                    "reasoning" => {
                        let summary_text = extract_reasoning_summary(payload.get("summary"));
                        let has_encrypted = payload
                            .get("encrypted_content")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|s| !s.is_empty());
                        if summary_text.is_empty() && !has_encrypted {
                            continue;
                        }
                        if let Some(t_idx) = ensure_turn(&mut out.turns, &ts) {
                            // Avoid spamming 30 consecutive encrypted reasoning rows in one turn.
                            if summary_text.is_empty()
                                && matches!(
                                    out.turns[t_idx].events.last(),
                                    Some(SessionEventDetail::Reasoning { status, .. })
                                    if status == "encrypted"
                                )
                            {
                                continue;
                            }
                            if out.turns[t_idx].events.len() < MAX_EVENTS_PER_TURN {
                                out.turns[t_idx].events.push(SessionEventDetail::Reasoning {
                                    status: if summary_text.is_empty() {
                                        "encrypted".to_string()
                                    } else {
                                        "summary".to_string()
                                    },
                                    provider: provider_label.clone(),
                                    text: if summary_text.is_empty() {
                                        "Encrypted reasoning block (ciphertext excluded from readable view)."
                                            .to_string()
                                    } else {
                                        clip_chars(
                                            &redact(redactor, &summary_text),
                                            TEXT_EXCERPT_CAP,
                                        )
                                    },
                                });
                            }
                        }
                    }
                    "custom_tool_call" | "function_call" => {
                        let name = payload
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let call_id = payload
                            .get("call_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let raw_input = payload
                            .get("input")
                            .or_else(|| payload.get("arguments"))
                            .map(json_value_as_compact_text)
                            .unwrap_or_default();
                        extract_file_paths_from_tool(
                            &name,
                            &raw_input,
                            &mut seen_files,
                            &mut out.files,
                        );
                        out.tool_call_count += 1;
                        let status = payload
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("called")
                            .to_string();
                        if let Some(t_idx) = ensure_turn(&mut out.turns, &ts)
                            && out.turns[t_idx].events.len() < MAX_EVENTS_PER_TURN
                        {
                            let ev_idx = out.turns[t_idx].events.len();
                            out.turns[t_idx].events.push(SessionEventDetail::Tool {
                                name,
                                input: clip_chars(&redact(redactor, &raw_input), 220),
                                output: String::new(),
                                status,
                            });
                            if !call_id.is_empty() {
                                pending_tools.insert(call_id, (t_idx, ev_idx));
                            }
                        }
                    }
                    "custom_tool_call_output" | "function_call_output" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or("");
                        if let Some(&(t_idx, ev_idx)) = pending_tools.get(call_id)
                            && let Some(SessionEventDetail::Tool { output, status, .. }) = out
                                .turns
                                .get_mut(t_idx)
                                .and_then(|t| t.events.get_mut(ev_idx))
                        {
                            let raw_out = payload
                                .get("output")
                                .map(extract_tool_output_text)
                                .unwrap_or_default();
                            *output =
                                clip_chars(&redact(redactor, raw_out.trim()), TOOL_OUTPUT_CAP);
                            if status == "called" {
                                *status = "ok".to_string();
                            }
                        }
                    }
                    _ => {}
                }
            }
            // Claude Code / OpenCode style JSONL lines (`type: "user" | "assistant"`)
            "user" => {
                let text = extract_content_text(
                    val.get("message")
                        .and_then(|m| m.get("content"))
                        .or_else(|| val.get("content")),
                );
                if text.trim().is_empty() || is_injected_harness_boilerplate(&text) {
                    continue;
                }
                if out.turns.len() >= MAX_TURNS {
                    out.truncated = true;
                    continue;
                }
                let n = out.turns.len() + 1;
                out.turns.push(SessionTurnDetail {
                    id: format!("turn-{n}"),
                    n,
                    time: ts,
                    user: clip_chars(&redact(redactor, text.trim()), TEXT_EXCERPT_CAP),
                    events: Vec::new(),
                });
            }
            "assistant" => {
                if let Some(msg) = val.get("message") {
                    if let Some(m) = msg
                        .get("model")
                        .and_then(serde_json::Value::as_str)
                        .filter(|m| !m.trim().is_empty())
                    {
                        active_model = m.to_string();
                        out.model = Some(m.to_string());
                    }
                    if let Some(u) = msg.get("usage") {
                        if let Some(i) = u.get("input_tokens").and_then(serde_json::Value::as_i64) {
                            out.input_tokens = Some(out.input_tokens.unwrap_or(0) + i);
                        }
                        if let Some(o) = u.get("output_tokens").and_then(serde_json::Value::as_i64)
                        {
                            out.output_tokens = Some(out.output_tokens.unwrap_or(0) + o);
                        }
                    }
                    if let Some(blocks) = msg.get("content").and_then(serde_json::Value::as_array) {
                        for block in blocks {
                            let btype = block
                                .get("type")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or("");
                            let Some(t_idx) = ensure_turn(&mut out.turns, &ts) else {
                                continue;
                            };
                            if out.turns[t_idx].events.len() >= MAX_EVENTS_PER_TURN {
                                continue;
                            }
                            match btype {
                                "text" => {
                                    if let Some(t) = block
                                        .get("text")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        out.turns[t_idx].events.push(
                                            SessionEventDetail::Assistant {
                                                text: clip_chars(
                                                    &redact(redactor, t),
                                                    TEXT_EXCERPT_CAP,
                                                ),
                                                model: active_model.clone(),
                                            },
                                        );
                                    }
                                }
                                "thinking" => {
                                    if let Some(t) = block
                                        .get("thinking")
                                        .and_then(serde_json::Value::as_str)
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                    {
                                        out.turns[t_idx].events.push(
                                            SessionEventDetail::Reasoning {
                                                status: "readable".to_string(),
                                                provider: provider_label.clone(),
                                                text: clip_chars(
                                                    &redact(redactor, t),
                                                    TEXT_EXCERPT_CAP,
                                                ),
                                            },
                                        );
                                    }
                                }
                                "tool_use" => {
                                    let name = block
                                        .get("name")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("tool")
                                        .to_string();
                                    let raw_in = block
                                        .get("input")
                                        .map(json_value_as_compact_text)
                                        .unwrap_or_default();
                                    extract_file_paths_from_tool(
                                        &name,
                                        &raw_in,
                                        &mut seen_files,
                                        &mut out.files,
                                    );
                                    out.tool_call_count += 1;
                                    out.turns[t_idx].events.push(SessionEventDetail::Tool {
                                        name,
                                        input: clip_chars(&redact(redactor, &raw_in), 220),
                                        output: String::new(),
                                        status: "ok".to_string(),
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    out
}

fn synthesize_turns_from_lifecycle(events: &[SessionLifecycleEvent]) -> Vec<SessionTurnDetail> {
    let mut turns = Vec::new();
    for ev in events {
        let Some(excerpt) = ev.excerpt.as_deref().filter(|s| !s.trim().is_empty()) else {
            continue;
        };
        let n = turns.len() + 1;
        let source_label = match ev.channel.as_deref() {
            Some(ch) => format!("{} ({ch})", ev.kind),
            None => ev.kind.clone(),
        };
        turns.push(SessionTurnDetail {
            id: format!("hook-{n}"),
            n,
            time: ev.timestamp.clone(),
            user: String::new(),
            events: vec![SessionEventDetail::Assistant {
                text: excerpt.to_string(),
                model: source_label,
            }],
        });
    }
    turns
}

fn derive_title_from_turns(turns: &[SessionTurnDetail]) -> Option<String> {
    for turn in turns {
        if let Some(line) = first_clean_line(&turn.user) {
            return Some(line);
        }
    }
    for turn in turns {
        for ev in &turn.events {
            if let SessionEventDetail::Assistant { text, .. } = ev
                && let Some(line) = first_clean_line(text)
            {
                return Some(line);
            }
        }
    }
    None
}

fn first_clean_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('<'))?;
    Some(clip_chars(line, 96))
}

fn is_injected_harness_boilerplate(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("<recommended_plugins>")
        || t.starts_with("<environment_context>")
        || t.starts_with("<permissions instructions>")
        || t.starts_with("# AGENTS.md instructions")
}

fn extract_content_text(value: Option<&serde_json::Value>) -> String {
    let Some(val) = value else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    let Some(arr) = val.as_array() else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            parts.push(s.to_string());
            continue;
        }
        if let Some(text) = item.get("text").and_then(serde_json::Value::as_str)
            && !text.trim().is_empty()
        {
            parts.push(text.to_string());
        }
    }
    parts.join("\n")
}

fn extract_reasoning_summary(value: Option<&serde_json::Value>) -> String {
    let Some(arr) = value.and_then(serde_json::Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in arr {
        if let Some(s) = item.as_str() {
            parts.push(s.to_string());
        } else if let Some(t) = item.get("text").and_then(serde_json::Value::as_str) {
            parts.push(t.to_string());
        }
    }
    parts.join("\n")
}

fn extract_tool_output_text(val: &serde_json::Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_string();
    }
    extract_content_text(Some(val))
}

fn json_value_as_compact_text(val: &serde_json::Value) -> String {
    if let Some(s) = val.as_str() {
        return s.replace('\n', " ");
    }
    serde_json::to_string(val).unwrap_or_default()
}

fn extract_file_paths_from_tool(
    tool_name: &str,
    input: &str,
    seen: &mut BTreeSet<String>,
    files: &mut Vec<SessionFileTouch>,
) {
    if files.len() >= MAX_FILES {
        return;
    }
    // 1. JSON tool arguments with `path` / `file_path` / `target_file`.
    if let Ok(val) = serde_json::from_str::<serde_json::Value>(input) {
        for key in ["path", "file_path", "target_file", "Path"] {
            if let Some(raw_path) = val.get(key).and_then(serde_json::Value::as_str) {
                let rel = relative_display_path(raw_path);
                if !rel.is_empty() && seen.insert(rel.clone()) && files.len() < MAX_FILES {
                    files.push(SessionFileTouch {
                        path: rel,
                        source: format!("tool · {tool_name}"),
                        note: String::new(),
                    });
                }
            }
        }
    }
    // 2. `apply_patch` markers (`*** Update File: ...`, `*** Add File: ...`, `*** Delete File: ...`).
    for marker in ["*** Update File: ", "*** Add File: ", "*** Delete File: "] {
        let mut cursor = input;
        while let Some(pos) = cursor.find(marker) {
            let rest = &cursor[pos + marker.len()..];
            let end = rest.find(['\n', '\r', ' ']).unwrap_or(rest.len());
            let candidate = relative_display_path(&rest[..end]);
            if !candidate.is_empty() && seen.insert(candidate.clone()) && files.len() < MAX_FILES {
                files.push(SessionFileTouch {
                    path: candidate,
                    source: format!("patch · {tool_name}"),
                    note: String::new(),
                });
            }
            cursor = &rest[end..];
        }
    }
}

/// Strip leading absolute host directories so host paths never leak (ADR-UID-04).
fn relative_display_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    if trimmed.is_empty() {
        return String::new();
    }
    if !trimmed.starts_with('/') && !trimmed.contains(":\\") {
        return trimmed.to_string();
    }
    // Keep only the trailing 3 path components so local host prefixes stay private.
    let parts: Vec<&str> = trimmed
        .split(['/', '\\'])
        .filter(|seg| !seg.is_empty())
        .collect();
    let keep = parts.len().min(3);
    parts[parts.len() - keep..].join("/")
}

fn short_iso_time(iso: &str) -> String {
    if let Some((_, rest)) = iso.split_once('T') {
        rest.chars().take(8).collect()
    } else {
        iso.chars().take(16).collect()
    }
}

fn clip_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::{
        SessionEventDetail, parse_lifecycle_jsonl, parse_session_metadata_json,
        parse_transcript_jsonl, short_session_id, synthesize_turns_from_lifecycle,
    };
    use crate::internal::ai::observed_agents::redaction::Redactor;

    #[test]
    fn snapshot_gui_rejects_unreadable_middle_part() {
        use git_internal::internal::object::{
            ObjectTrait,
            blob::Blob,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        };
        use libra_core::utils::client_storage::ClientStorage;

        let dir = tempfile::tempdir().unwrap();
        let objects = dir.path().join("objects");
        std::fs::create_dir(&objects).unwrap();
        let client = ClientStorage::init_local_existing(objects);
        let outer = Blob::from_content("{\"turn\":1}\n");
        let middle = Blob::from_content("{\"turn\":2}\n");
        client
            .put(&outer.id, &outer.data, ObjectType::Blob)
            .unwrap();
        let entries = [outer.id, middle.id, outer.id]
            .into_iter()
            .enumerate()
            .map(|(index, id)| {
                TreeItem::new(
                    TreeItemMode::Blob,
                    id,
                    format!("claude_code.jsonl.{:03}", index + 1),
                )
            })
            .collect();
        let save_tree = |items| {
            let tree = Tree::from_tree_items(items).unwrap();
            client
                .put(&tree.id, &tree.to_data().unwrap(), ObjectType::Tree)
                .unwrap();
            tree.id
        };
        let mut root = save_tree(entries);
        for name in ["transcript", "cd", "ab", "checkpoint"] {
            root = save_tree(vec![TreeItem::new(
                TreeItemMode::Tree,
                root,
                name.to_owned(),
            )]);
        }
        let read = || super::read_checkpoint_transcript_text(dir.path(), &root.to_string(), "abcd");
        assert_eq!(
            read(),
            None,
            "a missing part must invalidate this checkpoint"
        );

        client
            .put(&middle.id, &middle.data, ObjectType::Blob)
            .unwrap();
        assert_eq!(
            read(),
            Some(("{\"turn\":1}\n{\"turn\":2}\n{\"turn\":1}\n".into(), false))
        );
    }

    #[test]
    fn short_session_id_strips_agent_prefix() {
        assert_eq!(
            short_session_id("codex__01a23b71-10e4-7f00-a083-d68684f22bc3"),
            "01a23b71"
        );
        assert_eq!(short_session_id("claude_code__9f8e7d6c-1234"), "9f8e7d6c");
        assert_eq!(short_session_id("s-real"), "s-real");
    }

    #[test]
    fn lifecycle_hook_messages_become_readable_turns_when_transcript_missing() {
        let redactor = Redactor::new_default();
        let jsonl = concat!(
            r#"{"kind":"turn_end","timestamp":"2026-12-03T10:28:18.273Z","provenance":{"channel":"hook"},"assistant_message":"VERDICT: PASS\nAll checks clean."}"#,
            "\n",
            r#"{"kind":"session_end","timestamp":"2026-12-03T10:28:19.000Z","provenance":{"channel":"hook"}}"#,
            "\n"
        );
        let events = parse_lifecycle_jsonl(jsonl, "017b0f9f-5d43", &redactor);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, "turn_end");
        assert_eq!(events[0].channel.as_deref(), Some("hook"));
        assert!(
            events[0]
                .excerpt
                .as_deref()
                .unwrap_or("")
                .contains("VERDICT: PASS")
        );

        let turns = synthesize_turns_from_lifecycle(&events);
        assert_eq!(turns.len(), 1);
        assert!(matches!(
            turns[0].events.first(),
            Some(SessionEventDetail::Assistant { text, .. }) if text.contains("VERDICT: PASS")
        ));
    }

    #[test]
    fn codex_transcript_extracts_turns_tools_files_and_tokens() {
        let redactor = Redactor::new_default();
        let jsonl = concat!(
            r#"{"timestamp":"2026-09-03T03:41:06Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"<recommended_plugins>\nboilerplate"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:07Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Fix GPG badge in History"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:08Z","type":"response_item","payload":{"type":"reasoning","summary":[],"encrypted_content":"gAAAAAB"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:09Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"call_1","name":"apply_patch","status":"completed","input":"*** Update File: crates/libra-gui/src/widgets.rs\n@@"}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:10Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"call_1","output":[{"type":"input_text","text":"Patched ok"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:11Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Done! Added GPG badge."}]}}"#,
            "\n",
            r#"{"timestamp":"2026-09-03T03:41:12Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200,"cached_input_tokens":300,"output_tokens":450,"reasoning_output_tokens":80}}}}"#,
            "\n"
        );
        let parsed = parse_transcript_jsonl(jsonl, "codex", "gpt-5.6-terra", &redactor);
        assert_eq!(parsed.turns.len(), 1);
        assert_eq!(parsed.turns[0].user, "Fix GPG badge in History");
        assert_eq!(parsed.tool_call_count, 1);
        assert_eq!(parsed.input_tokens, Some(1200));
        assert_eq!(parsed.output_tokens, Some(450));
        assert_eq!(parsed.cached_tokens, Some(300));
        assert_eq!(parsed.reasoning_tokens, Some(80));
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].path, "crates/libra-gui/src/widgets.rs");
    }

    #[test]
    fn session_metadata_counts_receipts_and_finalizer() {
        let meta = r#"{"capture_catalog_receipts_v1":{"entries":[{"status":"complete","finalizer":null},{"status":"complete","finalizer":{"stage":"snapshot","status":"pending","quarantine_reason":null}}]}}"#;
        let (count, fin) = parse_session_metadata_json(meta);
        assert_eq!(count, 2);
        assert_eq!(fin.as_deref(), Some("pending · snapshot"));
    }
}
