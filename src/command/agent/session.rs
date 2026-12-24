//! `libra agent session …` subcommands. V1 surfaces rows from `agent_session`
//! and lets operators mark captured sessions stopped/active again without
//! rewriting provider transcripts. There is no `promote --as-intent`
//! surface: captured sessions stay on the observation path.
//! `--show-redacted-prompt` is not a flag. A dry-run cannot print a prompt
//! body in human output or JSON, because that subcommand is not restored.

// Test module placement is kept for readability in this file.
#![allow(clippy::items_after_test_module)]

use std::{
    io::{Read, Write},
    path::Path,
};

use clap::{Args, Subcommand};
#[cfg_attr(not(feature = "storage-sqlite"), allow(unused_imports))]
use sea_orm::{ConnectionTrait, QueryResult, Statement, TransactionTrait};
use serde::Serialize;
use tempfile::NamedTempFile;

use super::{
    capture_source::{DerivedTranscriptSource, resolve_derived_transcript_source},
    checkpoint::{PAGE_SCHEMA_VERSION, decode_page_cursor, encode_page_cursor, resolve_page_limit},
};
#[cfg(not(feature = "storage-sqlite"))]
use crate::internal::ai::capture::{
    catalog::CaptureTerminalDiagnostic, summary::SessionSummaryView,
};
#[cfg(feature = "storage-sqlite")]
use crate::internal::ai::capture::{
    catalog::{
        CAPTURE_DIAGNOSTIC_METADATA_CAP_BYTES, CaptureCatalogStore, CaptureTerminalDiagnostic,
    },
    store,
    summary::{SessionSummaryRead, SessionSummaryView},
};
use crate::{
    internal::ai::observed_agents::{AgentKind, TRANSCRIPT_READ_HARD_CAP_BYTES},
    storage::StorageBackendKind,
    utils::{
        error::{CliError, CliResult},
        output::{OutputConfig, emit_json_data},
        text,
    },
};

#[derive(Subcommand, Debug)]
pub enum SessionSubcommand {
    /// List captured sessions.
    #[command(about = "List captured sessions")]
    List(SessionListArgs),
    /// Show a single session by id.
    #[command(about = "Show a captured session")]
    Show(SessionShowArgs),
    /// Stop a captured session.
    #[command(about = "Stop a captured session")]
    Stop(SessionStopArgs),
    /// Resume a stopped session.
    #[command(about = "Resume a stopped session")]
    Resume(SessionResumeArgs),
    /// Walk the session's normalized events and emit one
    /// `ToolCallRecord`-shaped JSON entry per pre/post tool use pair.
    /// Phase 4.3 (entire.md §14.4 item 3).
    #[command(about = "Derive ToolCallRecord entries from a captured session")]
    DeriveToolCalls(SessionDeriveToolCallsArgs),
}

#[derive(Args, Debug)]
pub struct SessionListArgs {
    /// Filter by agent kind (slug, e.g. `claude-code`).
    #[arg(long, value_name = "NAME")]
    pub agent: Option<String>,
    /// Filter by state (`active`, `stopped`, …).
    #[arg(long, value_name = "STATE")]
    pub state: Option<String>,
    /// Maximum rows to return (default 50, capped at 500) — AG-20
    /// metadata-first pagination.
    #[arg(long, value_name = "N")]
    pub limit: Option<u64>,
    /// Keyset cursor from the previous page's `next_cursor` (opaque;
    /// AG-20). Do not construct by hand.
    #[arg(long, value_name = "CURSOR")]
    pub cursor: Option<String>,
}

#[derive(Args, Debug)]
pub struct SessionShowArgs {
    /// `agent_session.session_id` of the session to inspect (from `libra agent session list`)
    #[arg(value_name = "SESSION_ID")]
    pub session_id: String,
    /// Page of at most 64 local commit links for this captured session.
    #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=100))]
    pub commit_page: u16,
    /// Copy the currently verified Claude Code transcript source to a new
    /// path; extraction never overwrites an existing file, has no
    /// captured-metadata-path fallback, and may be unavailable.
    #[arg(long, value_name = "PATH")]
    pub extract_transcript: Option<String>,
}

#[derive(Args, Debug)]
pub struct SessionStopArgs {
    /// `agent_session.session_id` of the session to mark as stopped
    #[arg(value_name = "SESSION_ID")]
    pub session_id: String,
}

#[derive(Args, Debug)]
pub struct SessionResumeArgs {
    /// `agent_session.session_id` of the stopped session to resume
    #[arg(value_name = "SESSION_ID")]
    pub session_id: String,
}

#[derive(Args, Debug)]
pub struct SessionDeriveToolCallsArgs {
    /// `agent_session.session_id` of the captured session whose
    /// SessionStore JSONL we should walk.
    pub session_id: String,
}

pub async fn execute_safe(cmd: SessionSubcommand, output: &OutputConfig) -> CliResult<()> {
    match cmd {
        SessionSubcommand::List(args) => list(args, output).await,
        SessionSubcommand::Show(args) => show(args, output).await,
        SessionSubcommand::Stop(args) => stop(args, output).await,
        SessionSubcommand::Resume(args) => resume(args, output).await,
        SessionSubcommand::DeriveToolCalls(args) => derive_tool_calls(args, output).await,
    }
}

async fn derive_tool_calls(
    args: SessionDeriveToolCallsArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    use std::collections::BTreeMap;

    use crate::{
        internal::ai::{
            observed_agents::{
                AgentKind, TRANSCRIPT_READ_HARD_CAP_BYTES, derive_tool_call_records,
                derive_tool_call_records_from_turns, is_safe_turn_projection_transcript,
                normalize_checkpoint_transcript_turns,
            },
            session::SessionStore,
        },
        utils::{error::StableErrorCode, util},
    };

    let repo_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    struct CaptureSessionTarget {
        kind: AgentKind,
        provider_session_id: String,
        working_dir: String,
        /// `(checkpoint_id, tree_oid, scope)` ordered chronologically.
        checkpoints: Vec<(String, String, String)>,
    }

    let capture_target: Option<CaptureSessionTarget> =
        match crate::storage::runtime::detect_repo_backend(&repo_path).map_err(CliError::from)? {
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    match crate::storage::runtime::open_capture_store_read_only(&repo_path).await {
                        Ok(capture) => {
                            if let Some(session_rec) = capture
                                .get_session(&args.session_id)
                                .await
                                .map_err(CliError::from)?
                            {
                                let mut cps = capture
                                    .list_checkpoints_by_session(&args.session_id)
                                    .await
                                    .map_err(CliError::from)?;
                                cps.sort_by(|left, right| {
                                    left.created_at
                                        .cmp(&right.created_at)
                                        .then_with(|| left.checkpoint_id.cmp(&right.checkpoint_id))
                                });
                                let kind = AgentKind::from_db_str(session_rec.agent_kind.as_str())
                                    .ok_or_else(|| {
                                        CliError::fatal(format!(
                                            "captured session '{}' has unsupported agent_kind '{}'",
                                            super::graph::safe_display(&args.session_id),
                                            super::graph::safe_display(
                                                session_rec.agent_kind.as_str()
                                            )
                                        ))
                                    })?;
                                Some(CaptureSessionTarget {
                                    kind,
                                    provider_session_id: session_rec.provider_session_id,
                                    working_dir: session_rec.working_dir,
                                    checkpoints: cps
                                        .into_iter()
                                        .map(|cp| {
                                            (
                                                cp.checkpoint_id,
                                                cp.tree_oid,
                                                cp.scope.as_str().to_string(),
                                            )
                                        })
                                        .collect(),
                                })
                            } else {
                                None
                            }
                        }
                        Err(err) if is_capture_store_missing(&err) => None,
                        Err(err) => return Err(CliError::from(err)),
                    }
                }
                #[cfg(not(feature = "storage-redb"))]
                {
                    return Err(
                        crate::storage::error::StorageBackendError::UnsupportedBackend {
                            requested: "redb".to_string(),
                            detail: "this Libra binary was compiled without `storage-redb`"
                                .to_string(),
                        }
                        .into_cli_error(),
                    );
                }
            }
            StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    let conn = open_sqlite_capture_for_query(&repo_path, true).await?;
                    if !table_exists(&conn, "agent_session").await? {
                        None
                    } else {
                        let backend = conn.get_database_backend();
                        let row = conn
                            .query_one_raw(Statement::from_sql_and_values(
                                backend,
                                "SELECT agent_kind, provider_session_id, working_dir \
                                 FROM agent_session WHERE session_id = ? LIMIT 1",
                                [args.session_id.clone().into()],
                            ))
                            .await
                            .map_err(|e| {
                                CliError::fatal(format!("failed to query agent_session: {e}"))
                            })?;
                        if let Some(row) = row {
                            let agent_kind_raw: String = row
                                .try_get_by("agent_kind")
                                .map_err(|e| CliError::fatal(format!("decode agent_kind: {e}")))?;
                            let provider_session_id: String =
                                row.try_get_by("provider_session_id").unwrap_or_default();
                            let working_dir: String =
                                row.try_get_by("working_dir").unwrap_or_default();
                            let kind =
                                AgentKind::from_db_str(&agent_kind_raw).ok_or_else(|| {
                                    CliError::fatal(format!(
                                        "captured session '{}' has unsupported agent_kind '{}'",
                                        super::graph::safe_display(&args.session_id),
                                        super::graph::safe_display(&agent_kind_raw)
                                    ))
                                })?;
                            let cp_rows = if table_exists(&conn, "agent_checkpoint").await? {
                                conn.query_all_raw(Statement::from_sql_and_values(
                                    backend,
                                    "SELECT checkpoint_id, tree_oid, scope \
                                     FROM agent_checkpoint \
                                     WHERE session_id = ? \
                                     ORDER BY created_at ASC, checkpoint_id ASC",
                                    [args.session_id.clone().into()],
                                ))
                                .await
                                .map_err(|e| {
                                    CliError::fatal(format!(
                                        "failed to query agent_checkpoint: {e}"
                                    ))
                                })?
                            } else {
                                Vec::new()
                            };
                            let checkpoints = cp_rows
                                .into_iter()
                                .filter_map(|cp| {
                                    Some((
                                        cp.try_get_by::<String, _>("checkpoint_id").ok()?,
                                        cp.try_get_by::<String, _>("tree_oid").ok()?,
                                        cp.try_get_by::<String, _>("scope").ok()?,
                                    ))
                                })
                                .collect();
                            Some(CaptureSessionTarget {
                                kind,
                                provider_session_id,
                                working_dir,
                                checkpoints,
                            })
                        } else {
                            None
                        }
                    }
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    return Err(
                        crate::storage::error::StorageBackendError::UnsupportedBackend {
                            requested: "sqlite".to_string(),
                            detail: "this Libra binary was compiled without `storage-sqlite`"
                                .to_string(),
                        }
                        .into_cli_error(),
                    );
                }
            }
        };

    let records = if let Some(target) = capture_target {
        let cap = TRANSCRIPT_READ_HARD_CAP_BYTES;
        let committed: Vec<_> = target
            .checkpoints
            .iter()
            .filter(|(_, _, scope)| scope == "committed")
            .collect();
        let ordered = if committed.is_empty() {
            target.checkpoints.iter().collect::<Vec<_>>()
        } else {
            committed
        };

        let mut loaded = Vec::with_capacity(ordered.len());
        for (checkpoint_id, tree_oid, _) in ordered {
            match super::checkpoint::load_checkpoint_transcript_bytes_from_storage(
                &repo_path,
                checkpoint_id,
                tree_oid,
                cap,
            ) {
                Ok((bytes, _truncated)) if !bytes.is_empty() => loaded.push(bytes),
                _ => {}
            }
        }

        if loaded.is_empty() {
            Vec::new()
        } else if loaded
            .iter()
            .any(|bytes| is_safe_turn_projection_transcript(bytes))
        {
            // Imported sessions persist one turn per checkpoint as a
            // `safe_turn_projection` line. Merge across all checkpoints in
            // order so repeated coverage revisions overwrite stale versions
            // without duplicating tool calls.
            let mut merged: BTreeMap<(usize, String), _> = BTreeMap::new();
            for bytes in &loaded {
                for turn in normalize_checkpoint_transcript_turns(
                    target.kind,
                    &target.provider_session_id,
                    &target.working_dir,
                    bytes,
                ) {
                    merged.insert((turn.ordinal, turn.logical_turn_key.clone()), turn);
                }
            }
            let turns: Vec<_> = merged.into_values().collect();
            derive_tool_call_records_from_turns(&turns)
        } else if let Some(latest_bytes) = loaded.last() {
            // Live hook captures store cumulative transcripts; parsing the
            // latest non-empty checkpoint yields the full session tool trail
            // without duplicating earlier turns.
            let turns = normalize_checkpoint_transcript_turns(
                target.kind,
                &target.provider_session_id,
                &target.working_dir,
                latest_bytes,
            );
            derive_tool_call_records_from_turns(&turns)
        } else {
            Vec::new()
        }
    } else {
        // Backward compatibility for legacy `AiIntent` sessions stored under
        // `.libra/sessions/agent/<session_id>/`.
        let store = SessionStore::from_storage_path_with_subdir(&repo_path, "agent");
        let session = store.load(&args.session_id).map_err(|_| {
            CliError::fatal(format!(
                "captured agent session '{}' is unknown",
                super::graph::safe_display(&args.session_id)
            ))
            .with_stable_code(StableErrorCode::AgentGraphSessionUnknown)
            .with_hint("run `libra agent session list` and pass its exact session_id.")
        })?;
        derive_tool_call_records(&session)
    };

    if output.is_json() {
        return emit_json_data(
            "agent_session_derive_tool_calls",
            &serde_json::json!({
                "session_id": args.session_id,
                "records": records,
                "count": records.len(),
            }),
            output,
        );
    }
    if output.quiet {
        return Ok(());
    }
    if records.is_empty() {
        println!(
            "(no tool_use events derived from session '{}')",
            args.session_id
        );
        return Ok(());
    }
    println!(
        "Derived {} tool call(s) from '{}':",
        records.len(),
        args.session_id
    );
    println!("{:<24}  {:<14}  success", "tool_name", "action");
    for r in &records {
        println!("{:<24}  {:<14}  {}", r.tool_name, r.action, r.success);
    }
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct SessionRow {
    pub session_id: String,
    pub agent_kind: String,
    pub state: String,
    pub working_dir: String,
    pub started_at: i64,
    pub last_event_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_error_stage: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capture_failed_at: Option<i64>,
}

#[derive(Debug, Serialize)]
struct SessionMutationOutput {
    action: &'static str,
    session_id: String,
    previous_state: String,
    state: String,
    updated: bool,
    stopped_at: Option<i64>,
    last_event_at: i64,
}

#[derive(Debug, Serialize)]
struct TranscriptExtraction {
    output_path: String,
    bytes: u64,
}

/// JSON result emitted only when a transcript extraction was requested.
/// Keep the extraction projection narrow: the derived provider source is an
/// implementation detail and must never become part of the CLI contract.
#[derive(Debug, Serialize)]
struct SessionTranscriptExtractionOutput {
    session: SessionRow,
    extracted_transcript: TranscriptExtraction,
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
fn decode_session_show_text(
    row: &QueryResult,
    column: &str,
    requested_session_id: &str,
) -> CliResult<String> {
    row.try_get_by::<String, _>(column).map_err(|error| {
        CliError::fatal(format!(
            "agent_session.{column} for '{requested_session_id}' could not be decoded as TEXT: {error}; \
             repair the captured session record before retrying"
        ))
    })
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
fn decode_session_show_i64(
    row: &QueryResult,
    column: &str,
    requested_session_id: &str,
) -> CliResult<i64> {
    row.try_get_by::<i64, _>(column).map_err(|error| {
        CliError::fatal(format!(
            "agent_session.{column} for '{requested_session_id}' could not be decoded as INTEGER: {error}; \
             repair the captured session record before retrying"
        ))
    })
}

#[derive(Debug, Clone, Copy)]
enum SessionMutationKind {
    Stop,
    Resume,
}

impl SessionMutationKind {
    fn action(self) -> &'static str {
        match self {
            SessionMutationKind::Stop => "stop",
            SessionMutationKind::Resume => "resume",
        }
    }

    fn json_kind(self) -> &'static str {
        match self {
            SessionMutationKind::Stop => "agent_session_stop",
            SessionMutationKind::Resume => "agent_session_resume",
        }
    }
}

/// Copy a transcript only after deriving and securely opening its
/// provider-native source from durable capture identity.  In particular, do
/// not use a legacy `metadata_json.transcript_path`: it originated in an
/// untrusted hook envelope and is not authority for a later operator command.
fn extract_transcript_from_capture_identity(
    agent_kind: &str,
    session_id: &str,
    working_dir: &str,
    provider_session_id: &str,
    output_path: &str,
) -> CliResult<TranscriptExtraction> {
    let source = match resolve_derived_transcript_source(
        agent_kind,
        session_id,
        working_dir,
        provider_session_id,
    ) {
        Ok(DerivedTranscriptSource::Available(source)) => source,
        Ok(DerivedTranscriptSource::UnsupportedKind) => {
            return Err(CliError::fatal(
                "this captured agent does not have a verified provider transcript source; \
                 extraction currently supports Claude Code sessions",
            ));
        }
        Ok(DerivedTranscriptSource::Unavailable) => {
            return Err(CliError::fatal(
                "no verified provider transcript source is available for this captured session; \
                 the provider may have removed the local transcript",
            ));
        }
        Err(_) => {
            return Err(CliError::fatal(
                "could not securely derive the provider transcript source; verify the \
                 captured working directory and provider session",
            ));
        }
    };
    let mut source_file = source.file.into_rewound_inner().map_err(|_| {
        CliError::fatal(
            "could not read the verified provider transcript source; the provider source may no longer be available",
        )
    })?;
    let output = std::path::PathBuf::from(output_path);
    let output_parent = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(output_parent).map_err(|e| {
        CliError::fatal(format!(
            "failed to create transcript output directory '{}': {e}",
            output_parent.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
    })?;
    // Stage beside the requested destination and publish with no-clobber
    // semantics. Opening the destination with `File::create` would truncate
    // the provider source when the operator supplied that path (or an alias)
    // as the extraction target. A no-clobber publish is also race-safe: an
    // entry materializing after this check cannot be replaced by us.
    let mut output_file = NamedTempFile::new_in(output_parent).map_err(|e| {
        CliError::fatal(format!(
            "failed to stage transcript output in '{}': {e}",
            output_parent.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
    })?;
    // Keep this raw-copy exception inside the same hard read cap as capture
    // ingestion. Reading one byte past the cap makes an oversize source fail
    // rather than silently truncating it; the staged file is dropped without
    // publication on that error path.
    let bytes = std::io::copy(
        &mut Read::by_ref(&mut source_file).take(TRANSCRIPT_READ_HARD_CAP_BYTES.saturating_add(1)),
        &mut output_file,
    )
    .map_err(|e| {
        CliError::fatal(format!(
            "failed to stage verified transcript source for '{}': {e}",
            output.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
    })?;
    if bytes > TRANSCRIPT_READ_HARD_CAP_BYTES {
        return Err(CliError::fatal(format!(
            "verified provider transcript exceeds the {} MiB extraction limit; no output was published",
            TRANSCRIPT_READ_HARD_CAP_BYTES / (1024 * 1024)
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed));
    }
    output_file.flush().map_err(|e| {
        CliError::fatal(format!(
            "failed to flush transcript output '{}': {e}",
            output.display()
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
    })?;
    output_file.persist_noclobber(&output).map_err(|error| {
        if error.error.kind() == std::io::ErrorKind::AlreadyExists {
            CliError::fatal(format!(
                "refusing to overwrite existing transcript output '{}'; choose a new path",
                output.display()
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
        } else {
            CliError::fatal(format!(
                "failed to publish transcript output '{}': {}",
                output.display(),
                error.error
            ))
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
        }
    })?;
    Ok(TranscriptExtraction {
        output_path: output.display().to_string(),
        bytes,
    })
}

#[allow(unused_imports)]
pub(crate) use crate::internal::ai::session::query::{
    CommitAttribution, SESSION_PAGE_COLUMNS, commit_attribution_batch,
};

/// Build the paginated `session list` SQL. Extracted so the EXPLAIN QUERY
/// PLAN tests run the exact production statement against the
/// `idx_agent_session_started_paging` index (never a table SCAN, never a
/// temp B-tree). Placeholder order: `[agent_kind,] [state,] [started_at,
/// started_at, session_id,] limit`. Keyset shape matches the index:
/// `(started_at DESC, session_id ASC)` — see
/// [`super::checkpoint::encode_page_cursor`].
#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
pub(super) fn session_page_sql(with_agent: bool, with_state: bool, with_cursor: bool) -> String {
    let mut sql = String::from(SESSION_PAGE_COLUMNS);
    if with_agent {
        sql.push_str(" AND agent_kind = ?");
    }
    if with_state {
        sql.push_str(" AND state = ?");
    }
    if with_cursor {
        sql.push_str(" AND (started_at < ? OR (started_at = ? AND session_id > ?))");
    }
    sql.push_str(" ORDER BY started_at DESC, session_id ASC LIMIT ?");
    sql
}

/// One page of `session list` output. The JSON `data` payload carries the
/// rows under `sessions` (per-row schema unchanged from the
/// pre-pagination output) plus `next_cursor` — the opaque `--cursor`
/// token for the next page, `null` once the listing is exhausted.
#[derive(Debug, Serialize)]
pub struct SessionListPage {
    pub schema_version: u32,
    pub sessions: Vec<SessionRow>,
    pub next_cursor: Option<String>,
}

/// Shared session-show query payload used by both `libra agent session show`
/// and MCP `libra_trace_session_show` (GC-02).
pub struct SessionShowData {
    pub session: SessionRow,
    provider_session_id: String,
    #[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
    terminal_capture: Option<CaptureTerminalDiagnostic>,
    #[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
    summary: Option<SessionSummaryView>,
    #[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
    commit_links: Option<SessionCommitLinks>,
}

impl SessionShowData {
    /// Serialize the exact `data` payload emitted by `libra --json agent session show`.
    pub fn to_json_value(&self) -> CliResult<serde_json::Value> {
        if self.terminal_capture.is_some() {
            serde_json::to_value(SessionShowOutput {
                session: &self.session,
                terminal_capture: self.terminal_capture.as_ref(),
                summary: self.summary.as_ref(),
                commit_links: self.commit_links.as_ref(),
            })
            .map_err(|e| CliError::fatal(format!("failed to serialize agent_session: {e}")))
        } else {
            serde_json::to_value(&self.session)
                .map_err(|e| CliError::fatal(format!("failed to serialize agent_session: {e}")))
        }
    }
}

#[cfg(feature = "storage-redb")]
pub(super) fn is_capture_store_missing(err: &crate::storage::error::StorageBackendError) -> bool {
    matches!(
        err,
        crate::storage::error::StorageBackendError::NotFound { .. }
            | crate::storage::error::StorageBackendError::Io {
                kind: std::io::ErrorKind::NotFound,
                ..
            }
    )
}

#[cfg(feature = "storage-sqlite")]
pub(super) async fn open_sqlite_capture_for_query(
    storage: &Path,
    readonly_only: bool,
) -> CliResult<sea_orm::DatabaseConnection> {
    match crate::storage::runtime::detect_repo_backend(storage).map_err(CliError::from)? {
        StorageBackendKind::Redb => Err(CliError::internal(
            "open_sqlite_capture_for_query called for Redb repository",
        )),
        StorageBackendKind::Sqlite => {
            if !readonly_only {
                return store::open_current().await.map_err(|error| {
                    CliError::fatal(format!("failed to open the capture database: {error}"))
                });
            }
            match store::open_readonly(storage, store::COMMAND_BUSY_TIMEOUT).await {
                Ok(conn) => Ok(conn),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    let repo_db = storage.join(crate::utils::util::DATABASE);
                    if !repo_db.is_file() {
                        return Err(CliError::fatal(
                            "repository database file does not exist".to_string(),
                        ));
                    }
                    let absolute = std::path::absolute(&repo_db).map_err(|err| {
                        CliError::fatal(format!(
                            "cannot resolve repository database path '{}': {err}",
                            repo_db.display()
                        ))
                    })?;
                    let filename = crate::internal::db::sqlite_filename_for_path(&absolute);
                    let mut options =
                        sea_orm::ConnectOptions::new("sqlite://capture-fallback-readonly");
                    options.max_connections(1);
                    options.sqlx_logging(false);
                    options.map_sqlx_sqlite_pool_opts(crate::internal::db::sqlite_pool_options);
                    options.map_sqlx_sqlite_opts(move |opts| {
                        opts.filename(&filename)
                            .read_only(true)
                            .create_if_missing(false)
                            .busy_timeout(std::time::Duration::from_millis(500))
                    });
                    sea_orm::Database::connect(options).await.map_err(|err| {
                        CliError::fatal(format!(
                            "failed to open repository database read-only: {err}"
                        ))
                    })
                }
                Err(error) => Err(CliError::fatal(format!(
                    "failed to open the capture database: {error}"
                ))),
            }
        }
    }
}

/// Shared keyset-paginated query for `agent session list` and MCP
/// `libra_trace_session_list` (MC-12 / GC-02).
pub async fn query_session_list_page(
    agent: Option<&str>,
    state: Option<&str>,
    limit: Option<u64>,
    cursor: Option<&str>,
    readonly_only: bool,
) -> CliResult<(SessionListPage, Option<String>)> {
    let (limit, clamp_note) = resolve_page_limit(limit);
    // Decode the cursor before touching the database so a malformed value
    // is a pure usage error.
    let cursor = cursor.map(decode_page_cursor).transpose()?;

    let storage =
        crate::utils::util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    let page = match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(CliError::from)?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let _ = readonly_only;
                let capture =
                    match crate::storage::runtime::open_capture_store_read_only(&storage).await {
                        Ok(capture) => capture,
                        Err(err) if is_capture_store_missing(&err) => {
                            return Ok((
                                SessionListPage {
                                    schema_version: PAGE_SCHEMA_VERSION,
                                    sessions: Vec::new(),
                                    next_cursor: None,
                                },
                                clamp_note,
                            ));
                        }
                        Err(err) => return Err(CliError::from(err)),
                    };
                let normalized_agent = agent.map(|agent| match AgentKind::from_cli_slug(agent) {
                    Some(kind) => kind.as_db_str().to_string(),
                    None => agent.to_string(),
                });
                let rows = capture
                    .list_sessions_page(
                        normalized_agent.as_deref(),
                        state,
                        cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
                        limit as usize + 1,
                    )
                    .await
                    .map_err(CliError::from)?;
                let mut out: Vec<SessionRow> = rows
                    .into_iter()
                    .map(|row| SessionRow {
                        session_id: row.session_id,
                        agent_kind: row.agent_kind.as_str().to_string(),
                        state: row.state.as_str().to_string(),
                        working_dir: row.working_dir,
                        started_at: row.started_at,
                        last_event_at: row.last_event_at,
                        capture_status: None,
                        capture_error_code: None,
                        capture_error_stage: None,
                        capture_failed_at: None,
                    })
                    .collect();
                let next_cursor = if out.len() as u64 > limit {
                    out.truncate(limit as usize);
                    out.last()
                        .map(|row| encode_page_cursor(row.started_at, &row.session_id))
                } else {
                    None
                };
                SessionListPage {
                    schema_version: PAGE_SCHEMA_VERSION,
                    sessions: out,
                    next_cursor,
                }
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (agent, state, limit, cursor, readonly_only);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "redb".to_string(),
                        detail: "this Libra binary was compiled without `storage-redb`".to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let conn = open_sqlite_capture_for_query(&storage, readonly_only).await?;
                let backend = conn.get_database_backend();

                if !table_exists(&conn, "agent_session").await? {
                    return Ok((
                        SessionListPage {
                            schema_version: PAGE_SCHEMA_VERSION,
                            sessions: Vec::new(),
                            next_cursor: None,
                        },
                        clamp_note,
                    ));
                }

                let sql = session_page_sql(agent.is_some(), state.is_some(), cursor.is_some());
                let mut values: Vec<sea_orm::Value> = Vec::new();
                if let Some(agent) = agent {
                    // The CLI accepts hyphenated slugs (`claude-code`) but the database
                    // stores the snake_case `agent_kind` (`claude_code`). Translate to
                    // the storage form so a `--agent claude-code` filter actually
                    // matches rows. Codex review P1 #6.
                    let normalized = match AgentKind::from_cli_slug(agent) {
                        Some(kind) => kind.as_db_str().to_string(),
                        None => agent.to_string(),
                    };
                    values.push(normalized.into());
                }
                if let Some(state) = state {
                    values.push(state.to_string().into());
                }
                if let Some((timestamp, id)) = &cursor {
                    values.push((*timestamp).into());
                    values.push((*timestamp).into());
                    values.push(id.clone().into());
                }
                // Fetch one row beyond the page to learn whether another page exists
                // without a second COUNT query.
                values.push((limit as i64 + 1).into());

                let stmt = Statement::from_sql_and_values(backend, &sql, values);
                let rows = conn
                    .query_all_raw(stmt)
                    .await
                    .map_err(|e| CliError::fatal(format!("failed to query agent_session: {e}")))?;

                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    out.push(SessionRow {
                        session_id: row
                            .try_get_by::<String, _>("session_id")
                            .unwrap_or_default(),
                        agent_kind: row
                            .try_get_by::<String, _>("agent_kind")
                            .unwrap_or_default(),
                        state: row.try_get_by::<String, _>("state").unwrap_or_default(),
                        working_dir: row
                            .try_get_by::<String, _>("working_dir")
                            .unwrap_or_default(),
                        started_at: row.try_get_by::<i64, _>("started_at").unwrap_or_default(),
                        last_event_at: row
                            .try_get_by::<i64, _>("last_event_at")
                            .unwrap_or_default(),
                        capture_status: None,
                        capture_error_code: None,
                        capture_error_stage: None,
                        capture_failed_at: None,
                    });
                }
                let next_cursor = if out.len() as u64 > limit {
                    out.truncate(limit as usize);
                    out.last()
                        .map(|row| encode_page_cursor(row.started_at, &row.session_id))
                } else {
                    None
                };
                SessionListPage {
                    schema_version: PAGE_SCHEMA_VERSION,
                    sessions: out,
                    next_cursor,
                }
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (agent, state, limit, cursor, readonly_only);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "sqlite".to_string(),
                        detail: "this Libra binary was compiled without `storage-sqlite`"
                            .to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
    };
    Ok((page, clamp_note))
}

/// Shared by-id session query for `agent session show` and MCP
/// `libra_trace_session_show` (MC-12 / GC-02). Never reads transcript bodies.
pub async fn query_session_show_data(
    session_id: &str,
    commit_page: u16,
    readonly_only: bool,
) -> CliResult<SessionShowData> {
    let storage =
        crate::utils::util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    match crate::storage::runtime::detect_repo_backend(&storage).map_err(CliError::from)? {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let _ = (commit_page, readonly_only);
                let capture =
                    match crate::storage::runtime::open_capture_store_read_only(&storage).await {
                        Ok(capture) => capture,
                        Err(err) if is_capture_store_missing(&err) => {
                            return Err(CliError::fatal(format!(
                                "no captured session matches id '{session_id}'"
                            ))
                            .with_stable_code(
                                crate::utils::error::StableErrorCode::AgentGraphSessionUnknown,
                            ));
                        }
                        Err(err) => return Err(CliError::from(err)),
                    };
                let rec = capture
                    .get_session(session_id)
                    .await
                    .map_err(CliError::from)?
                    .ok_or_else(|| {
                        CliError::fatal(format!("no captured session matches id '{session_id}'"))
                            .with_stable_code(
                                crate::utils::error::StableErrorCode::AgentGraphSessionUnknown,
                            )
                    })?;
                let capture_diag = capture_diagnostic_from_metadata(&rec.metadata_json);
                let payload = SessionRow {
                    session_id: rec.session_id,
                    agent_kind: rec.agent_kind.as_str().to_string(),
                    state: rec.state.as_str().to_string(),
                    working_dir: rec.working_dir,
                    started_at: rec.started_at,
                    last_event_at: rec.last_event_at,
                    capture_status: capture_diag.status,
                    capture_error_code: capture_diag.error_code,
                    capture_error_stage: capture_diag.error_stage,
                    capture_failed_at: capture_diag.failed_at,
                };
                Ok(SessionShowData {
                    session: payload,
                    provider_session_id: rec.provider_session_id,
                    terminal_capture: None,
                    summary: None,
                    commit_links: None,
                })
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (session_id, commit_page, readonly_only);
                Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "redb".to_string(),
                        detail: "this Libra binary was compiled without `storage-redb`".to_string(),
                    }
                    .into_cli_error(),
                )
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let conn = open_sqlite_capture_for_query(&storage, readonly_only).await?;
                let backend = conn.get_database_backend();

                if !table_exists(&conn, "agent_session").await? {
                    return Err(CliError::fatal(format!(
                        "no captured session matches '{session_id}': agent_session table not yet present (run `libra init`?)"
                    ))
                    .with_stable_code(
                        crate::utils::error::StableErrorCode::AgentGraphSessionUnknown,
                    ));
                }

                let stmt = Statement::from_sql_and_values(
                    backend,
                    format!(
                        "SELECT session_id, agent_kind, provider_session_id, state, working_dir, \
                            started_at, last_event_at, \
                            CASE WHEN agent_kind='codex' AND (typeof(metadata_json) <> 'text' OR \
                                length(CAST(metadata_json AS BLOB)) > {CAPTURE_DIAGNOSTIC_METADATA_CAP_BYTES}) \
                            THEN '{{}}' ELSE COALESCE(metadata_json, '{{}}') END AS metadata_json \
                     FROM agent_session WHERE session_id = ? LIMIT 1"
                    ),
                    [session_id.into()],
                );
                let snapshot = conn.begin().await.map_err(|e| {
                    CliError::fatal(format!("failed to start session diagnostic read: {e}"))
                })?;
                let row = snapshot
                    .query_one_raw(stmt)
                    .await
                    .map_err(|e| CliError::fatal(format!("failed to query agent_session: {e}")))?;
                // Keep the visible lifecycle and terminal/owner view in one read snapshot.
                // A malformed kind is still diagnosed by the existing row decoder below.
                let terminal_capture = if row
                    .as_ref()
                    .and_then(|r| r.try_get_by::<String, _>("agent_kind").ok())
                    .as_deref()
                    == Some("codex")
                {
                    Some(
                        CaptureCatalogStore::terminal_diagnostic_for_session(
                            &snapshot,
                            session_id,
                            chrono::Utc::now().timestamp_millis(),
                        )
                        .await
                        .unwrap_or_else(|_| {
                            CaptureTerminalDiagnostic::unavailable("catalog_unavailable")
                        }),
                    )
                } else {
                    None
                };
                let summary_read = if terminal_capture.is_some() {
                    Some(match crate::utils::util::try_get_storage_path(None) {
                        Ok(storage) => {
                            SessionSummaryRead::prepare(&snapshot, &storage, session_id).await
                        }
                        Err(_) => Err(anyhow::anyhow!("session summary storage is unavailable")),
                    })
                } else {
                    None
                };
                let commit_links = if terminal_capture.is_some() {
                    Some(read_session_commit_links(&snapshot, session_id, commit_page).await)
                } else {
                    None
                };
                snapshot.commit().await.map_err(|e| {
                    CliError::fatal(format!("failed to finish session diagnostic read: {e}"))
                })?;
                let summary = match summary_read {
                    Some(Ok(read)) => Some(read.finish().await),
                    Some(Err(_)) => Some(SessionSummaryView::unavailable()),
                    None => None,
                };
                match row {
                    Some(row) => {
                        let metadata_json =
                            match decode_session_show_text(&row, "metadata_json", session_id) {
                                Ok(value) => value,
                                // The catalog already made malformed Codex metadata explicit.
                                // Keep that unavailable diagnostic visible even for invalid UTF-8.
                                Err(_)
                                    if terminal_capture.as_ref().is_some_and(|d| {
                                        d.reason == "invalid_receipt_metadata"
                                    }) =>
                                {
                                    "{}".to_owned()
                                }
                                Err(error) => return Err(error),
                            };
                        let capture = capture_diagnostic_from_metadata(&metadata_json);
                        let row_session_id =
                            decode_session_show_text(&row, "session_id", session_id)?;
                        let agent_kind = decode_session_show_text(&row, "agent_kind", session_id)?;
                        let provider_session_id =
                            decode_session_show_text(&row, "provider_session_id", session_id)?;
                        let working_dir =
                            decode_session_show_text(&row, "working_dir", session_id)?;
                        let payload = SessionRow {
                            session_id: row_session_id,
                            agent_kind,
                            state: decode_session_show_text(&row, "state", session_id)?,
                            working_dir,
                            started_at: decode_session_show_i64(&row, "started_at", session_id)?,
                            last_event_at: decode_session_show_i64(
                                &row,
                                "last_event_at",
                                session_id,
                            )?,
                            capture_status: capture.status,
                            capture_error_code: capture.error_code,
                            capture_error_stage: capture.error_stage,
                            capture_failed_at: capture.failed_at,
                        };
                        Ok(SessionShowData {
                            session: payload,
                            provider_session_id,
                            terminal_capture,
                            summary,
                            commit_links,
                        })
                    }
                    None => Err(CliError::fatal(format!(
                        "no captured session matches id '{session_id}'"
                    ))
                    .with_stable_code(
                        crate::utils::error::StableErrorCode::AgentGraphSessionUnknown,
                    )),
                }
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (session_id, commit_page, readonly_only);
                Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "sqlite".to_string(),
                        detail: "this Libra binary was compiled without `storage-sqlite`"
                            .to_string(),
                    }
                    .into_cli_error(),
                )
            }
        }
    }
}

async fn list(args: SessionListArgs, output: &OutputConfig) -> CliResult<()> {
    let (page, clamp_note) = query_session_list_page(
        args.agent.as_deref(),
        args.state.as_deref(),
        args.limit,
        args.cursor.as_deref(),
        false,
    )
    .await?;
    if let Some(note) = &clamp_note {
        eprintln!("{note}");
    }
    emit_list(&page, output)
}

async fn show(args: SessionShowArgs, output: &OutputConfig) -> CliResult<()> {
    let data = query_session_show_data(&args.session_id, args.commit_page, false).await?;
    let transcript = if let Some(path) = args.extract_transcript.as_deref() {
        Some(extract_transcript_from_capture_identity(
            &data.session.agent_kind,
            &data.session.session_id,
            &data.session.working_dir,
            &data.provider_session_id,
            path,
        )?)
    } else {
        None
    };
    if output.is_json()
        && let Some(transcript) = transcript
    {
        return emit_json_data(
            "agent_session",
            &SessionTranscriptExtractionOutput {
                session: data.session,
                extracted_transcript: transcript,
            },
            output,
        );
    }
    if output.is_json() && data.terminal_capture.is_some() {
        emit_json_data(
            "agent_session",
            &SessionShowOutput {
                session: &data.session,
                terminal_capture: data.terminal_capture.as_ref(),
                summary: data.summary.as_ref(),
                commit_links: data.commit_links.as_ref(),
            },
            output,
        )?;
    } else {
        emit_one(&data.session, output)?;
        if !output.quiet
            && let Some(summary) = data.summary.as_ref()
        {
            emit_summary(summary);
        }
        if !output.quiet
            && let Some(terminal) = data.terminal_capture
        {
            println!("terminal_state: {}", terminal.status);
            println!("terminal_owner: {}", terminal.owner);
            println!("terminal_reason: {}", terminal.reason);
            println!("terminal_superseded: {}", terminal.superseded);
            if terminal.status == "completed" {
                println!(
                    "terminal_help : receipt completed; inspect checkpoint show/export for thinking availability"
                );
            } else {
                println!(
                    "terminal_help : inspect `libra agent doctor`; repair requires the original worktree/workspace and explicit `--repair`"
                );
            }
        }
        if !output.quiet
            && let Some(links) = &data.commit_links
        {
            println!(
                "commit_links: {} (page {}; evidence completeness unknown)",
                links.links.len(),
                links.page
            );
            for link in &links.links {
                println!("  {} {}", link.hash_kind, link.commit_oid);
            }
            if links.has_more {
                println!("  more: use --commit-page {}", links.page + 1);
            }
            if links.page_limit_reached {
                println!("  page limit reached; additional links are outside this bounded view");
            }
            if links.evidence_state != "available" {
                println!("  link evidence: unavailable for the current scope");
            }
        }
    }
    if let Some(transcript) = transcript
        && !output.quiet
        && !output.is_json()
    {
        println!("transcript     : {}", transcript.output_path);
        println!("transcript_len : {} bytes", transcript.bytes);
    }
    Ok(())
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
#[derive(Serialize)]
struct SessionShowOutput<'a> {
    #[serde(flatten)]
    session: &'a SessionRow,
    #[serde(skip_serializing_if = "Option::is_none")]
    terminal_capture: Option<&'a CaptureTerminalDiagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'a SessionSummaryView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    commit_links: Option<&'a SessionCommitLinks>,
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
#[derive(Serialize)]
struct SessionCommitLink {
    hash_kind: String,
    commit_oid: String,
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
#[derive(Serialize)]
struct SessionCommitLinks {
    page: u16,
    evidence_state: &'static str,
    evidence_completeness: &'static str,
    has_more: bool,
    page_limit_reached: bool,
    links: Vec<SessionCommitLink>,
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
impl SessionCommitLinks {
    fn unavailable(page: u16) -> Self {
        Self {
            page,
            evidence_state: "unavailable",
            evidence_completeness: "unknown",
            has_more: false,
            page_limit_reached: false,
            links: Vec::new(),
        }
    }
}

#[cfg(feature = "storage-sqlite")]
async fn read_session_commit_links<C: ConnectionTrait>(
    conn: &C,
    session_id: &str,
    page: u16,
) -> SessionCommitLinks {
    let Some(worktree_root) = crate::internal::worktree_scope::WorktreeScope::request_scope()
        .map(|request| request.worktree_root)
        .or_else(|| {
            crate::utils::util::try_get_request_paths(None)
                .ok()
                .map(|(_, root, _)| root)
        })
    else {
        return SessionCommitLinks::unavailable(page);
    };
    // Scope and the workspace lease live in the repository database. Session
    // and commit-link rows live on `conn`, which is the capture catalog once
    // those files are separate. A combined connection still resolves both.
    let on_repository = crate::internal::db::connection_has_table(conn, "config_kv")
        .await
        .unwrap_or(false);
    let scope = if on_repository {
        let Ok(scope) =
            crate::internal::ai::capture_scope::CaptureScope::resolve(conn, &worktree_root).await
        else {
            return SessionCommitLinks::unavailable(page);
        };
        if scope
            .assert_workspace_fence_live_for_commit(conn)
            .await
            .is_err()
        {
            return SessionCommitLinks::unavailable(page);
        }
        scope
    } else {
        let Ok(storage) = crate::utils::util::try_get_storage_path(None) else {
            return SessionCommitLinks::unavailable(page);
        };
        match crate::storage::runtime::detect_repo_backend(&storage) {
            Ok(StorageBackendKind::Redb) | Err(_) => return SessionCommitLinks::unavailable(page),
            Ok(StorageBackendKind::Sqlite) => {
                let Ok(repo) =
                    crate::internal::db::open_cached_repository(&crate::utils::path::database())
                        .await
                else {
                    return SessionCommitLinks::unavailable(page);
                };
                let Ok(scope) = crate::internal::ai::capture_scope::CaptureScope::resolve(
                    &repo,
                    &worktree_root,
                )
                .await
                else {
                    return SessionCommitLinks::unavailable(page);
                };
                if scope.assert_workspace_fence_live(&repo).await.is_err() {
                    return SessionCommitLinks::unavailable(page);
                }
                scope
            }
        }
    };
    let mut values = vec![session_id.into()];
    values.extend(scope.sql_values());
    let Ok(owner) = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "SELECT 1 FROM agent_session s WHERE s.session_id = ? AND {}
             AND NOT EXISTS (SELECT 1 FROM agent_import_tombstone t
                             WHERE t.erased_session_id = s.session_id)",
                crate::internal::ai::capture_scope::CaptureScope::matches_existing_sql("s")
            ),
            values.clone(),
        ))
        .await
    else {
        return SessionCommitLinks::unavailable(page);
    };
    if owner.is_none() {
        return SessionCommitLinks::unavailable(page);
    }
    values.push((i64::from(page) - 1).saturating_mul(64).into());
    let Ok(rows) = conn
        .query_all_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            format!(
                "SELECT l.hash_kind, l.commit_oid FROM agent_session_commit l
             JOIN agent_session s ON s.session_id = l.session_id
             WHERE s.session_id = ? AND {}
               AND NOT EXISTS (SELECT 1 FROM agent_import_tombstone t
                               WHERE t.erased_session_id = s.session_id)
             ORDER BY l.hash_kind, l.commit_oid LIMIT 65 OFFSET ?",
                crate::internal::ai::capture_scope::CaptureScope::matches_existing_sql("s")
            ),
            values,
        ))
        .await
    else {
        return SessionCommitLinks::unavailable(page);
    };
    let page_limit_reached = rows.len() > 64 && page == 100;
    let has_more = rows.len() > 64 && !page_limit_reached;
    let mut links = Vec::new();
    for row in rows.into_iter().take(64) {
        let (Ok(hash_kind), Ok(commit_oid)) = (
            row.try_get_by::<String, _>("hash_kind"),
            row.try_get_by::<String, _>("commit_oid"),
        ) else {
            return SessionCommitLinks::unavailable(page);
        };
        links.push(SessionCommitLink {
            hash_kind,
            commit_oid,
        });
    }
    SessionCommitLinks {
        page,
        evidence_state: "available",
        evidence_completeness: "unknown",
        has_more,
        page_limit_reached,
        links,
    }
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
fn emit_summary(summary: &SessionSummaryView) {
    println!("summary_status: {}", summary.status);
    println!("summary_source_status: {}", summary.source_status);
    println!(
        "summary_model: {}",
        summary.model.as_deref().unwrap_or("unknown")
    );
    println!(
        "summary_title: {}",
        summary.title.as_deref().unwrap_or("unknown")
    );
    println!(
        "summary_prompts: {}",
        summary
            .prompt_count
            .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    );
    println!(
        "summary_files: {}",
        summary
            .modified_file_count
            .map_or_else(|| "unknown".to_owned(), |value| value.to_string())
    );
    match &summary.token_usage {
        Some(usage) => println!(
            "summary_tokens: input={} output={} cached={} reasoning={} total={}",
            usage.input_tokens,
            usage.output_tokens,
            usage
                .cached_tokens
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
            usage
                .reasoning_tokens
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
            usage
                .total_tokens
                .map_or_else(|| "unknown".to_owned(), |v| v.to_string())
        ),
        None => println!("summary_tokens: unknown"),
    }
    if let Some(checkpoint) = &summary.as_of_checkpoint {
        println!("summary_checkpoint: {checkpoint}");
    }
}

async fn stop(args: SessionStopArgs, output: &OutputConfig) -> CliResult<()> {
    let storage =
        crate::utils::util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let result = match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(CliError::from)?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let capture = crate::storage::runtime::open_capture_store_read_write(
                    &storage,
                    crate::storage::opener::RedbRepairContext::WriteCommand,
                )
                .await
                .map_err(CliError::from)?;
                mutate_session_state_with_store(
                    capture.as_ref(),
                    &args.session_id,
                    SessionMutationKind::Stop,
                )
                .await?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (args, output);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "redb".to_string(),
                        detail: "this Libra binary was compiled without `storage-redb`".to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let conn = store::open_current().await.map_err(|error| {
                    CliError::fatal(format!("failed to open the capture database: {error}"))
                })?;
                mutate_session_state(&conn, &args.session_id, SessionMutationKind::Stop).await?
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (args, output);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "sqlite".to_string(),
                        detail: "this Libra binary was compiled without `storage-sqlite`"
                            .to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
    };
    emit_session_mutation(&result, output)
}

async fn resume(args: SessionResumeArgs, output: &OutputConfig) -> CliResult<()> {
    let storage =
        crate::utils::util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let result = match crate::storage::runtime::detect_repo_backend(&storage)
        .map_err(CliError::from)?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let capture = crate::storage::runtime::open_capture_store_read_write(
                    &storage,
                    crate::storage::opener::RedbRepairContext::WriteCommand,
                )
                .await
                .map_err(CliError::from)?;
                mutate_session_state_with_store(
                    capture.as_ref(),
                    &args.session_id,
                    SessionMutationKind::Resume,
                )
                .await?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (args, output);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "redb".to_string(),
                        detail: "this Libra binary was compiled without `storage-redb`".to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let conn = store::open_current().await.map_err(|error| {
                    CliError::fatal(format!("failed to open the capture database: {error}"))
                })?;
                mutate_session_state(&conn, &args.session_id, SessionMutationKind::Resume).await?
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (args, output);
                return Err(
                    crate::storage::error::StorageBackendError::UnsupportedBackend {
                        requested: "sqlite".to_string(),
                        detail: "this Libra binary was compiled without `storage-sqlite`"
                            .to_string(),
                    }
                    .into_cli_error(),
                );
            }
        }
    };
    emit_session_mutation(&result, output)
}

#[cfg(feature = "storage-redb")]
async fn mutate_session_state_with_store(
    capture: &dyn crate::storage::CaptureStore,
    session_id: &str,
    kind: SessionMutationKind,
) -> CliResult<SessionMutationOutput> {
    use crate::storage::capture_store::{CaptureScopeState, CaptureSessionState};

    let mut rec = capture
        .get_session(session_id)
        .await
        .map_err(CliError::from)?
        .ok_or_else(|| {
            CliError::fatal(format!("no captured session matches id '{session_id}'"))
                .with_stable_code(crate::utils::error::StableErrorCode::AgentGraphSessionUnknown)
        })?;

    if rec.state == CaptureSessionState::Quarantined {
        return Err(CliError::fatal(format!(
            "cannot {} captured session '{session_id}' because it is quarantined; inspect the capture state before mutating it",
            kind.action()
        )));
    }

    let current_state = rec.state.as_str().to_string();
    match kind {
        SessionMutationKind::Stop if rec.state == CaptureSessionState::Stopped => {
            return Ok(SessionMutationOutput {
                action: kind.action(),
                session_id: session_id.to_string(),
                previous_state: current_state.clone(),
                state: current_state,
                updated: false,
                stopped_at: rec.stopped_at,
                last_event_at: rec.last_event_at,
            });
        }
        SessionMutationKind::Resume if rec.state == CaptureSessionState::Active => {
            return Ok(SessionMutationOutput {
                action: kind.action(),
                session_id: session_id.to_string(),
                previous_state: current_state.clone(),
                state: current_state,
                updated: false,
                stopped_at: rec.stopped_at,
                last_event_at: rec.last_event_at,
            });
        }
        SessionMutationKind::Resume if rec.state != CaptureSessionState::Stopped => {
            return Err(CliError::fatal(format!(
                "cannot resume captured session '{session_id}' from state '{current_state}'; only stopped sessions can be resumed"
            )));
        }
        _ => {}
    }

    if rec.scope_state == CaptureScopeState::LegacyUnknown {
        return Err(CliError::fatal(format!(
            "session '{session_id}' predates workspace scoping and is excluded from new \
             writes; adopt it first with `libra worktree doctor <workspace-id> \
             --adopt-capture-session {session_id} --confirm`"
        )));
    }
    if rec.scope_state == CaptureScopeState::Scoped {
        let row_worktree = rec.worktree_id.as_deref().unwrap_or_default();
        let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
        let current_worktree = scope.worktree_id().unwrap_or_default();
        if row_worktree != current_worktree {
            return Err(CliError::fatal(format!(
                "session '{session_id}' is owned by another worktree scope ('{row_worktree}'); \
                 run this from that worktree, or inspect with `libra worktree doctor`"
            )));
        }
    }

    let now = chrono::Utc::now().timestamp();
    let (new_state, new_stopped_at) = match kind {
        SessionMutationKind::Stop => (CaptureSessionState::Stopped, Some(now)),
        SessionMutationKind::Resume => (CaptureSessionState::Active, None),
    };
    rec.state = new_state;
    rec.last_event_at = now;
    rec.stopped_at = new_stopped_at;
    rec.sync_revision = rec.sync_revision.saturating_add(1);
    capture.upsert_session(&rec).await.map_err(CliError::from)?;

    Ok(SessionMutationOutput {
        action: kind.action(),
        session_id: session_id.to_string(),
        previous_state: current_state,
        state: new_state.as_str().to_string(),
        updated: true,
        stopped_at: new_stopped_at,
        last_event_at: now,
    })
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
async fn mutate_session_state(
    conn: &(impl ConnectionTrait + ?Sized),
    session_id: &str,
    kind: SessionMutationKind,
) -> CliResult<SessionMutationOutput> {
    let backend = conn.get_database_backend();
    if !table_exists(conn, "agent_session").await? {
        return Err(CliError::fatal(format!(
            "no captured session matches '{session_id}': agent_session table not yet present (run `libra init`?)"
        ))
        .with_stable_code(crate::utils::error::StableErrorCode::AgentGraphSessionUnknown));
    }

    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT state, stopped_at, last_event_at, scope_state, worktree_id \
             FROM agent_session WHERE session_id = ? LIMIT 1",
            [session_id.into()],
        ))
        .await
        .map_err(|e| CliError::fatal(format!("failed to query agent_session: {e}")))?
        .ok_or_else(|| {
            CliError::fatal(format!("no captured session matches id '{session_id}'"))
                .with_stable_code(crate::utils::error::StableErrorCode::AgentGraphSessionUnknown)
        })?;

    let current_state = row.try_get_by::<String, _>("state").map_err(|e| {
        CliError::fatal(format!(
            "agent_session.state for '{session_id}' could not be decoded as TEXT: {e}"
        ))
    })?;
    let current_stopped_at = row
        .try_get_by::<Option<i64>, _>("stopped_at")
        .map_err(|e| {
            CliError::fatal(format!(
                "agent_session.stopped_at for '{session_id}' could not be decoded as INTEGER: {e}"
            ))
        })?;
    let current_last_event_at = row.try_get_by::<i64, _>("last_event_at").map_err(|e| {
        CliError::fatal(format!(
            "agent_session.last_event_at for '{session_id}' could not be decoded as INTEGER: {e}"
        ))
    })?;

    if current_state == "quarantined" {
        return Err(CliError::fatal(format!(
            "cannot {} captured session '{session_id}' because it is quarantined; inspect the capture state before mutating it",
            kind.action()
        )));
    }

    match kind {
        SessionMutationKind::Stop if current_state == "stopped" => {
            return Ok(SessionMutationOutput {
                action: kind.action(),
                session_id: session_id.to_string(),
                previous_state: current_state.clone(),
                state: current_state,
                updated: false,
                stopped_at: current_stopped_at,
                last_event_at: current_last_event_at,
            });
        }
        SessionMutationKind::Resume if current_state == "active" => {
            return Ok(SessionMutationOutput {
                action: kind.action(),
                session_id: session_id.to_string(),
                previous_state: current_state.clone(),
                state: current_state,
                updated: false,
                stopped_at: current_stopped_at,
                last_event_at: current_last_event_at,
            });
        }
        SessionMutationKind::Resume if current_state != "stopped" => {
            return Err(CliError::fatal(format!(
                "cannot resume captured session '{session_id}' from state '{current_state}'; only stopped sessions can be resumed"
            )));
        }
        _ => {}
    }

    // §C.4.1.1: lifecycle mutations carry the WRITER's scope. A row another
    // worktree's scope owns is refused (a cross-scope stop would make the
    // foreign session eligible for `agent clean --gc` retention and bump its
    // replication revision), and `legacy_unknown` rows are excluded from
    // every new write until explicitly adopted — the same rule the capture
    // writers enforce.
    let scope_state = row
        .try_get_by::<Option<String>, _>("scope_state")
        .unwrap_or(None);
    if scope_state.as_deref() == Some("legacy_unknown") {
        return Err(CliError::fatal(format!(
            "session '{session_id}' predates workspace scoping and is excluded from new \
             writes; adopt it first with `libra worktree doctor <workspace-id> \
             --adopt-capture-session {session_id} --confirm`"
        )));
    }
    if scope_state.as_deref() == Some("scoped") {
        let row_worktree = row
            .try_get_by::<Option<String>, _>("worktree_id")
            .unwrap_or(None)
            .unwrap_or_default();
        let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
        let current_worktree = scope.worktree_id().unwrap_or_default().to_string();
        if row_worktree != current_worktree {
            return Err(CliError::fatal(format!(
                "session '{session_id}' is owned by another worktree scope ('{row_worktree}'); \
                 run this from that worktree, or inspect with `libra worktree doctor`"
            )));
        }
    }
    let now = chrono::Utc::now().timestamp();
    let (new_state, new_stopped_at) = match kind {
        SessionMutationKind::Stop => ("stopped", Some(now)),
        SessionMutationKind::Resume => ("active", None),
    };
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "UPDATE agent_session \
         SET state = ?, last_event_at = ?, stopped_at = ?, \
             sync_revision = sync_revision + 1 \
         WHERE session_id = ?",
        vec![
            new_state.into(),
            now.into(),
            new_stopped_at.into(),
            session_id.to_string().into(),
        ],
    ))
    .await
    .map_err(|e| {
        CliError::fatal(format!(
            "failed to update agent_session state for '{session_id}': {e}"
        ))
    })?;

    Ok(SessionMutationOutput {
        action: kind.action(),
        session_id: session_id.to_string(),
        previous_state: current_state,
        state: new_state.to_string(),
        updated: true,
        stopped_at: new_stopped_at,
        last_event_at: now,
    })
}

fn emit_session_mutation(result: &SessionMutationOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        let kind = match result.action {
            "stop" => SessionMutationKind::Stop,
            "resume" => SessionMutationKind::Resume,
            _ => SessionMutationKind::Stop,
        };
        return emit_json_data(kind.json_kind(), result, output);
    }
    if output.quiet {
        return Ok(());
    }
    if result.updated {
        println!(
            "session '{}' {}: {} -> {}",
            result.session_id, result.action, result.previous_state, result.state
        );
    } else {
        println!("session '{}' already {}", result.session_id, result.state);
    }
    Ok(())
}

fn emit_list(page: &SessionListPage, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("agent_sessions", page, output);
    }
    if output.quiet {
        return Ok(());
    }
    if page.sessions.is_empty() {
        println!("(no captured sessions)");
        return Ok(());
    }
    for line in format_session_list_human(page) {
        println!("{line}");
    }
    Ok(())
}

fn format_session_list_human(page: &SessionListPage) -> Vec<String> {
    format_session_list_human_at(page, chrono::Local::now().timestamp())
}

fn format_session_list_human_at(page: &SessionListPage, now: i64) -> Vec<String> {
    let started_at_values: Vec<String> = page
        .sessions
        .iter()
        .map(|row| text::relative_date_at(now, row.started_at))
        .collect();
    let (session_id_width, agent_kind_width, state_width, started_at_width) =
        session_list_column_widths(&page.sessions, &started_at_values);
    let mut lines =
        Vec::with_capacity(page.sessions.len() + usize::from(page.next_cursor.is_some()) + 1);
    lines.push(format!(
        "{:<session_id_width$}  {:<agent_kind_width$}  {:<state_width$}  {:<started_at_width$}",
        "session_id", "agent_kind", "state", "started_at"
    ));
    for (r, started_at) in page.sessions.iter().zip(started_at_values.iter()) {
        lines.push(format!(
            "{:<session_id_width$}  {:<agent_kind_width$}  {:<state_width$}  {:<started_at_width$}",
            r.session_id, r.agent_kind, r.state, started_at
        ));
    }
    if let Some(cursor) = &page.next_cursor {
        lines.push(format!(
            "(more rows available — next page: --cursor {cursor})"
        ));
    }
    lines
}

fn session_list_column_widths(
    rows: &[SessionRow],
    started_at_values: &[String],
) -> (usize, usize, usize, usize) {
    let session_id_width = rows
        .iter()
        .map(|row| row.session_id.len())
        .chain(std::iter::once("session_id".len()))
        .max()
        .unwrap_or("session_id".len())
        .max(37);
    let agent_kind_width = rows
        .iter()
        .map(|row| row.agent_kind.len())
        .chain(std::iter::once("agent_kind".len()))
        .max()
        .unwrap_or("agent_kind".len())
        .max(14);
    let state_width = rows
        .iter()
        .map(|row| row.state.len())
        .chain(std::iter::once("state".len()))
        .max()
        .unwrap_or("state".len())
        .max(10);
    let started_at_width = started_at_values
        .iter()
        .map(String::len)
        .chain(std::iter::once("started_at".len()))
        .max()
        .unwrap_or("started_at".len())
        .max(20);
    (
        session_id_width,
        agent_kind_width,
        state_width,
        started_at_width,
    )
}

fn emit_one(row: &SessionRow, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("agent_session", row, output);
    }
    if output.quiet {
        return Ok(());
    }
    println!("session_id    : {}", row.session_id);
    println!("agent_kind    : {}", row.agent_kind);
    println!("state         : {}", row.state);
    println!("working_dir   : {}", row.working_dir);
    println!("started_at    : {}", row.started_at);
    println!("last_event_at : {}", row.last_event_at);
    if let Some(status) = row.capture_status.as_deref() {
        println!("capture_status: {status}");
        if let Some(code) = row.capture_error_code.as_deref() {
            println!("capture_error : {code}");
        }
        if let Some(stage) = row.capture_error_stage.as_deref() {
            println!("capture_stage : {stage}");
        }
        if let Some(failed_at) = row.capture_failed_at {
            println!("capture_failed: {failed_at}");
        }
        println!(
            "capture_retry : next Codex Stop or `libra agent import --session <id> --agent codex --yes`"
        );
    }
    Ok(())
}

#[derive(Debug, Default)]
struct CaptureDiagnostic {
    status: Option<String>,
    error_code: Option<String>,
    error_stage: Option<String>,
    failed_at: Option<i64>,
}

fn capture_diagnostic_from_metadata(metadata_json: &str) -> CaptureDiagnostic {
    let Ok(metadata) = serde_json::from_str::<serde_json::Value>(metadata_json) else {
        return CaptureDiagnostic::default();
    };
    CaptureDiagnostic {
        status: metadata
            .get("capture_status")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        error_code: metadata
            .get("capture_error_code")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        error_stage: metadata
            .get("capture_error_stage")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        failed_at: metadata
            .get("capture_failed_at")
            .and_then(serde_json::Value::as_i64),
    }
}

#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
async fn table_exists(conn: &(impl ConnectionTrait + ?Sized), name: &str) -> CliResult<bool> {
    let backend = conn.get_database_backend();
    let stmt = Statement::from_sql_and_values(
        backend,
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ? LIMIT 1",
        [name.into()],
    );
    conn.query_one_raw(stmt)
        .await
        .map(|row| row.is_some())
        .map_err(|e| CliError::fatal(format!("failed to query sqlite_master: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHomeGuard {
        prior: Option<std::ffi::OsString>,
    }

    impl TestHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            let prior = std::env::var_os("LIBRA_TEST_HOME");
            // SAFETY: test-only process environment mutation, restored by
            // Drop; the test holds the named serial env lane.
            unsafe { std::env::set_var("LIBRA_TEST_HOME", path) };
            Self { prior }
        }
    }

    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            // SAFETY: paired with `set`; restore the ambient value before
            // releasing the serial env lane.
            unsafe {
                match &self.prior {
                    Some(value) => std::env::set_var("LIBRA_TEST_HOME", value),
                    None => std::env::remove_var("LIBRA_TEST_HOME"),
                }
            }
        }
    }

    /// §C.4.1.1 fail-closed witness (W4 review): lifecycle mutations refuse
    /// (a) `legacy_unknown` rows — excluded from every new write until
    /// explicitly adopted — and (b) rows another worktree scope owns. Both
    /// name the way out.
    #[tokio::test]
    #[serial_test::serial]
    async fn stop_refuses_legacy_and_foreign_scope_rows() {
        use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};

        let db = Database::connect("sqlite::memory:").await.expect("connect");
        db.execute_raw(Statement::from_string(
            DbBackend::Sqlite,
            "CREATE TABLE agent_session (
                session_id TEXT PRIMARY KEY,
                agent_kind TEXT NOT NULL,
                provider_session_id TEXT NOT NULL,
                state TEXT NOT NULL,
                working_dir TEXT NOT NULL,
                worktree_id TEXT,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                started_at INTEGER NOT NULL DEFAULT 0,
                last_event_at INTEGER NOT NULL DEFAULT 0,
                stopped_at INTEGER,
                schema_version INTEGER NOT NULL DEFAULT 1,
                sync_revision INTEGER NOT NULL DEFAULT 0,
                scope_state TEXT
            )",
        ))
        .await
        .expect("create table");
        for (id, scope_state, worktree) in [
            ("legacy-1", "legacy_unknown", ""),
            ("foreign-1", "scoped", "wt-other"),
        ] {
            db.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, \
                 state, working_dir, worktree_id, scope_state) VALUES (?, 'claude_code', ?, \
                 'active', '/tmp', ?, ?)",
                [id.into(), id.into(), worktree.into(), scope_state.into()],
            ))
            .await
            .expect("seed row");
        }

        let legacy = mutate_session_state(&db, "legacy-1", SessionMutationKind::Stop)
            .await
            .expect_err("legacy rows are excluded from new writes");
        assert!(
            legacy.to_string().contains("adopt"),
            "the refusal names the adoption path: {legacy}"
        );

        let foreign = mutate_session_state(&db, "foreign-1", SessionMutationKind::Stop)
            .await
            .expect_err("another scope's row is not this worktree's to stop");
        assert!(
            foreign.to_string().contains("another worktree scope"),
            "the refusal says whose it is: {foreign}"
        );
    }

    #[test]
    fn session_list_human_output_aligns_after_long_session_id() {
        let now = 1_700_000_000;
        let page = SessionListPage {
            schema_version: PAGE_SCHEMA_VERSION,
            sessions: vec![
                SessionRow {
                    session_id: format!("claude__{}", "x".repeat(80)),
                    agent_kind: "claude_code".to_string(),
                    state: "active".to_string(),
                    working_dir: "/tmp/repo".to_string(),
                    started_at: now - 2 * 3_600,
                    last_event_at: 1_700_000_100,
                    capture_status: None,
                    capture_error_code: None,
                    capture_error_stage: None,
                    capture_failed_at: None,
                },
                SessionRow {
                    session_id: "short-session".to_string(),
                    agent_kind: "codex".to_string(),
                    state: "stopped".to_string(),
                    working_dir: "/tmp/repo".to_string(),
                    started_at: now - 20 * 86_400,
                    last_event_at: 1_700_000_110,
                    capture_status: None,
                    capture_error_code: None,
                    capture_error_stage: None,
                    capture_failed_at: None,
                },
            ],
            next_cursor: Some("v1:1700000010:short-session".to_string()),
        };

        let lines = format_session_list_human_at(&page, now);
        let header = &lines[0];
        let first_row = &lines[1];
        let second_row = &lines[2];

        let agent_col = header.find("agent_kind").unwrap();
        let state_col = header.find("state").unwrap();
        let started_col = header.find("started_at").unwrap();

        assert_eq!(first_row.find("claude_code").unwrap(), agent_col);
        assert_eq!(second_row.find("codex").unwrap(), agent_col);
        assert_eq!(first_row.find("active").unwrap(), state_col);
        assert_eq!(second_row.find("stopped").unwrap(), state_col);
        assert_eq!(first_row.find("2 hours ago").unwrap(), started_col);
        assert_eq!(second_row.find("3 weeks ago").unwrap(), started_col);
        assert_eq!(
            lines.last().unwrap(),
            "(more rows available — next page: --cursor v1:1700000010:short-session)"
        );
    }

    use sea_orm::{ConnectOptions, Database, DatabaseConnection, ExecResult};
    use tempfile::TempDir;

    use crate::internal::{
        db::{ensure_ai_runtime_contract_schema, migration::run_builtin_migrations},
        worktree_scope::{RequestScope, with_request_scope},
    };

    const LEGACY_BOOTSTRAP_SQL: &str = include_str!("../../../sql/sqlite_20260309_init.sql");

    /// Fresh-DB fixture mirroring the hook runtime / cloud-restore tests.
    /// `repo_path` is rooted at `<tempdir>/.libra/` so `objects/` and
    /// `libra.db` co-locate the way production does.
    async fn fresh_repo() -> (TempDir, DatabaseConnection, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().join(".libra");
        std::fs::create_dir(&repo_path).unwrap();
        let db_path = repo_path.join(crate::utils::util::DATABASE);
        std::fs::File::create(&db_path).unwrap();
        let url = format!("sqlite://{}", db_path.display());
        let mut opts = ConnectOptions::new(url);
        opts.sqlx_logging(false);
        let conn = Database::connect(opts).await.unwrap();
        let backend = conn.get_database_backend();
        for raw in LEGACY_BOOTSTRAP_SQL.split(';') {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let _: ExecResult = conn
                .execute_raw(Statement::from_string(backend, trimmed.to_string()))
                .await
                .unwrap_or_else(|e| panic!("legacy bootstrap stmt failed: {trimmed}\n{e}"));
        }
        ensure_ai_runtime_contract_schema(&conn).await.unwrap();
        run_builtin_migrations(&conn).await.unwrap();
        (dir, conn, repo_path)
    }

    async fn insert_agent_session_fixture(
        conn: &DatabaseConnection,
        session_id: &str,
        state: &str,
        stopped_at: Option<i64>,
    ) {
        insert_agent_session_fixture_with_metadata(conn, session_id, state, stopped_at, "{}").await;
    }

    async fn insert_agent_session_fixture_with_metadata(
        conn: &DatabaseConnection,
        session_id: &str,
        state: &str,
        stopped_at: Option<i64>,
        metadata_json: &str,
    ) {
        let worktree_id = crate::internal::worktree_scope::WorktreeScope::for_request()
            .storage_key()
            .to_string();
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            // scope_state='scoped' + the ambient worktree models a MODERN
            // capture: the lifecycle gate excludes legacy_unknown rows from
            // every new write (its own test covers that refusal), and this
            // fixture stays valid when the suite runs from a linked worktree.
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at, stopped_at,
                scope_state, repo_id, worktree_id, workspace_id, workspace_fence
             ) VALUES (?, 'claude_code', ?, ?, '/tmp/repo', ?, '{}', 1700000000, \
                       1700000100, ?, 'scoped', 'test-repo', ?, 'ws-test', 1)",
            vec![
                session_id.to_string().into(),
                format!("{session_id}-provider").into(),
                state.to_string().into(),
                metadata_json.to_string().into(),
                stopped_at.into(),
                worktree_id.into(),
            ],
        ))
        .await
        .unwrap();
    }

    async fn read_agent_session_state(
        conn: &DatabaseConnection,
        session_id: &str,
    ) -> (String, Option<i64>, i64) {
        let backend = conn.get_database_backend();
        let row = conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                "SELECT state, stopped_at, last_event_at \
                 FROM agent_session WHERE session_id = ? LIMIT 1",
                [session_id.into()],
            ))
            .await
            .unwrap()
            .unwrap();
        (
            row.try_get_by::<String, _>("state").unwrap(),
            row.try_get_by::<Option<i64>, _>("stopped_at").unwrap(),
            row.try_get_by::<i64, _>("last_event_at").unwrap(),
        )
    }

    #[tokio::test]
    async fn agent_session_stop_marks_active_session_stopped() {
        let (dir, conn, _repo_path) = fresh_repo().await;
        let request_scope = RequestScope::resolve(dir.path().to_path_buf())
            .expect("fresh repository should resolve its request scope");

        with_request_scope(Some(request_scope), async {
            insert_agent_session_fixture(&conn, "claude__stop-active", "active", None).await;

            let result =
                mutate_session_state(&conn, "claude__stop-active", SessionMutationKind::Stop)
                    .await
                    .unwrap();

            assert_eq!(result.action, "stop");
            assert!(result.updated);
            assert_eq!(result.previous_state, "active");
            assert_eq!(result.state, "stopped");
            assert_eq!(result.stopped_at, Some(result.last_event_at));

            let (state, stopped_at, last_event_at) =
                read_agent_session_state(&conn, "claude__stop-active").await;
            assert_eq!(state, "stopped");
            assert_eq!(stopped_at, result.stopped_at);
            assert_eq!(last_event_at, result.last_event_at);
        })
        .await;
    }

    #[tokio::test]
    async fn agent_session_resume_marks_stopped_session_active() {
        let (dir, conn, _repo_path) = fresh_repo().await;
        let request_scope = RequestScope::resolve(dir.path().to_path_buf())
            .expect("fresh repository should resolve its request scope");

        with_request_scope(Some(request_scope), async {
            insert_agent_session_fixture(
                &conn,
                "claude__resume-stopped",
                "stopped",
                Some(1_700_000_100),
            )
            .await;

            let result =
                mutate_session_state(&conn, "claude__resume-stopped", SessionMutationKind::Resume)
                    .await
                    .unwrap();

            assert_eq!(result.action, "resume");
            assert!(result.updated);
            assert_eq!(result.previous_state, "stopped");
            assert_eq!(result.state, "active");
            assert_eq!(result.stopped_at, None);

            let (state, stopped_at, last_event_at) =
                read_agent_session_state(&conn, "claude__resume-stopped").await;
            assert_eq!(state, "active");
            assert_eq!(stopped_at, None);
            assert_eq!(last_event_at, result.last_event_at);
        })
        .await;
    }

    #[tokio::test]
    async fn agent_session_resume_rejects_non_stopped_session_states() {
        let (dir, conn, _repo_path) = fresh_repo().await;
        let request_scope = RequestScope::resolve(dir.path().to_path_buf())
            .expect("fresh repository should resolve its request scope");

        with_request_scope(Some(request_scope), async {
            insert_agent_session_fixture(&conn, "claude__resume-condensed", "condensed", None)
                .await;

            let err = mutate_session_state(
                &conn,
                "claude__resume-condensed",
                SessionMutationKind::Resume,
            )
            .await
            .unwrap_err();

            assert!(
                err.to_string()
                    .contains("only stopped sessions can be resumed"),
                "{err}"
            );
        })
        .await;
    }

    #[test]
    #[serial_test::serial(env)]
    fn agent_session_extract_transcript_copies_derived_claude_source_ignoring_metadata_pointer() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let _home = TestHomeGuard::set(&home);
        let working_dir = dir.path().join("workspace");
        std::fs::create_dir(&working_dir).unwrap();
        let source_dir = crate::internal::ai::observed_agents::claude_session_dir(&working_dir)
            .expect("LIBRA_TEST_HOME provides a Claude session directory");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = source_dir.join("provider-session.jsonl");
        let output = dir.path().join("nested").join("copy.jsonl");
        std::fs::write(&source, "{\"type\":\"message\"}\n").unwrap();
        let forged_pointer = dir.path().join("unrelated.jsonl");
        std::fs::write(&forged_pointer, "{\"type\":\"forged\"}\n").unwrap();

        let result = extract_transcript_from_capture_identity(
            "claude_code",
            "claude__provider-session",
            working_dir.to_string_lossy().as_ref(),
            "provider-session",
            output.to_string_lossy().as_ref(),
        )
        .unwrap();

        assert_eq!(result.bytes, 19);
        assert_eq!(result.output_path, output.display().to_string());
        assert_eq!(
            std::fs::read_to_string(output).unwrap(),
            "{\"type\":\"message\"}\n"
        );
        assert_eq!(
            std::fs::read_to_string(forged_pointer).unwrap(),
            "{\"type\":\"forged\"}\n",
            "a legacy metadata pointer must never supply extraction bytes"
        );

        let oversized_source = source_dir.join("oversized-provider-session.jsonl");
        std::fs::write(&oversized_source, b"x").unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversized_source)
            .unwrap()
            .set_len(TRANSCRIPT_READ_HARD_CAP_BYTES.saturating_add(1))
            .unwrap();
        let oversized_output = dir.path().join("oversized-copy.jsonl");
        let error = extract_transcript_from_capture_identity(
            "claude_code",
            "claude__oversized-provider-session",
            working_dir.to_string_lossy().as_ref(),
            "oversized-provider-session",
            oversized_output.to_string_lossy().as_ref(),
        )
        .expect_err("oversized extraction must be rejected");
        assert!(
            error.to_string().contains("16 MiB extraction limit"),
            "oversize error must explain the bounded extraction contract: {error}"
        );
        assert!(
            !oversized_output.exists(),
            "oversized extraction must not publish a partial output"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn agent_session_extract_transcript_refuses_existing_source_aliases_without_mutation() {
        let dir = tempfile::tempdir().expect("create extraction fixture directory");
        let home = dir.path().join("home");
        std::fs::create_dir(&home).expect("create extraction fixture home");
        let _home = TestHomeGuard::set(&home);
        let working_dir = dir.path().join("workspace");
        std::fs::create_dir(&working_dir).expect("create extraction fixture workspace");
        let source_dir = crate::internal::ai::observed_agents::claude_session_dir(&working_dir)
            .expect("LIBRA_TEST_HOME provides a Claude session directory");
        std::fs::create_dir_all(&source_dir).expect("create Claude source directory");
        let source = source_dir.join("provider-session.jsonl");
        let source_bytes = b"{\"type\":\"message\"}\n";
        std::fs::write(&source, source_bytes).expect("write provider source");
        let hard_link = dir.path().join("source-hard-link.jsonl");
        std::fs::hard_link(&source, &hard_link).expect("create source hard link");
        let symlink = dir.path().join("source-symlink.jsonl");
        std::os::unix::fs::symlink(&source, &symlink).expect("create source symlink");

        for output in [&source, &hard_link, &symlink] {
            let error = extract_transcript_from_capture_identity(
                "claude_code",
                "claude__provider-session",
                working_dir.to_string_lossy().as_ref(),
                "provider-session",
                output.to_string_lossy().as_ref(),
            )
            .expect_err("existing source alias must never be overwritten");
            assert!(
                error.to_string().contains("refusing to overwrite"),
                "{error}"
            );
            assert_eq!(
                std::fs::read(&source).expect("read preserved provider source"),
                source_bytes,
                "output alias '{}' must not truncate the provider source",
                output.display()
            );
        }
    }
}
