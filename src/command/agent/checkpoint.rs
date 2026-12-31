//! `libra agent checkpoint …` subcommands. V1 ships read-only `list` /
//! `show`; `rewind --apply` restores the worktree. Provider transcript
//! rewinding is intentionally disabled until it has an atomic,
//! identity-checked replacement primitive.

use std::path::{Path, PathBuf};

#[cfg(test)]
use git_internal::internal::object::tree::TreeItem;
use git_internal::{
    hash::ObjectHash,
    internal::object::{
        commit::Commit,
        tree::{Tree, TreeItemMode},
    },
};
#[cfg_attr(not(feature = "storage-sqlite"), allow(unused_imports))]
use sea_orm::{ConnectionTrait, DatabaseConnection, Statement};
use serde::Serialize;

use super::{
    CheckpointListArgs, CheckpointRewindArgs, CheckpointShowArgs, CheckpointSubcommand,
    capture_source::{DerivedTranscriptSource, resolve_derived_transcript_source},
};
#[cfg(feature = "storage-sqlite")]
use crate::internal::ai::capture::store;
use crate::{
    command::load_object,
    storage::StorageBackendKind,
    utils::{
        error::{CliError, CliResult, StableErrorCode, emit_post_envelope_warning},
        object_ext::TreeExt,
        output::{OutputConfig, emit_json_data},
        util,
    },
};

pub async fn execute_safe(cmd: CheckpointSubcommand, output: &OutputConfig) -> CliResult<()> {
    match cmd {
        CheckpointSubcommand::List(args) => list(args, output).await,
        CheckpointSubcommand::Show(args) => show(args, output).await,
        CheckpointSubcommand::Rewind(args) => rewind(args, output).await,
        CheckpointSubcommand::Export(args) => export(args, output).await,
    }
}

#[derive(Debug, Serialize)]
pub struct CheckpointRow {
    pub checkpoint_id: String,
    pub session_id: String,
    pub scope: String,
    /// Nullable in the schema since the `2026050501` follow-up — stays
    /// `Option<String>` end-to-end so JSON consumers can distinguish a
    /// missing parent from an empty string.
    pub parent_commit: Option<String>,
    pub tree_oid: String,
    pub metadata_blob_oid: String,
    pub traces_commit: String,
    pub created_at: i64,
}

/// The deliberately narrow default representation returned by `checkpoint
/// show`.  The catalog row contains object identifiers and the metadata blob
/// can contain provider-derived, redaction, or recovery details; neither is a
/// safe default-display contract.  Keep this as an explicit whitelist rather
/// than serializing a `CheckpointRow` and trying to redact fields afterwards.
#[derive(Debug, Serialize)]
pub struct CheckpointShowSummary {
    pub checkpoint_id: String,
    pub scope: CheckpointShowScope,
    pub created_at: i64,
    pub parent_snapshot_recorded: bool,
}

#[cfg(test)]
use crate::internal::ai::checkpoint_reader::resolve_checkpoint_input_spec_from_storage;
#[cfg(test)]
use crate::internal::ai::checkpoint_reader::{
    CHECKPOINT_BODY_READS, CHECKPOINT_ORDINARY_MAX_DEPTH, CHECKPOINT_ORDINARY_MAX_FILES,
    CHECKPOINT_ORDINARY_MAX_PATH_BYTES, CHECKPOINT_ORDINARY_MAX_TREES, CheckpointTraversalLimits,
    checkpoint_plain_files_with_limits, read_tree_object_with_cap,
};
use crate::internal::ai::checkpoint_reader::{
    checkpoint_plain_files, checkpoint_plain_manifest, checkpoint_transcript_oids,
    read_checkpoint_object_bounded, read_tree_object, reasoning_artifact_metadata,
    reasoning_artifact_tree_oids, reject_artifact_alias, subtree, tree_entry,
};

fn checkpoint_scoped_reader_error(
    checkpoint_id: &str,
    error: crate::internal::ai::checkpoint_reader::CheckpointReaderError,
) -> CliError {
    use crate::internal::ai::checkpoint_reader::CheckpointReaderError;

    match error {
        CheckpointReaderError::UnknownLayout
        | CheckpointReaderError::ObjectIntegrity
        | CheckpointReaderError::Budget => CliError::fatal(format!(
            "checkpoint '{checkpoint_id}' cannot be materialized as a scoped input: {error}"
        )),
        error => error.into(),
    }
}

/// `agent_checkpoint.scope` is constrained by the current schema, but old or
/// damaged local databases must not turn an arbitrary stored string into
/// default CLI output.  Preserve only the closed public vocabulary.
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointShowScope {
    Temporary,
    Committed,
    Subagent,
    Unknown,
}

impl CheckpointShowScope {
    fn from_catalog(value: Option<&str>) -> Self {
        match value {
            Some("temporary") => Self::Temporary,
            Some("committed") => Self::Committed,
            Some("subagent") => Self::Subagent,
            _ => Self::Unknown,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Temporary => "temporary",
            Self::Committed => "committed",
            Self::Subagent => "subagent",
            Self::Unknown => "unknown",
        }
    }
}

// ---------------------------------------------------------------------------
// AG-20 keyset pagination (shared by `checkpoint list` and `session list`)
// ---------------------------------------------------------------------------

/// Default page size for `agent checkpoint list` / `agent session list`.
pub(super) const PAGE_LIMIT_DEFAULT: u64 = 50;

/// Hard cap for `--limit`. Larger requests clamp (with a stderr note) so a
/// stray `--limit 1000000` cannot regress the metadata-first listing into
/// an unbounded scan.
pub(super) const PAGE_LIMIT_MAX: u64 = 500;

/// `schema_version` of the paged list JSON `data` payload (additive
/// evolution only — mirrors the `agent list --json` precedent).
pub(super) const PAGE_SCHEMA_VERSION: u32 = 1;

/// Resolve the effective page size: default 50, hard cap 500, `--limit 0`
/// treated as 1 so the smallest page is still a page. Returns the limit
/// plus an optional clamp note the caller prints to stderr (kept out of
/// this helper so unit tests can assert on it).
pub(super) fn resolve_page_limit(requested: Option<u64>) -> (u64, Option<String>) {
    match requested {
        None => (PAGE_LIMIT_DEFAULT, None),
        Some(0) => (1, None),
        Some(n) if n > PAGE_LIMIT_MAX => (
            PAGE_LIMIT_MAX,
            Some(format!(
                "note: --limit {n} exceeds the maximum page size of {PAGE_LIMIT_MAX}; \
                 clamping to {PAGE_LIMIT_MAX}"
            )),
        ),
        Some(n) => (n, None),
    }
}

/// Encode a keyset cursor: opaque base64 of `v1:<timestamp>:<row_id>`.
///
/// The page order is `(timestamp DESC, id ASC)` — exactly the column shape
/// of the `2026070802_agent_checkpoint_paging` indexes
/// (`agent_session(started_at DESC, session_id)` /
/// `agent_checkpoint(created_at DESC, checkpoint_id)`), so every cursored
/// page is a pure index SEARCH with no sort step (see the EXPLAIN QUERY
/// PLAN assertions in `tests/agent_checkpoint_reader_test.rs`). The id is
/// the unique tiebreaker for rows sharing a timestamp; consumers must
/// treat the cursor as opaque and round-trip it verbatim.
pub(super) fn encode_page_cursor(timestamp: i64, id: &str) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    STANDARD.encode(format!("v1:{timestamp}:{id}"))
}

/// Decode an opaque `--cursor` value back into `(timestamp, id)`. Any
/// malformation (bad base64, non-UTF-8, wrong version tag, non-numeric
/// timestamp, empty id) fails closed with one actionable usage error —
/// a corrupted cursor must never silently restart the listing.
pub(super) fn decode_page_cursor(cursor: &str) -> CliResult<(i64, String)> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let malformed = || {
        CliError::command_usage(format!(
            "invalid --cursor '{cursor}': pass the opaque next_cursor value from the \
             previous page's output unmodified (cursors cannot be hand-built)"
        ))
    };
    let decoded = STANDARD.decode(cursor.trim()).map_err(|_| malformed())?;
    let text = String::from_utf8(decoded).map_err(|_| malformed())?;
    let rest = text.strip_prefix("v1:").ok_or_else(malformed)?;
    let (timestamp, id) = rest.split_once(':').ok_or_else(malformed)?;
    let timestamp: i64 = timestamp.parse().map_err(|_| malformed())?;
    if id.is_empty() {
        return Err(malformed());
    }
    Ok((timestamp, id.to_string()))
}

/// Build the paginated `checkpoint list` SQL. Extracted so the in-file
/// EXPLAIN QUERY PLAN test runs the exact production statement against
/// the `idx_agent_checkpoint_created_paging` index (never a table SCAN,
/// never a temp B-tree). Placeholder order: `[session_id,] [created_at,
/// created_at, checkpoint_id,] limit`.
#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
pub(super) fn checkpoint_page_sql(with_session_filter: bool, with_cursor: bool) -> String {
    let mut sql = String::from(
        "SELECT checkpoint_id, session_id, scope, parent_commit, tree_oid, \
                metadata_blob_oid, traces_commit, created_at \
         FROM agent_checkpoint WHERE 1=1",
    );
    if with_session_filter {
        sql.push_str(" AND session_id = ?");
    }
    if with_cursor {
        sql.push_str(" AND (created_at < ? OR (created_at = ? AND checkpoint_id > ?))");
    }
    sql.push_str(" ORDER BY created_at DESC, checkpoint_id ASC LIMIT ?");
    sql
}

/// One page of `checkpoint list` output. The JSON `data` payload carries
/// the rows under `checkpoints` (per-row schema unchanged from the
/// pre-pagination output) plus `next_cursor` — the opaque `--cursor`
/// token for the next page, `null` once the listing is exhausted.
#[derive(Debug, Serialize)]
pub struct CheckpointListPage {
    pub schema_version: u32,
    pub checkpoints: Vec<CheckpointRow>,
    pub next_cursor: Option<String>,
}

/// Shared by-id checkpoint query payload used by `agent checkpoint show` and
/// MCP `libra_trace_checkpoint_show` (MC-20 / GC-02).
#[derive(Debug)]
pub struct CheckpointShowData {
    pub checkpoint: CheckpointShowSummary,
    pub reasoning_artifacts: Option<serde_json::Value>,
    pub reasoning: Option<serde_json::Value>,
}

impl CheckpointShowData {
    /// Serialize the exact `data` payload emitted by `libra --json agent checkpoint show`.
    pub fn to_json_value(&self) -> serde_json::Value {
        let mut payload = serde_json::json!({
            "checkpoint": self.checkpoint,
        });
        if let Some(artifacts) = &self.reasoning_artifacts {
            payload["reasoning_artifacts"] = artifacts.clone();
        }
        if let Some(reasoning) = &self.reasoning {
            payload["reasoning"] = reasoning.clone();
        }
        payload
    }
}

/// Shared keyset-paginated query for `agent checkpoint list` and MCP
/// `libra_trace_checkpoint_list` (MC-20 / GC-02). Never reads transcript bodies.
pub async fn query_checkpoint_list_page(
    session: Option<&str>,
    limit: Option<u64>,
    cursor: Option<&str>,
    readonly_only: bool,
) -> CliResult<(CheckpointListPage, Option<String>)> {
    let (limit, clamp_note) = resolve_page_limit(limit);
    // Decode the cursor before touching the database so a malformed value
    // is a pure usage error.
    let cursor = cursor.map(decode_page_cursor).transpose()?;

    let storage = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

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
                        Err(err) if super::session::is_capture_store_missing(&err) => {
                            return Ok((
                                CheckpointListPage {
                                    schema_version: PAGE_SCHEMA_VERSION,
                                    checkpoints: Vec::new(),
                                    next_cursor: None,
                                },
                                clamp_note,
                            ));
                        }
                        Err(err) => return Err(CliError::from(err)),
                    };
                let rows = capture
                    .list_checkpoints_page(
                        session,
                        cursor.as_ref().map(|(ts, id)| (*ts, id.as_str())),
                        limit as usize + 1,
                    )
                    .await
                    .map_err(CliError::from)?;
                let mut out: Vec<CheckpointRow> = rows
                    .into_iter()
                    .map(|row| CheckpointRow {
                        checkpoint_id: row.checkpoint_id,
                        session_id: row.session_id,
                        scope: row.scope.as_str().to_string(),
                        parent_commit: row.parent_commit,
                        tree_oid: row.tree_oid,
                        metadata_blob_oid: row.metadata_blob_oid,
                        traces_commit: row.traces_commit,
                        created_at: row.created_at,
                    })
                    .collect();
                let next_cursor = if out.len() as u64 > limit {
                    out.truncate(limit as usize);
                    out.last()
                        .map(|row| encode_page_cursor(row.created_at, &row.checkpoint_id))
                } else {
                    None
                };
                CheckpointListPage {
                    schema_version: PAGE_SCHEMA_VERSION,
                    checkpoints: out,
                    next_cursor,
                }
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (session, limit, cursor, readonly_only);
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
                let conn =
                    super::session::open_sqlite_capture_for_query(&storage, readonly_only).await?;
                if !table_exists(&conn, "agent_checkpoint").await? {
                    return Ok((
                        CheckpointListPage {
                            schema_version: PAGE_SCHEMA_VERSION,
                            checkpoints: Vec::new(),
                            next_cursor: None,
                        },
                        clamp_note,
                    ));
                }
                let backend = conn.get_database_backend();

                let sql = checkpoint_page_sql(session.is_some(), cursor.is_some());
                let mut values: Vec<sea_orm::Value> = Vec::new();
                if let Some(session) = session {
                    values.push(session.to_string().into());
                }
                if let Some((timestamp, id)) = &cursor {
                    values.push((*timestamp).into());
                    values.push((*timestamp).into());
                    values.push(id.clone().into());
                }
                // Fetch one row beyond the page to learn whether another page exists
                // without a second COUNT query.
                values.push((limit as i64 + 1).into());

                let rows = conn
                    .query_all_raw(Statement::from_sql_and_values(backend, &sql, values))
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to query agent_checkpoint: {e}"))
                    })?;
                let mut out = Vec::with_capacity(rows.len());
                for row in rows {
                    out.push(CheckpointRow {
                        checkpoint_id: row.try_get_by("checkpoint_id").unwrap_or_default(),
                        session_id: row.try_get_by("session_id").unwrap_or_default(),
                        scope: row.try_get_by("scope").unwrap_or_default(),
                        parent_commit: row.try_get_by("parent_commit").ok().flatten(),
                        tree_oid: row.try_get_by("tree_oid").unwrap_or_default(),
                        metadata_blob_oid: row.try_get_by("metadata_blob_oid").unwrap_or_default(),
                        traces_commit: row.try_get_by("traces_commit").unwrap_or_default(),
                        created_at: row.try_get_by("created_at").unwrap_or_default(),
                    });
                }
                let next_cursor = if out.len() as u64 > limit {
                    out.truncate(limit as usize);
                    out.last()
                        .map(|row| encode_page_cursor(row.created_at, &row.checkpoint_id))
                } else {
                    None
                };
                CheckpointListPage {
                    schema_version: PAGE_SCHEMA_VERSION,
                    checkpoints: out,
                    next_cursor,
                }
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (session, limit, cursor, readonly_only);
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

/// Shared by-id checkpoint query for `agent checkpoint show` and MCP
/// `libra_trace_checkpoint_show` (MC-20 / GC-02).
///
/// When `include_json_extras` is `false` (used by MCP), only the catalog
/// summary is returned and no transcript blobs or reasoning manifests are read.
pub async fn query_checkpoint_show_data(
    checkpoint_id: &str,
    include_json_extras: bool,
    readonly_only: bool,
) -> CliResult<CheckpointShowData> {
    let storage = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    match crate::storage::runtime::detect_repo_backend(&storage).map_err(CliError::from)? {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let _ = readonly_only;
                let capture =
                    match crate::storage::runtime::open_capture_store_read_only(&storage).await {
                        Ok(capture) => capture,
                        Err(err) if super::session::is_capture_store_missing(&err) => {
                            return Err(CliError::fatal(format!(
                                "no checkpoint matches id '{checkpoint_id}'"
                            )));
                        }
                        Err(err) => return Err(CliError::from(err)),
                    };
                let rec = capture
                    .get_checkpoint(checkpoint_id)
                    .await
                    .map_err(CliError::from)?
                    .ok_or_else(|| {
                        CliError::fatal(format!("no checkpoint matches id '{checkpoint_id}'"))
                    })?;
                let artifacts = if include_json_extras {
                    let entries = load_reasoning_artifact_entries_for_show(
                        &storage,
                        &rec.tree_oid,
                        checkpoint_id,
                    )?
                    .unwrap_or_default();
                    if entries.is_empty() {
                        None
                    } else {
                        Some(serde_json::Value::Array(
                            entries
                                .iter()
                                .map(|entry| {
                                    serde_json::json!({
                                        "provider": entry.provider,
                                        "source_kind": entry.source_kind,
                                        "locator": entry.locator,
                                        "byte_len": entry.byte_len,
                                        "sha256": entry.sha256,
                                        "availability": entry.availability,
                                        "decrypt_capability": entry.decrypt_capability,
                                    })
                                })
                                .collect(),
                        ))
                    }
                } else {
                    None
                };
                let reasoning = if include_json_extras {
                    checkpoint_reasoning_with_store(&storage, capture.as_ref(), &rec).await
                } else {
                    None
                };
                let summary = CheckpointShowSummary {
                    checkpoint_id: checkpoint_id.to_string(),
                    scope: CheckpointShowScope::from_catalog(Some(rec.scope.as_str())),
                    created_at: rec.created_at,
                    parent_snapshot_recorded: rec
                        .parent_commit
                        .is_some_and(|value| !value.is_empty()),
                };
                Ok(CheckpointShowData {
                    checkpoint: summary,
                    reasoning_artifacts: artifacts,
                    reasoning,
                })
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (checkpoint_id, include_json_extras, readonly_only);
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
                let conn =
                    super::session::open_sqlite_capture_for_query(&storage, readonly_only).await?;
                if !table_exists(&conn, "agent_checkpoint").await? {
                    return Err(CliError::fatal(format!(
                        "no checkpoint matches '{checkpoint_id}': agent_checkpoint table not yet present (run `libra init`?)"
                    )));
                }
                let backend = conn.get_database_backend();
                let row = conn
                    .query_one_raw(Statement::from_sql_and_values(
                        backend,
                        "SELECT scope, parent_commit, created_at, tree_oid, session_id \
                         FROM agent_checkpoint WHERE checkpoint_id = ? LIMIT 1",
                        [checkpoint_id.to_string().into()],
                    ))
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to query agent_checkpoint: {e}"))
                    })?;
                match row {
                    Some(row) => {
                        let parent_commit: Option<String> = row
                            .try_get_by("parent_commit")
                            .map_err(|_| checkpoint_show_store_inconsistent())?;
                        let created_at: i64 = row
                            .try_get_by("created_at")
                            .map_err(|_| checkpoint_show_store_inconsistent())?;
                        let scope: String = row
                            .try_get_by("scope")
                            .map_err(|_| checkpoint_show_store_inconsistent())?;
                        let artifacts = if include_json_extras {
                            let tree_oid: String = row
                                .try_get_by("tree_oid")
                                .map_err(|_| checkpoint_show_store_inconsistent())?;
                            let entries = load_reasoning_artifact_entries_for_show(
                                &storage,
                                &tree_oid,
                                checkpoint_id,
                            )?
                            .unwrap_or_default();
                            if entries.is_empty() {
                                None
                            } else {
                                Some(serde_json::Value::Array(
                                    entries
                                        .iter()
                                        .map(|entry| {
                                            serde_json::json!({
                                                "provider": entry.provider,
                                                "source_kind": entry.source_kind,
                                                "locator": entry.locator,
                                                "byte_len": entry.byte_len,
                                                "sha256": entry.sha256,
                                                "availability": entry.availability,
                                                "decrypt_capability": entry.decrypt_capability,
                                            })
                                        })
                                        .collect(),
                                ))
                            }
                        } else {
                            None
                        };
                        let reasoning = if include_json_extras {
                            checkpoint_reasoning(&conn, &row, checkpoint_id).await
                        } else {
                            None
                        };
                        let summary = CheckpointShowSummary {
                            // The command's positional identifier is the only identity
                            // deliberately echoed by this read operation.  Do not take
                            // additional arbitrary identity strings from the catalog.
                            checkpoint_id: checkpoint_id.to_string(),
                            // An unknown *textual* scope is deliberately projected into
                            // the closed `unknown` vocabulary; a failed DB decode is a
                            // store inconsistency and must not look like that safe case.
                            scope: CheckpointShowScope::from_catalog(Some(&scope)),
                            created_at,
                            parent_snapshot_recorded: parent_commit
                                .is_some_and(|value| !value.is_empty()),
                        };
                        Ok(CheckpointShowData {
                            checkpoint: summary,
                            reasoning_artifacts: artifacts,
                            reasoning,
                        })
                    }
                    None => Err(CliError::fatal(format!(
                        "no checkpoint matches id '{checkpoint_id}'"
                    ))),
                }
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (checkpoint_id, include_json_extras, readonly_only);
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

async fn list(args: CheckpointListArgs, output: &OutputConfig) -> CliResult<()> {
    let (page, clamp_note) = query_checkpoint_list_page(
        args.session.as_deref(),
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

async fn show(args: CheckpointShowArgs, output: &OutputConfig) -> CliResult<()> {
    let data = query_checkpoint_show_data(&args.checkpoint_id, output.is_json(), false).await?;
    emit_one(
        &data.checkpoint,
        data.reasoning_artifacts.as_ref(),
        data.reasoning.as_ref(),
        output,
    )
}

fn checkpoint_show_store_inconsistent() -> CliError {
    CliError::fatal(
        "checkpoint catalog row is inconsistent; run `libra agent doctor` to inspect the store",
    )
    .with_stable_code(StableErrorCode::AgentCheckpointStoreInconsistent)
}

/// `libra agent checkpoint rewind <id> [--dry-run|--apply]`.
///
/// `dry-run` (the default when neither flag is set) lists the files the
/// checkpoint's `parent_commit` snapshot would restore, without touching the
/// worktree. `--apply` actually runs the worktree restore (delegating to the
/// existing `restore --source <parent_commit>` path), leaves provider
/// transcripts untouched, and leaves HEAD plus `refs/heads/*` untouched per
/// `docs/development/commands/_general.md` §7.3.
async fn rewind(args: CheckpointRewindArgs, output: &OutputConfig) -> CliResult<()> {
    let storage = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    let (parent_commit, traces_commit) = match crate::storage::runtime::detect_repo_backend(
        &storage,
    )
    .map_err(CliError::from)?
    {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                let capture = crate::storage::runtime::open_capture_store_read_only(&storage)
                    .await
                    .map_err(CliError::from)?;
                let rec = capture
                    .get_checkpoint(&args.checkpoint_id)
                    .await
                    .map_err(CliError::from)?
                    .ok_or_else(|| {
                        CliError::fatal(format!(
                            "no checkpoint matches id '{}'",
                            args.checkpoint_id
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidTarget)
                    })?;
                (rec.parent_commit, rec.traces_commit)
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
                if !table_exists(&conn, "agent_checkpoint").await? {
                    return Err(CliError::fatal(format!(
                        "no checkpoint matches '{}': agent_checkpoint table not yet present (run `libra init`?)",
                        args.checkpoint_id
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
                }
                let backend = conn.get_database_backend();
                let row = conn
                    .query_one_raw(Statement::from_sql_and_values(
                        backend,
                        "SELECT parent_commit, traces_commit FROM agent_checkpoint \
                             WHERE checkpoint_id = ? LIMIT 1",
                        [args.checkpoint_id.clone().into()],
                    ))
                    .await
                    .map_err(|e| CliError::fatal(format!("failed to query agent_checkpoint: {e}")))?
                    .ok_or_else(|| {
                        CliError::fatal(format!(
                            "no checkpoint matches id '{}'",
                            args.checkpoint_id
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidTarget)
                    })?;
                let parent_commit: Option<String> = row.try_get_by("parent_commit").ok().flatten();
                let traces_commit: String = row.try_get_by("traces_commit").unwrap_or_default();
                (parent_commit, traces_commit)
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

    // Without a parent_commit (unborn HEAD at ingest time) there is nothing
    // to restore the worktree to. Surface a clear diagnostic rather than a
    // silent no-op.
    let parent_commit = match parent_commit {
        Some(c) if !c.is_empty() => c,
        _ => {
            return Err(CliError::fatal(format!(
                "checkpoint '{}' has no recorded parent_commit (unborn HEAD or pre-commit ingest); \
                 nothing to rewind to. checkpoint commit: {traces_commit}",
                args.checkpoint_id
            )));
        }
    };

    // Resolve the parent commit's tree and enumerate files that would be
    // restored. We use this both for dry-run output and for a "summary
    // before apply" line.
    let parent_oid =
        crate::internal::object_format::parse_repo_oid(&parent_commit).map_err(|e| {
            // A0-03: a malformed parent_commit in the catalog is a checkpoint
            // store inconsistency (the writer only records valid OIDs).
            CliError::fatal(format!(
                "checkpoint '{}' has invalid parent_commit '{parent_commit}': {e}",
                args.checkpoint_id
            ))
            .with_stable_code(StableErrorCode::AgentCheckpointStoreInconsistent)
        })?;
    // Codex Phase-2-followups round-1 P1 #2: dry-run was previously
    // emitting only the additions/modifications side, leaving users
    // surprised when `--apply` also DELETED tracked files that were absent
    // from the target commit. The plan now surfaces both sides:
    //   restore = files in the target commit's tree (will be written)
    //   delete  = files tracked by the index but absent from the target
    //             tree (will be removed by the worktree-restore pass)
    let plan = build_rewind_plan(&parent_oid).map_err(|e| {
        // A0-03: rewind cannot resolve the parent commit / tree — the
        // referenced objects are missing from the store, a checkpoint-store
        // inconsistency (recovery failure), not a user input error.
        CliError::fatal(format!("failed to enumerate files for rewind preview: {e}"))
            .with_stable_code(StableErrorCode::AgentCheckpointStoreInconsistent)
    })?;

    // Report whether `--apply` can safely rewrite the provider transcript.
    // The answer is deliberately false until an identity-checked atomic
    // replacement primitive exists; dry-run must mirror that apply policy.
    let truncation_supported = false;
    let dirty_paths = collect_rewind_dirty_paths(&plan).await?;

    if !args.apply {
        // dry-run path. We arrived here because either `--dry-run` was
        // explicit or neither flag was passed.
        if output.is_json() {
            let payload = serde_json::json!({
                "checkpoint_id": args.checkpoint_id,
                "parent_commit": parent_commit,
                "traces_commit": traces_commit,
                "would_restore_paths": plan.restore,
                "would_delete_paths": plan.delete,
                "dirty_paths": dirty_paths,
                "applied": false,
                "transcript_truncation_supported": truncation_supported,
            });
            return emit_json_data("agent_checkpoint_rewind", &payload, output);
        }
        if output.quiet {
            return Ok(());
        }
        println!("Dry run — no files modified.");
        println!("checkpoint_id : {}", args.checkpoint_id);
        println!("parent_commit : {parent_commit}");
        println!("traces_commit : {traces_commit}");
        println!("would restore {} path(s):", plan.restore.len());
        for path in &plan.restore {
            println!("  + {path}");
        }
        println!("would delete  {} path(s):", plan.delete.len());
        for path in &plan.delete {
            println!("  - {path}");
        }
        if !dirty_paths.is_empty() {
            println!("dirty/conflicting {} path(s):", dirty_paths.len());
            for path in &dirty_paths {
                println!("  ! {path}");
            }
            println!(
                "Re-run with --apply --force to discard uncommitted changes and restore the working tree."
            );
            return Ok(());
        }
        println!(
            "Re-run with --apply to restore the working tree. Provider \
             transcripts will remain untouched because secure, atomic \
             identity-checked rewinding is not available."
        );
        return Ok(());
    }

    if !dirty_paths.is_empty() && !args.force {
        return Err(CliError::fatal(format!(
            "refusing to rewind checkpoint '{}' while uncommitted or conflicting worktree changes exist ({} path(s): {})",
            args.checkpoint_id,
            dirty_paths.len(),
            dirty_paths.join(", ")
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint("commit or stash your changes first, or re-run with `--apply --force` to discard them."));
    }

    // --apply path: drive the typed restore for working-tree only,
    // matching the dry-run preview's file set. Re-using `restore` keeps
    // the LFS / index / pathspec semantics consistent with the rest of
    // the CLI.
    use crate::command::restore::{RestoreArgs, execute_checked_typed};
    let restore_args = RestoreArgs {
        overlay: false,
        no_overlay: false,
        ours: false,
        theirs: false,
        ignore_unmerged: false,
        merge: false,
        conflict: None,
        pathspec: vec![".".to_string()],
        source: Some(parent_commit.clone()),
        worktree: true,
        staged: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        no_progress: false,
    };
    execute_checked_typed(restore_args)
        .await
        .map_err(|e| CliError::fatal(format!("rewind --apply failed: {e}")))?;

    // Preserve an explicit transcript outcome alongside the successful
    // worktree restore. The source check is read-only: provider transcript
    // rewinding remains disabled until a secure atomic replacement exists.
    let truncation_outcome = truncate_agent_transcript_for_checkpoint(&args.checkpoint_id).await;

    if output.is_json() {
        let payload = serde_json::json!({
            "checkpoint_id": args.checkpoint_id,
            "parent_commit": parent_commit,
            "traces_commit": traces_commit,
            "restored_paths": plan.restore,
            "deleted_paths": plan.delete,
            "applied": true,
            "transcript_truncation": truncation_outcome.as_json(),
        });
        return emit_json_data("agent_checkpoint_rewind", &payload, output);
    }
    if !output.quiet {
        println!(
            "Restored {} path(s), deleted {} path(s) from {parent_commit}.",
            plan.restore.len(),
            plan.delete.len()
        );
        match &truncation_outcome {
            TranscriptTruncationOutcome::SkippedNoDerivedSource => {
                println!(
                    "Note: no verified provider transcript source is available for this \
                     captured session; the agent's local transcript was left untouched."
                );
            }
            TranscriptTruncationOutcome::SkippedUnsafeMutation => {
                println!(
                    "Note: verified provider transcript rewinding is disabled because this \
                     platform has no atomic identity-checked replacement primitive; the \
                     agent's local transcript was left untouched."
                );
            }
            TranscriptTruncationOutcome::SkippedUnsupportedKind => {
                println!(
                    "Note: the captured agent kind has no TranscriptTruncator adapter yet; \
                     the agent's local transcript was left untouched.",
                );
            }
            TranscriptTruncationOutcome::Failed => {
                eprintln!(
                    "warning: transcript truncation could not inspect the captured source safely. \
                     The worktree restore succeeded; the agent's transcript file \
                     was left as-is."
                );
            }
        }
    }
    Ok(())
}

/// Outcome of attempting transcript truncation alongside `rewind --apply`.
/// We never propagate these as hard errors — the worktree restore is the
/// load-bearing operation; transcript truncation is informational and a
/// failure here should not roll back the user's tree.
enum TranscriptTruncationOutcome {
    SkippedNoDerivedSource,
    SkippedUnsafeMutation,
    SkippedUnsupportedKind,
    Failed,
}

impl TranscriptTruncationOutcome {
    fn as_json(&self) -> serde_json::Value {
        // Codex round-4 follow-up: align `supported` semantics across
        // dry-run and apply outputs. `supported` here means "did the
        // truncator actually run end-to-end on this checkpoint?" — same
        // contract as `lookup_truncation_support` in the dry-run path.
        // Skipped paths therefore report `supported: false`. This build
        // never writes a provider transcript without a true
        // identity-checked atomic replacement primitive, so all normal
        // outcomes report `supported: false`. `Failed` means catalog/source
        // derivation could not be completed safely.
        match self {
            Self::SkippedNoDerivedSource => serde_json::json!({
                "supported": false,
                "applied": false,
                "reason": "no verified provider transcript source is available for this captured session",
            }),
            Self::SkippedUnsafeMutation => serde_json::json!({
                "supported": false,
                "applied": false,
                "reason": "verified provider transcript rewinding is disabled: no atomic identity-checked replacement primitive is available",
            }),
            Self::SkippedUnsupportedKind => serde_json::json!({
                "supported": false,
                "applied": false,
                "reason": "no TranscriptTruncator adapter for the captured agent kind",
            }),
            Self::Failed => serde_json::json!({
                "supported": false,
                "applied": false,
                "error": "captured session source could not be inspected safely",
            }),
        }
    }
}

/// Look up the `agent_session` row paired with `checkpoint_id` and determine
/// whether its source can be safely considered for a rewind. Returns an
/// outcome rather than a hard error because worktree restoration remains the
/// load-bearing operation.
async fn truncate_agent_transcript_for_checkpoint(
    checkpoint_id: &str,
) -> TranscriptTruncationOutcome {
    let Ok(storage) = util::try_get_storage_path(None) else {
        return TranscriptTruncationOutcome::Failed;
    };
    match crate::storage::runtime::detect_repo_backend(&storage) {
        Ok(StorageBackendKind::Redb) => {
            #[cfg(feature = "storage-redb")]
            {
                let Ok(capture) =
                    crate::storage::runtime::open_capture_store_read_only(&storage).await
                else {
                    return TranscriptTruncationOutcome::Failed;
                };
                let Ok(Some(cp)) = capture.get_checkpoint(checkpoint_id).await else {
                    return TranscriptTruncationOutcome::Failed;
                };
                let Ok(Some(session)) = capture.get_session(&cp.session_id).await else {
                    return TranscriptTruncationOutcome::Failed;
                };
                classify_truncation_outcome(
                    &session.session_id,
                    session.agent_kind.as_str(),
                    &session.provider_session_id,
                    &session.working_dir,
                )
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = checkpoint_id;
                TranscriptTruncationOutcome::Failed
            }
        }
        Ok(StorageBackendKind::Sqlite) => {
            #[cfg(feature = "storage-sqlite")]
            {
                let Ok(conn) = store::open_current().await else {
                    return TranscriptTruncationOutcome::Failed;
                };
                truncate_agent_transcript_for_checkpoint_with_conn(&conn, checkpoint_id).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = checkpoint_id;
                TranscriptTruncationOutcome::Failed
            }
        }
        Err(_) => TranscriptTruncationOutcome::Failed,
    }
}

#[cfg(feature = "storage-redb")]
fn classify_truncation_outcome(
    session_id: &str,
    agent_kind: &str,
    provider_session_id: &str,
    working_dir: &str,
) -> TranscriptTruncationOutcome {
    use crate::internal::ai::observed_agents::{AgentKind, truncator_for};
    let Some(parsed_kind) = AgentKind::from_db_str(agent_kind) else {
        return TranscriptTruncationOutcome::SkippedUnsupportedKind;
    };
    let Some(_) = truncator_for(parsed_kind) else {
        return TranscriptTruncationOutcome::SkippedUnsupportedKind;
    };
    match resolve_derived_transcript_source(
        agent_kind,
        session_id,
        working_dir,
        provider_session_id,
    ) {
        Ok(DerivedTranscriptSource::Available(_)) => {
            TranscriptTruncationOutcome::SkippedUnsafeMutation
        }
        Ok(DerivedTranscriptSource::Unavailable) => {
            TranscriptTruncationOutcome::SkippedNoDerivedSource
        }
        Ok(DerivedTranscriptSource::UnsupportedKind) => {
            TranscriptTruncationOutcome::SkippedUnsupportedKind
        }
        Err(_) => TranscriptTruncationOutcome::Failed,
    }
}

/// Cheap "will `--apply` actually run a TranscriptTruncator for this
/// checkpoint?" probe used by the dry-run path so its
/// `transcript_truncation_supported` flag matches what `--apply` will
/// actually do.
///
/// Provider transcript rewinding is deliberately disabled until the platform
/// exposes an atomic replacement primitive that can bind the expected target
/// identity.  Returning false here keeps dry-run faithful to `--apply` and
/// avoids ever treating `metadata_json.transcript_path` as authority.
#[allow(dead_code)]
async fn lookup_truncation_support(
    _conn: &sea_orm::DatabaseConnection,
    _checkpoint_id: &str,
) -> Result<bool, sea_orm::DbErr> {
    Ok(false)
}

/// Connection-bound core of [`truncate_agent_transcript_for_checkpoint`].
/// Extracted so fixture tests can run against an in-memory SQLite without
/// an injected connection, including an in-memory fixture.
#[cfg_attr(not(feature = "storage-sqlite"), allow(dead_code))]
async fn truncate_agent_transcript_for_checkpoint_with_conn(
    conn: &sea_orm::DatabaseConnection,
    checkpoint_id: &str,
) -> TranscriptTruncationOutcome {
    let backend = conn.get_database_backend();

    // Pull the session join for this checkpoint.  Source authority comes from
    // the durable identity fields written after ingress scope validation; do
    // not read a raw transcript locator out of metadata_json here.
    let row = match conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT s.session_id AS session_id, s.agent_kind AS agent_kind, \
                    s.provider_session_id AS provider_session_id, \
                    s.working_dir AS working_dir \
             FROM agent_checkpoint cp \
             JOIN agent_session s ON s.session_id = cp.session_id \
             WHERE cp.checkpoint_id = ? LIMIT 1",
            [checkpoint_id.into()],
        ))
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => {
            return TranscriptTruncationOutcome::Failed;
        }
        Err(_) => {
            return TranscriptTruncationOutcome::Failed;
        }
    };
    // A failed decode here means the durable identity is corrupt or the
    // selected schema does not match the catalog.  Never silently substitute
    // an empty component: that could make a malformed row look like a safe
    // no-source/unsupported case and hide an operator-visible catalog fault.
    let session_id: String = match row.try_get_by("session_id") {
        Ok(value) => value,
        Err(_) => {
            return TranscriptTruncationOutcome::Failed;
        }
    };
    let agent_kind: String = match row.try_get_by("agent_kind") {
        Ok(value) => value,
        Err(_) => {
            return TranscriptTruncationOutcome::Failed;
        }
    };
    let provider_session_id: String = match row.try_get_by("provider_session_id") {
        Ok(value) => value,
        Err(_) => {
            return TranscriptTruncationOutcome::Failed;
        }
    };
    let working_dir: String = match row.try_get_by("working_dir") {
        Ok(value) => value,
        Err(_) => {
            return TranscriptTruncationOutcome::Failed;
        }
    };

    // Retain the capability registry for accurate reporting rather than a
    // hard-coded `kind == "claude_code"` literal. The registry handles three
    // failure shapes:
    //   * `AgentKind::from_db_str` fails for unknown tags (schema
    //     mismatch — unsupported kind for this row).
    //   * `truncator_for` returns `None` for kinds whose adapter does not
    //     implement `TranscriptTruncator`; those remain explicitly
    //     unsupported even if atomic rewriting becomes available later.
    use crate::internal::ai::observed_agents::{AgentKind, truncator_for};
    let Some(parsed_kind) = AgentKind::from_db_str(&agent_kind) else {
        return TranscriptTruncationOutcome::SkippedUnsupportedKind;
    };
    let Some(_) = truncator_for(parsed_kind) else {
        return TranscriptTruncationOutcome::SkippedUnsupportedKind;
    };
    match resolve_derived_transcript_source(
        &agent_kind,
        &session_id,
        &working_dir,
        &provider_session_id,
    ) {
        // A safe descriptor-pinned read exists, but POSIX does not expose a
        // target-identity compare-and-swap for an atomic replacement. Do not
        // trade transcript integrity for rewind convenience: leave it alone.
        Ok(DerivedTranscriptSource::Available(_)) => {
            TranscriptTruncationOutcome::SkippedUnsafeMutation
        }
        Ok(DerivedTranscriptSource::Unavailable) => {
            TranscriptTruncationOutcome::SkippedNoDerivedSource
        }
        // This should be unreachable because `parsed_kind` has a truncator,
        // but preserve the explicit unsupported result if a future adapter
        // gains one before it gains an independently-verifiable layout.
        Ok(DerivedTranscriptSource::UnsupportedKind) => {
            TranscriptTruncationOutcome::SkippedUnsupportedKind
        }
        Err(_) => TranscriptTruncationOutcome::Failed,
    }
}

/// Files affected by a `rewind --apply`, broken down by side. `restore`
/// = present in the target commit (will be written to the worktree
/// after `--apply`); `delete` = tracked by the index but absent from the
/// target commit's tree (will be removed from the worktree by the
/// underlying restore's deleted-files pass — see
/// `command::restore::restore_worktree_tracked`).
pub(crate) struct RewindPlan {
    pub(crate) restore: Vec<String>,
    pub(crate) delete: Vec<String>,
}

/// Fallible recursive expansion of a tree to `(path, oid)` leaves.
///
/// A0-03: `TreeExt::get_plain_items` recurses via `Tree::load`, which
/// **panics** on a missing / corrupt subtree object. A checkpoint rewind must
/// instead fail closed with `LBR-AGENT-009` when the store is inconsistent, so
/// this variant loads every nested tree through the fallible `Tree::try_load`
/// and returns an error (which `build_rewind_plan`'s caller maps to
/// `AgentCheckpointStoreInconsistent`) rather than aborting the process.
/// Gitlink (`160000`) entries are skipped, mirroring `get_plain_items`.
fn try_expand_tree_plain_items(
    tree: &Tree,
) -> Result<Vec<(std::path::PathBuf, ObjectHash)>, anyhow::Error> {
    use std::path::PathBuf;

    let mut items = Vec::new();
    for item in tree.tree_items.iter() {
        match item.mode {
            TreeItemMode::Commit => continue,
            TreeItemMode::Tree => {
                let sub_tree = Tree::try_load(&item.id).ok_or_else(|| {
                    anyhow::anyhow!(
                        "missing or corrupt subtree object {} ('{}')",
                        item.id,
                        item.name
                    )
                })?;
                for (path, hash) in try_expand_tree_plain_items(&sub_tree)? {
                    items.push((PathBuf::from(item.name.clone()).join(path), hash));
                }
            }
            _ => items.push((PathBuf::from(item.name.clone()), item.id)),
        }
    }
    Ok(items)
}

pub(crate) fn build_rewind_plan(commit_oid: &ObjectHash) -> Result<RewindPlan, anyhow::Error> {
    use std::{collections::HashSet, path::PathBuf};

    use git_internal::internal::index::Index;

    let commit: Commit = load_object(commit_oid)
        .map_err(|e| anyhow::anyhow!("failed to load commit {commit_oid}: {e}"))?;
    let tree: Tree = load_object(&commit.tree_id)
        .map_err(|e| anyhow::anyhow!("failed to load tree {}: {e}", commit.tree_id))?;
    let target: Vec<(PathBuf, ObjectHash)> = try_expand_tree_plain_items(&tree)?;
    let target_set: HashSet<PathBuf> = target.iter().map(|(p, _)| p.clone()).collect();
    let workdir = util::try_working_dir().ok();

    let mut restore: Vec<String> = target
        .iter()
        .filter_map(|(rel_path, target_oid)| {
            if let Some(root) = workdir.as_deref() {
                let full = root.join(rel_path);
                if let Ok(meta) = std::fs::symlink_metadata(&full)
                    && meta.file_type().is_file()
                    && let Ok(bytes) = std::fs::read(&full)
                    && crate::utils::object::git_object_hash("blob", &bytes) == *target_oid
                {
                    return None;
                }
            }
            Some(rel_path.display().to_string())
        })
        .collect();
    restore.sort();

    // The index is the authoritative tracked-files view. Any path tracked
    // there but absent from the target tree will be removed by the
    // worktree restore — surface it in the dry-run so users see both
    // sides of the diff.
    let mut delete: Vec<String> = match Index::load(crate::utils::path::index()) {
        Ok(index) => index
            .tracked_entries(0)
            .into_iter()
            .filter_map(|entry| {
                let path = PathBuf::from(&entry.name);
                if target_set.contains(&path) {
                    None
                } else {
                    Some(path.display().to_string())
                }
            })
            .collect(),
        // Index unreadable (e.g. fresh repo with no staged files) — leave
        // the deletion set empty and let the user proceed with --apply.
        Err(_) => Vec::new(),
    };
    delete.sort();

    Ok(RewindPlan { restore, delete })
}

fn path_collides_with_restore(candidate: &str, restore_paths: &[String]) -> bool {
    let candidate_prefix = format!("{candidate}/");
    restore_paths.iter().any(|target| {
        target == candidate
            || target.starts_with(&candidate_prefix)
            || candidate.starts_with(&format!("{target}/"))
    })
}

async fn collect_rewind_dirty_paths(plan: &RewindPlan) -> Result<Vec<String>, CliError> {
    use std::collections::BTreeSet;

    let norm = |p: &Path| p.to_string_lossy().replace('\\', "/");
    let mut dirty = BTreeSet::new();

    let staged = crate::command::status::changes_to_be_committed_safe()
        .await
        .map_err(|e| {
            CliError::fatal(format!(
                "failed to inspect staged changes before rewind: {e}"
            ))
        })?;
    for path in staged
        .new
        .iter()
        .chain(staged.modified.iter())
        .chain(staged.deleted.iter())
    {
        dirty.insert(norm(path));
    }
    for (from, to) in &staged.renamed {
        dirty.insert(norm(from));
        dirty.insert(norm(to));
    }

    let (unstaged, ignored) =
        crate::command::status::changes_to_be_staged_split_safe().map_err(|e| {
            CliError::fatal(format!(
                "failed to inspect working-tree status before rewind: {e}"
            ))
        })?;
    for path in unstaged.modified.iter().chain(unstaged.deleted.iter()) {
        dirty.insert(norm(path));
    }
    for path in unstaged.new.iter().chain(ignored.new.iter()) {
        let rel = norm(path);
        if path_collides_with_restore(&rel, &plan.restore) {
            dirty.insert(rel);
        }
    }

    Ok(dirty.into_iter().collect())
}

/// Upper bound on the inflated size of checkpoint metadata objects (trees
/// and `manifest.json`). Real checkpoint trees/manifests are KB-scale; this
/// generous cap never trips on legitimate data but stops a corrupt/hostile
/// object from forcing an unbounded decompression + allocation on the
/// show/export paths (AG-24a; codex review R2).
pub(crate) async fn resolve_checkpoint_input_spec(
    checkpoint_id: &str,
) -> CliResult<crate::internal::ai::checkpoint_input::CheckpointInputSpec> {
    let storage = util::try_get_storage_path(None)
        .map_err(|e| CliError::fatal(format!("not in a libra repository: {e}")))?;
    crate::internal::ai::checkpoint_reader::resolve_fresh_checkpoint_input(&storage, checkpoint_id)
        .await
        .map_err(|error| checkpoint_scoped_reader_error(checkpoint_id, error))
}

/// `libra agent checkpoint export <id>` (AG-24a). Redacted export is the
/// default and requires no authorization. A RAW (un-redacted) export
/// requires `--allow-raw --raw`; a raw request without `--allow-raw` is
/// refused fail-closed (`LBR-AGENT-013`) and the refusal is audited. Every
/// raw access (grant or deny) appends one row to the append-only
/// `agent_audit_log`.
async fn export(args: super::CheckpointExportArgs, output: &OutputConfig) -> CliResult<()> {
    if args.thinking && (args.raw || args.reasoning_artifact.is_some()) {
        return Err(CliError::fatal(
            "--thinking cannot be combined with --raw or --reasoning-artifact",
        )
        .with_hint(
            "--thinking projects the capture-time redacted transcript; omit the other export modes",
        ));
    }
    let storage = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;

    match crate::storage::runtime::detect_repo_backend(&storage).map_err(CliError::from)? {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                export_redb(&storage, args, output).await
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = (args, output);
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
                let conn = store::open_current().await.map_err(|error| {
                    CliError::fatal(format!("failed to open the capture database: {error}"))
                })?;
                export_sqlite(conn, args, output).await
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = (args, output);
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

#[cfg(feature = "storage-redb")]
async fn export_redb(
    storage: &Path,
    args: super::CheckpointExportArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    use crate::internal::ai::observed_agents::compliance::{
        AuditRecord, AuditScope, REASONING_ARTIFACT_EXPORT_ACTION,
        max_transcript_read_bytes_with_store, write_audit_record_with_store,
    };

    let needs_audit_write = args.raw || args.reasoning_artifact.is_some();
    let capture = if needs_audit_write {
        crate::storage::runtime::open_capture_store_read_write(
            storage,
            crate::storage::opener::RedbRepairContext::WriteCommand,
        )
        .await
        .map_err(CliError::from)?
    } else {
        crate::storage::runtime::open_capture_store_read_only(storage)
            .await
            .map_err(CliError::from)?
    };
    let config = crate::storage::runtime::open_repo_config_store_read_only(storage)
        .await
        .map_err(CliError::from)?;

    let append_audit = |action: &'static str,
                        export_path: Option<&str>,
                        justification: Option<&str>,
                        granted: bool| {
        let user_name = std::env::var("GIT_COMMITTER_NAME")
            .ok()
            .or_else(|| std::env::var("GIT_AUTHOR_NAME").ok())
            .or_else(|| std::env::var("LIBRA_COMMITTER_NAME").ok())
            .filter(|s| !s.is_empty());
        let user_email = std::env::var("GIT_COMMITTER_EMAIL")
            .ok()
            .or_else(|| std::env::var("EMAIL").ok())
            .or_else(|| std::env::var("LIBRA_COMMITTER_EMAIL").ok())
            .filter(|s| !s.is_empty());
        AuditRecord::new(
            uuid::Uuid::new_v4().to_string(),
            chrono::Utc::now().to_rfc3339(),
            (user_email, user_name),
            action,
            &args.checkpoint_id,
            AuditScope::Transcript,
            export_path.map(str::to_string),
            justification.map(str::to_string),
            granted,
        )
    };

    if let Some(digest) = args.reasoning_artifact.as_deref() {
        let destination = args.output_path.as_deref().filter(|path| !path.is_empty());
        let private_output_supported = cfg!(any(unix, windows));
        let authorized = private_output_supported
            && args.allow_raw
            && !args.raw
            && args
                .justification
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
            && destination.is_some()
            && digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
        let audit = append_audit(
            REASONING_ARTIFACT_EXPORT_ACTION,
            destination,
            args.justification.as_deref(),
            authorized,
        );
        write_audit_record_with_store(capture.as_ref(), &audit)
            .await
            .map_err(|e| CliError::fatal(format!("append audit record: {e:#}")))?;
        if !private_output_supported {
            return Err(CliError::fatal(
                "private opaque reasoning export is unavailable on this platform; use a supported Unix or Windows installation with owner-only file permissions or ACL",
            )
            .with_stable_code(StableErrorCode::AgentRawAccessDenied));
        }
        if !authorized {
            return Err(CliError::fatal(
                "opaque reasoning export requires --allow-raw, a nonempty --justification, a lowercase SHA256 and -o; do not combine it with --raw",
            )
            .with_stable_code(StableErrorCode::AgentRawAccessDenied)
            .with_hint("choose a new private output path; artifact bytes are never sent to stdout"));
        }
        let dest_str = destination.ok_or_else(checkpoint_show_store_inconsistent)?;
        let path = Path::new(dest_str);
        let private_output = PrivateReasoningOutput::prepare(path)?;
        let rec = capture
            .get_checkpoint(&args.checkpoint_id)
            .await
            .map_err(CliError::from)?
            .ok_or_else(|| {
                CliError::fatal(format!("no checkpoint matches '{}'", args.checkpoint_id))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            })?;
        let bytes =
            load_reasoning_artifact_bytes(storage, &rec.tree_oid, &rec.checkpoint_id, digest)?;
        private_output.commit(&bytes)?;
        if output.is_json() {
            emit_json_data(
                "agent_reasoning_artifact_export",
                &serde_json::json!({
                    "checkpoint_id": args.checkpoint_id,
                    "sha256": digest,
                    "bytes": bytes.len(),
                    "output_path": destination,
                    "decrypt_capability": "none",
                }),
                output,
            )?;
        } else if !output.quiet {
            println!(
                "Exported {} opaque reasoning artifact byte(s) to the private output file",
                bytes.len()
            );
        }
        return Ok(());
    }

    if args.raw && !args.allow_raw {
        let audit = append_audit(
            "raw_export",
            args.output_path.as_deref(),
            args.justification.as_deref(),
            false,
        );
        write_audit_record_with_store(capture.as_ref(), &audit)
            .await
            .map_err(|e| CliError::fatal(format!("append audit record: {e:#}")))?;
        return Err(CliError::fatal(
            "raw (un-redacted) checkpoint export requires --allow-raw".to_string(),
        )
        .with_stable_code(StableErrorCode::AgentRawAccessDenied)
        .with_hint("re-run with --allow-raw --raw to authorize (the access is audited)")
        .with_hint("or omit --raw to export the redacted transcript (no authorization needed)"));
    }

    let rec = capture
        .get_checkpoint(&args.checkpoint_id)
        .await
        .map_err(CliError::from)?
        .ok_or_else(|| {
            CliError::fatal(format!("no checkpoint matches '{}'", args.checkpoint_id))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
    let row = CheckpointRow {
        checkpoint_id: rec.checkpoint_id,
        session_id: rec.session_id,
        scope: rec.scope.as_str().to_string(),
        parent_commit: rec.parent_commit,
        tree_oid: rec.tree_oid,
        metadata_blob_oid: rec.metadata_blob_oid,
        traces_commit: rec.traces_commit,
        created_at: rec.created_at,
    };
    let wants_raw = args.raw && args.allow_raw;
    let cap = max_transcript_read_bytes_with_store(config.as_ref())
        .await
        .map_err(|e| CliError::fatal(format!("read max_transcript_read_bytes config: {e:#}")))?;
    let (bytes, truncated, redacted_at_capture) =
        load_checkpoint_transcript_bytes_with_layout(&row, cap)?;
    if args.thinking {
        return emit_pi_thinking_export(&row, &bytes, &args, output);
    }
    let transcript_captured = !bytes.is_empty();
    let effective_mode = export_effective_mode(wants_raw, redacted_at_capture);

    let emitted = if wants_raw {
        let audit = append_audit(
            "raw_export",
            args.output_path.as_deref(),
            args.justification.as_deref(),
            true,
        );
        write_audit_record_with_store(capture.as_ref(), &audit)
            .await
            .map_err(|e| CliError::fatal(format!("append audit record: {e:#}")))?;
        bytes
    } else {
        let ordinary = if bytes.is_empty() {
            bytes
        } else {
            let kind = checkpoint_ordinary_kind_with_store(capture.as_ref(), &row).await?;
            if kind == crate::internal::ai::observed_agents::AgentKind::OpenCode {
                if truncated {
                    return Err(CliError::fatal(
                        "ordinary OpenCode export exceeds the configured read cap; increase agent.max_transcript_read_bytes or use --raw --allow-raw for an audited bounded inspection",
                    ));
                }
                crate::internal::ai::observed_agents::opencode_export::strip_legacy_opencode_reader_bytes(&bytes)
                    .map_err(|_| CliError::fatal("ordinary OpenCode export is invalid or incomplete; use --raw --allow-raw for an audited inspection"))?
            } else if kind == crate::internal::ai::observed_agents::AgentKind::Codex {
                let prepared = crate::internal::ai::observed_agents::codex_reasoning::prepare_ordinary_for_read(
                    &bytes, None, cap,
                )
                .map_err(|error| {
                    use crate::internal::ai::observed_agents::reasoning::ReasoningFieldError;
                    let message = match error {
                        ReasoningFieldError::SourceTooLarge => "ordinary Codex export exceeds its input or credential-masked output expansion limit",
                        ReasoningFieldError::MalformedSource => "ordinary Codex export contains data that could not be credential-scanned",
                        ReasoningFieldError::UnsupportedShape => "ordinary Codex export could not complete its credential scan",
                    };
                    CliError::fatal(message)
                        .with_hint("check agent.max_transcript_read_bytes; use --raw --allow-raw for an audited inspection of the stored bytes")
                })?
                .0;
                drop(bytes);
                prepared
            } else {
                bytes
            }
        };
        let (redacted, _report) =
            crate::internal::ai::observed_agents::Redactor::new_default().redact(&ordinary);
        redacted.as_ref().to_vec()
    };

    emit_export_output(
        &args.checkpoint_id,
        wants_raw,
        effective_mode,
        redacted_at_capture,
        truncated,
        &emitted,
        &args,
        output,
    )?;
    if !transcript_captured {
        let agent_kind = capture
            .get_session(&row.session_id)
            .await
            .ok()
            .flatten()
            .and_then(|s| {
                crate::internal::ai::observed_agents::AgentKind::from_db_str(s.agent_kind.as_str())
            });
        let hint = if agent_kind == Some(crate::internal::ai::observed_agents::AgentKind::OpenCode)
        {
            "; OpenCode content is captured only while its sandboxed export bridge is available \
             (check `export_bridge` in `libra --json agent list --schema-version 2`)"
        } else {
            ""
        };
        emit_post_envelope_warning(format!(
            "checkpoint {} has no captured transcript (metadata-only capture), so the export is \
             empty{hint}",
            row.checkpoint_id
        ));
    }
    Ok(())
}

#[cfg(feature = "storage-redb")]
async fn checkpoint_ordinary_kind_with_store(
    capture: &dyn crate::storage::CaptureStore,
    row: &CheckpointRow,
) -> CliResult<crate::internal::ai::observed_agents::AgentKind> {
    let metadata =
        load_checkpoint_metadata_blob(&row.checkpoint_id, &row.tree_oid, &row.metadata_blob_oid)?;
    let document = crate::internal::ai::observed_agents::parse_canon_value(metadata.as_bytes())
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    let session = capture
        .get_session(&row.session_id)
        .await
        .map_err(|_| checkpoint_show_store_inconsistent())?
        .ok_or_else(checkpoint_show_store_inconsistent)?;
    let kind = session.agent_kind.as_str();
    if document
        .get("agent_kind")
        .is_some_and(|value| value.as_str() != Some(kind))
    {
        return Err(checkpoint_show_store_inconsistent());
    }
    crate::internal::ai::observed_agents::AgentKind::from_db_str(kind)
        .ok_or_else(checkpoint_show_store_inconsistent)
}

#[cfg(feature = "storage-redb")]
async fn checkpoint_reasoning_with_store(
    storage: &Path,
    capture: &dyn crate::storage::CaptureStore,
    rec: &crate::storage::capture_store::AgentCheckpointRecord,
) -> Option<serde_json::Value> {
    let session = capture.get_session(&rec.session_id).await.ok().flatten()?;
    let kind = session.agent_kind.as_str();
    if kind != "claude_code" {
        return None;
    }
    let config = crate::storage::runtime::open_repo_config_store_read_only(storage)
        .await
        .ok()?;
    let cap =
        crate::internal::ai::observed_agents::compliance::max_transcript_read_bytes_with_store(
            config.as_ref(),
        )
        .await
        .unwrap_or(1_048_576);
    let (bytes, _) = load_checkpoint_transcript_bytes_from_storage(
        storage,
        &rec.checkpoint_id,
        &rec.tree_oid,
        cap,
    )
    .ok()?;
    claude_show_reasoning(&bytes)
}

#[cfg(feature = "storage-sqlite")]
async fn export_sqlite(
    conn: DatabaseConnection,
    args: super::CheckpointExportArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    use crate::internal::ai::observed_agents::compliance::max_transcript_read_bytes;
    if args.reasoning_artifact.is_some() {
        return export_reasoning_artifact(&conn, &args, output).await;
    }
    let backend = conn.get_database_backend();

    // Fail-closed gate FIRST — before any checkpoint lookup. A raw request
    // without --allow-raw is refused, audited (granted=0), and returns
    // LBR-AGENT-013 regardless of whether the checkpoint exists. Gating
    // before the row load keeps the refusal fail-closed and avoids a
    // checkpoint-existence oracle (the error must not depend on whether
    // the id resolves).
    if args.raw && !args.allow_raw {
        write_export_audit(
            &conn,
            &args.checkpoint_id,
            args.output_path.as_deref(),
            args.justification.as_deref(),
            false,
        )
        .await?;
        return Err(CliError::fatal(
            "raw (un-redacted) checkpoint export requires --allow-raw".to_string(),
        )
        .with_stable_code(StableErrorCode::AgentRawAccessDenied)
        .with_hint("re-run with --allow-raw --raw to authorize (the access is audited)")
        .with_hint("or omit --raw to export the redacted transcript (no authorization needed)"));
    }

    let row = load_checkpoint_row(&conn, &args.checkpoint_id).await?;

    // Raw export only when BOTH the request (--raw) and authorization
    // (--allow-raw) are present. `--allow-raw` alone does NOT force a raw
    // export — it falls through to the redacted path — matching the
    // documented `--allow-raw --raw` contract.
    let wants_raw = args.raw && args.allow_raw;

    let cap = max_transcript_read_bytes()
        .await
        .map_err(|e| CliError::fatal(format!("read max_transcript_read_bytes config: {e:#}")))?;
    let (bytes, truncated, redacted_at_capture) =
        load_checkpoint_transcript_bytes_with_layout(&row, cap)?;
    if args.thinking {
        return emit_pi_thinking_export(&row, &bytes, &args, output);
    }
    let transcript_captured = !bytes.is_empty();
    let effective_mode = export_effective_mode(wants_raw, redacted_at_capture);

    let emitted = if wants_raw {
        // Grant: audit the raw access, then emit the un-redacted bytes.
        write_export_audit(
            &conn,
            &args.checkpoint_id,
            args.output_path.as_deref(),
            args.justification.as_deref(),
            true,
        )
        .await?;
        bytes
    } else {
        // Default redacted path — no --allow-raw, no audit; just scrub.
        let ordinary = if bytes.is_empty() {
            bytes
        } else {
            let kind = checkpoint_ordinary_kind(&conn, &row).await?;
            if kind == crate::internal::ai::observed_agents::AgentKind::OpenCode {
                if truncated {
                    return Err(CliError::fatal(
                        "ordinary OpenCode export exceeds the configured read cap; increase agent.max_transcript_read_bytes or use --raw --allow-raw for an audited bounded inspection",
                    ));
                }
                crate::internal::ai::observed_agents::opencode_export::strip_legacy_opencode_reader_bytes(&bytes)
                    .map_err(|_| CliError::fatal("ordinary OpenCode export is invalid or incomplete; use --raw --allow-raw for an audited inspection"))?
            } else if kind == crate::internal::ai::observed_agents::AgentKind::Codex {
                let prepared = crate::internal::ai::observed_agents::codex_reasoning::prepare_ordinary_for_read(
                    &bytes, None, cap,
                )
                .map_err(|error| {
                    use crate::internal::ai::observed_agents::reasoning::ReasoningFieldError;
                    let message = match error {
                        ReasoningFieldError::SourceTooLarge => "ordinary Codex export exceeds its input or credential-masked output expansion limit",
                        ReasoningFieldError::MalformedSource => "ordinary Codex export contains data that could not be credential-scanned",
                        ReasoningFieldError::UnsupportedShape => "ordinary Codex export could not complete its credential scan",
                    };
                    CliError::fatal(message)
                        .with_hint("check agent.max_transcript_read_bytes; use --raw --allow-raw for an audited inspection of the stored bytes")
                })?
                .0;
                drop(bytes);
                prepared
            } else {
                bytes
            }
        };
        let (redacted, _report) =
            crate::internal::ai::observed_agents::Redactor::new_default().redact(&ordinary);
        redacted.as_ref().to_vec()
    };
    let _ = backend; // backend used inside helpers

    emit_export_output(
        &args.checkpoint_id,
        wants_raw,
        effective_mode,
        redacted_at_capture,
        truncated,
        &emitted,
        &args,
        output,
    )?;
    if !transcript_captured {
        warn_empty_checkpoint_transcript(&conn, &row).await;
    }
    Ok(())
}

/// A checkpoint recorded without a transcript (metadata-only capture)
/// exports zero bytes. Say so once the export is written, so an empty file is
/// never mistaken for captured content; for OpenCode, name the export bridge
/// whose unavailability causes it.
#[cfg(feature = "storage-sqlite")]
async fn warn_empty_checkpoint_transcript(conn: &DatabaseConnection, row: &CheckpointRow) {
    use crate::internal::ai::observed_agents::AgentKind;

    let agent_kind = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT agent_kind FROM agent_session WHERE session_id = ?",
            [row.session_id.as_str().into()],
        ))
        .await
        .ok()
        .flatten()
        .and_then(|session| session.try_get_by::<String, _>("agent_kind").ok())
        .and_then(|kind| AgentKind::from_db_str(&kind));
    let hint = if agent_kind == Some(AgentKind::OpenCode) {
        "; OpenCode content is captured only while its sandboxed export bridge is available \
         (check `export_bridge` in `libra --json agent list --schema-version 2`)"
    } else {
        ""
    };
    emit_post_envelope_warning(format!(
        "checkpoint {} has no captured transcript (metadata-only capture), so the export is \
         empty{hint}",
        row.checkpoint_id
    ));
}

/// Opaque artifact access is authorized and audited before any lookup/body
/// read. Publication is private and no-clobber; an audit grant authorizes the
/// attempt, and is retained even when a later lookup or file operation fails.
#[cfg(feature = "storage-sqlite")]
async fn export_reasoning_artifact(
    conn: &DatabaseConnection,
    args: &super::CheckpointExportArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    use crate::internal::ai::observed_agents::compliance::REASONING_ARTIFACT_EXPORT_ACTION;

    let digest = args
        .reasoning_artifact
        .as_deref()
        .ok_or_else(checkpoint_show_store_inconsistent)?;
    let destination = args.output_path.as_deref().filter(|path| !path.is_empty());
    // Unix uses 0600; Windows creates a protected owner-only ACL file. Other
    // platforms without an owner-only primitive refuse rather than inherit a
    // broad ACL.
    let private_output_supported = cfg!(any(unix, windows));
    let authorized = private_output_supported
        && args.allow_raw
        && !args.raw
        && args
            .justification
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
        && destination.is_some()
        && digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    write_export_audit_action(
        conn,
        &args.checkpoint_id,
        destination,
        args.justification.as_deref(),
        REASONING_ARTIFACT_EXPORT_ACTION,
        authorized,
    )
    .await?;
    if !private_output_supported {
        return Err(CliError::fatal("private opaque reasoning export is unavailable on this platform; use a supported Unix or Windows installation with owner-only file permissions or ACL")
            .with_stable_code(StableErrorCode::AgentRawAccessDenied));
    }
    if !authorized {
        return Err(CliError::fatal("opaque reasoning export requires --allow-raw, a nonempty --justification, a lowercase SHA256 and -o; do not combine it with --raw")
            .with_stable_code(StableErrorCode::AgentRawAccessDenied)
            .with_hint("choose a new private output path; artifact bytes are never sent to stdout"));
    }
    let path = Path::new(destination.ok_or_else(checkpoint_show_store_inconsistent)?);
    let private_output = PrivateReasoningOutput::prepare(path)?;
    let row = load_checkpoint_row(conn, &args.checkpoint_id).await?;
    let storage = util::try_get_storage_path(None)
        .map_err(|_| CliError::fatal("reasoning export requires a Libra repository"))?;
    let bytes = load_reasoning_artifact_bytes(&storage, &row.tree_oid, &row.checkpoint_id, digest)?;
    private_output.commit(&bytes)?;
    if output.is_json() {
        emit_json_data(
            "agent_reasoning_artifact_export",
            &serde_json::json!({
                "checkpoint_id": args.checkpoint_id, "sha256": digest, "bytes": bytes.len(),
                "output_path": destination, "decrypt_capability": "none",
            }),
            output,
        )?;
    } else if !output.quiet {
        println!(
            "Exported {} opaque reasoning artifact byte(s) to the private output file",
            bytes.len()
        );
    }
    Ok(())
}

/// Byte verification for the single audited export caller. Ordinary show,
/// transcript/skill/scoped readers consume only the metadata proof helper.
fn load_reasoning_artifact_bytes(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
    digest: &str,
) -> CliResult<Vec<u8>> {
    use sha2::{Digest, Sha256};

    use crate::internal::ai::traces::REASONING_ARTIFACT_TOTAL_MAX_BYTES;
    let entries = load_reasoning_artifact_entries(storage, tree_oid, checkpoint_id)?;
    let entry = entries.iter().find(|entry| entry.sha256 == digest)
        .ok_or_else(|| CliError::fatal("the selected reasoning artifact is not declared by this checkpoint; inspect checkpoint show --json and choose its SHA256"))?;
    if entry
        .byte_len
        .is_some_and(|len| len > REASONING_ARTIFACT_TOTAL_MAX_BYTES)
    {
        return Err(checkpoint_show_store_inconsistent());
    }
    let oid = crate::internal::object_format::parse_repo_oid(&entry.oid)
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    let (bytes, truncated) =
        read_checkpoint_object_bounded(storage, &oid, REASONING_ARTIFACT_TOTAL_MAX_BYTES)
            .map_err(|_| checkpoint_show_store_inconsistent())?;
    if truncated
        || entry.byte_len.is_some_and(|len| len != bytes.len() as u64)
        || hex::encode(Sha256::digest(&bytes)) != digest
    {
        return Err(checkpoint_show_store_inconsistent());
    }
    Ok(bytes)
}

/// Load one checkpoint catalog row or fail with an actionable message.
#[cfg(feature = "storage-sqlite")]
async fn load_checkpoint_row(
    conn: &(impl ConnectionTrait + ?Sized),
    checkpoint_id: &str,
) -> Result<CheckpointRow, CliError> {
    if !table_exists(conn, "agent_checkpoint").await? {
        return Err(CliError::fatal(format!(
            "no checkpoint matches '{checkpoint_id}': agent_checkpoint table not present (run `libra init`?)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let backend = conn.get_database_backend();
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT checkpoint_id, session_id, scope, parent_commit, tree_oid, \
                    metadata_blob_oid, traces_commit, created_at \
             FROM agent_checkpoint WHERE checkpoint_id = ? LIMIT 1",
            [checkpoint_id.into()],
        ))
        .await
        .map_err(|e| CliError::fatal(format!("failed to query agent_checkpoint: {e}")))?
        .ok_or_else(|| {
            CliError::fatal(format!("no checkpoint matches '{checkpoint_id}'"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
    Ok(CheckpointRow {
        checkpoint_id: row.try_get_by("checkpoint_id").unwrap_or_default(),
        session_id: row.try_get_by("session_id").unwrap_or_default(),
        scope: row.try_get_by("scope").unwrap_or_default(),
        parent_commit: row.try_get_by("parent_commit").ok().flatten(),
        tree_oid: row.try_get_by("tree_oid").unwrap_or_default(),
        metadata_blob_oid: row.try_get_by("metadata_blob_oid").unwrap_or_default(),
        traces_commit: row.try_get_by("traces_commit").unwrap_or_default(),
        created_at: row.try_get_by("created_at").unwrap_or_default(),
    })
}

fn export_effective_mode(wants_raw: bool, redacted_at_capture: bool) -> &'static str {
    if !wants_raw {
        "redacted"
    } else if redacted_at_capture {
        "redacted_only"
    } else {
        "raw"
    }
}

/// A prepared private reasoning-export destination.
///
/// Unix stages a 0600 temporary file beside the destination and publishes it
/// no-clobber. Windows creates the final path with `CREATE_NEW` and a protected
/// owner-only DACL, writes and flushes it, and removes a partial file on any
/// write or validation failure.
struct PrivateReasoningOutput {
    path: PathBuf,
    #[cfg(unix)]
    staged: tempfile::NamedTempFile,
}

impl PrivateReasoningOutput {
    fn prepare(path: &Path) -> CliResult<Self> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => {
                return Err(CliError::fatal(
                    "reasoning export destination already exists; choose a new path (no file is overwritten)",
                ));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(CliError::fatal(
                    "cannot inspect reasoning export destination; check directory permissions and choose a new path",
                ));
            }
        }
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let staged = tempfile::NamedTempFile::new_in(parent).map_err(|_| {
                CliError::fatal(
                    "cannot create private reasoning export file; check that the output directory exists and is writable",
                )
            })?;
            staged
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600))
                .map_err(|_| {
                    CliError::fatal(
                        "cannot make reasoning export private; check output directory permissions",
                    )
                })?;
            Ok(Self {
                path: path.to_path_buf(),
                staged,
            })
        }

        #[cfg(windows)]
        {
            if !parent.is_dir() {
                return Err(CliError::fatal(
                    "cannot create private reasoning export file; check that the output directory exists and is writable",
                ));
            }
            Ok(Self {
                path: path.to_path_buf(),
            })
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = parent;
            Ok(Self {
                path: path.to_path_buf(),
            })
        }
    }

    fn commit(self, bytes: &[u8]) -> CliResult<()> {
        #[cfg(unix)]
        {
            use std::io::Write;

            let mut this = self;
            this.staged
                .write_all(bytes)
                .and_then(|()| this.staged.flush())
                .and_then(|()| this.staged.as_file().sync_all())
                .map_err(|_| {
                    CliError::fatal(
                        "cannot finish private reasoning export; check free space and directory permissions (no output was published)",
                    )
                })?;
            this.staged.persist_noclobber(&this.path).map_err(|_| {
                CliError::fatal(
                    "cannot publish reasoning export without replacing a destination; choose a new writable path (existing files are preserved)",
                )
            })?;
            Ok(())
        }

        #[cfg(windows)]
        {
            use std::io::Write;

            let mut file = match crate::utils::windows_fs::create_private_file(&self.path) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(CliError::fatal(
                        "cannot publish reasoning export without replacing a destination; choose a new writable path (existing files are preserved)",
                    ));
                }
                Err(_) => {
                    return Err(CliError::fatal(
                        "cannot create private reasoning export file; check that the output directory exists and is writable",
                    ));
                }
            };
            let finished = file
                .write_all(bytes)
                .and_then(|()| file.flush())
                .and_then(|()| file.sync_all())
                .and_then(|()| crate::utils::windows_fs::validate_owner_only(&file));
            if finished.is_err() {
                drop(file);
                let _ = crate::utils::worktree_blob::remove_worktree_entry(&self.path);
                return Err(CliError::fatal(
                    "cannot finish private reasoning export; check free space and directory permissions (no output was published)",
                ));
            }
            Ok(())
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (self, bytes);
            Err(CliError::fatal(
                "private opaque reasoning export is unavailable on this platform; use a supported Unix or Windows installation with owner-only file permissions or ACL",
            )
            .with_stable_code(StableErrorCode::AgentRawAccessDenied))
        }
    }
}

fn write_private_export_file(path_str: &str, bytes: &[u8], force: bool) -> CliResult<()> {
    use std::io::Write;

    if path_str.is_empty() {
        return Err(CliError::fatal("export output path must not be empty")
            .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    let path = Path::new(path_str);
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CliError::fatal(format!(
                    "refusing to write export through symlink '{}'",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            if meta.is_dir() {
                return Err(CliError::fatal(format!(
                    "export destination '{}' is a directory",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            if !force {
                return Err(CliError::fatal(format!(
                    "refusing to overwrite existing export file '{}'",
                    path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_hint("choose a new path or pass `--force` to overwrite."));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::fatal(format!(
                "cannot inspect export destination '{}': {err}",
                path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|e| {
        CliError::fatal(format!(
            "failed to prepare export directory '{}': {e}",
            parent.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let mut staged = tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        CliError::fatal(format!("failed to stage export file '{path_str}': {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staged
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| {
                CliError::fatal(format!(
                    "failed to set private 0600 permissions on '{path_str}': {e}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
    }
    staged
        .write_all(bytes)
        .and_then(|()| staged.flush())
        .map_err(|e| {
            CliError::fatal(format!("failed to write export to '{path_str}': {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    if !force {
        staged.persist_noclobber(path).map_err(|err| {
            if err.error.kind() == std::io::ErrorKind::AlreadyExists {
                CliError::fatal(format!(
                    "refusing to overwrite existing export file '{path_str}'"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_hint("choose a new path or pass `--force` to overwrite.")
            } else {
                CliError::fatal(format!(
                    "failed to publish export to '{path_str}': {}",
                    err.error
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            }
        })?;
    } else {
        if let Ok(meta) = std::fs::symlink_metadata(path)
            && meta.file_type().is_symlink()
        {
            return Err(CliError::fatal(format!(
                "refusing to write export through symlink '{}'",
                path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        staged.persist(path).map_err(|err| {
            CliError::fatal(format!(
                "failed to replace export at '{path_str}': {}",
                err.error
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    Ok(())
}

/// `--thinking`: project the stored redacted Pi transcript into its thinking
/// blocks (PI-33). The bytes are exactly what the default redacted export
/// emits, so this projection needs no raw authorization and no audit row.
fn emit_pi_thinking_export(
    row: &CheckpointRow,
    bytes: &[u8],
    args: &super::CheckpointExportArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    use crate::internal::ai::observed_agents::builtin::pi::{
        pi_retained_thinking_blocks_json, pi_worker_frame_authorized,
    };

    let metadata =
        load_checkpoint_metadata_blob(&row.checkpoint_id, &row.tree_oid, &row.metadata_blob_oid)?;
    let document = crate::internal::ai::observed_agents::parse_canon_value(metadata.as_bytes())
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    let agent_kind = document.get("agent_kind").and_then(|value| value.as_str());
    if agent_kind != Some("pi") {
        return Err(CliError::fatal(format!(
            "--thinking is only supported for Pi checkpoints (this checkpoint is {})",
            agent_kind.unwrap_or("unknown")
        ))
        .with_hint("choose a pi__ checkpoint from `libra agent checkpoint list`, or export the transcript without --thinking"));
    }

    let blocks = if bytes.is_empty() {
        serde_json::Value::Array(Vec::new())
    } else {
        let frame = pi_worker_frame_authorized(bytes, None).map_err(|error| {
            CliError::fatal(format!(
                "project Pi thinking from the stored transcript: {error}"
            ))
        })?;
        pi_retained_thinking_blocks_json(&frame.thinking).map_err(|error| {
            CliError::fatal(format!("encode the projected Pi thinking blocks: {error}"))
        })?
    };
    let count = blocks.as_array().map_or(0, Vec::len);

    let mut jsonl = String::new();
    for block in blocks.as_array().into_iter().flatten() {
        let line = serde_json::to_string(block)
            .map_err(|error| CliError::fatal(format!("encode one Pi thinking block: {error}")))?;
        jsonl.push_str(&line);
        jsonl.push('\n');
    }

    let destination = args.output_path.as_deref();
    if let Some(path) = destination {
        write_private_export_file(path, jsonl.as_bytes(), args.force)?;
    } else if !output.is_json() {
        use std::io::Write;
        std::io::stdout().write_all(jsonl.as_bytes()).map_err(|e| {
            CliError::fatal(format!("failed to write thinking export to stdout: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    if output.is_json() {
        emit_json_data(
            "agent_pi_thinking_export",
            &serde_json::json!({
                "checkpoint_id": row.checkpoint_id,
                "agent_kind": "pi",
                "thinking_blocks": count,
                "output_path": destination,
                "blocks": blocks,
            }),
            output,
        )?;
    } else if !output.quiet
        && let Some(path) = destination
    {
        println!("Exported {count} Pi thinking block(s) to {path}");
    }
    if bytes.is_empty() {
        emit_post_envelope_warning(format!(
            "checkpoint {} has no captured transcript (metadata-only capture), so no Pi thinking is available",
            row.checkpoint_id
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn emit_export_output(
    checkpoint_id: &str,
    wants_raw: bool,
    effective_mode: &'static str,
    redacted_at_capture: bool,
    truncated: bool,
    emitted: &[u8],
    args: &super::CheckpointExportArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if wants_raw && redacted_at_capture && !output.quiet && !output.is_json() {
        eprintln!(
            "Note: checkpoint '{checkpoint_id}' stores a capture-time redacted transcript only \
             (no unredacted raw transcript is retained in traces); exporting the stored bytes."
        );
    }
    if let Some(path) = &args.output_path {
        write_private_export_file(path, emitted, args.force)?;
        if output.is_json() {
            emit_json_data(
                "agent_checkpoint_export",
                &serde_json::json!({
                    "checkpoint_id": checkpoint_id,
                    "raw": wants_raw,
                    "effective_mode": effective_mode,
                    "bytes": emitted.len(),
                    "truncated": truncated,
                    "output_path": path,
                }),
                output,
            )?;
        } else if !output.quiet {
            let kind = if wants_raw { "raw" } else { "redacted" };
            println!(
                "Exported {} {kind} transcript byte(s) to {path}{}",
                emitted.len(),
                if truncated { " (truncated at cap)" } else { "" }
            );
        }
    } else {
        use std::io::Write;
        std::io::stdout().write_all(emitted).map_err(|e| {
            CliError::fatal(format!("failed to write export to stdout: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    Ok(())
}

fn load_checkpoint_transcript_bytes(
    row: &CheckpointRow,
    cap: u64,
) -> Result<(Vec<u8>, bool), CliError> {
    let (bytes, truncated, _) = load_checkpoint_transcript_bytes_with_layout(row, cap)?;
    Ok((bytes, truncated))
}

/// Read the checkpoint's stored transcript blob(s) from the E4-libra tree,
/// enforcing the `max_transcript_read_bytes` cap. Returns `(bytes,
/// truncated, redacted_at_capture)`. Chunked transcripts are concatenated in
/// manifest `parts` order (never by globbing tree names).
fn load_checkpoint_transcript_bytes_with_layout(
    row: &CheckpointRow,
    cap: u64,
) -> Result<(Vec<u8>, bool, bool), CliError> {
    let storage = util::try_get_storage_path(None)
        .map_err(|e| CliError::fatal(format!("not in a libra repository: {e}")))?;
    load_checkpoint_transcript_with_layout_from_storage(
        &storage,
        &row.checkpoint_id,
        &row.tree_oid,
        cap,
    )
}

/// Read a bounded checkpoint transcript using an already-resolved repository
/// storage path. Keeping the object traversal here ensures checkpoint
/// preview/export paths agree on the E4-libra manifest/chunk rules.
pub(super) fn load_checkpoint_transcript_bytes_from_storage(
    storage: &Path,
    checkpoint_id: &str,
    tree_oid: &str,
    cap: u64,
) -> Result<(Vec<u8>, bool), CliError> {
    let (bytes, truncated, _) =
        load_checkpoint_transcript_with_layout_from_storage(storage, checkpoint_id, tree_oid, cap)?;
    Ok((bytes, truncated))
}

fn load_checkpoint_transcript_with_layout_from_storage(
    storage: &Path,
    checkpoint_id: &str,
    tree_oid: &str,
    cap: u64,
) -> Result<(Vec<u8>, bool, bool), CliError> {
    let root = read_tree_object(storage, tree_oid).map_err(CliError::fatal)?;
    let checkpoint_tree = subtree(storage, &root, "checkpoint").map_err(CliError::fatal)?;
    let prefix = checkpoint_id
        .get(..2)
        .ok_or_else(|| CliError::fatal(format!("checkpoint id '{checkpoint_id}' too short")))?;
    let prefix_tree = subtree(storage, &checkpoint_tree, prefix).map_err(CliError::fatal)?;
    let inner = subtree(storage, &prefix_tree, &checkpoint_id[2..]).map_err(CliError::fatal)?;

    let artifacts = reasoning_artifact_tree_oids(storage, &inner)?;
    let ordinary = checkpoint_plain_files(storage, &inner, &artifacts)?;
    let manifest = match checkpoint_plain_manifest(storage, &inner, &artifacts, &ordinary)? {
        Some(manifest) => manifest,
        None => {
            let (bytes, truncated) = read_legacy_v1_transcript(storage, &inner, cap)?;
            return Ok((bytes, truncated, false));
        }
    };
    let oids = checkpoint_transcript_oids(storage, &inner, &manifest, &artifacts)?;

    let mut bytes: Vec<u8> = Vec::new();
    let mut truncated = false;
    for hash in oids {
        let remaining = cap.saturating_sub(bytes.len() as u64);
        if remaining == 0 {
            truncated = true;
            break;
        }
        // Bounded read: never decompress more than `remaining` content
        // bytes into memory, so a hostile/corrupt blob whose inflated size
        // dwarfs the cap cannot force an unbounded allocation.
        let (part, part_truncated) = read_checkpoint_object_bounded(storage, &hash, remaining)
            .map_err(|e| CliError::fatal(format!("read transcript blob {hash}: {e}")))?;
        bytes.extend_from_slice(&part);
        if part_truncated {
            truncated = true;
            break;
        }
    }
    Ok((bytes, truncated, true))
}

/// Pre-manifest checkpoints store the transcript as `transcript/<file>`.
/// Read those regular files in name order. A missing transcript tree keeps
/// the historical not-exportable error and does not echo file bytes.
fn read_legacy_v1_transcript(
    storage: &Path,
    inner: &Tree,
    cap: u64,
) -> Result<(Vec<u8>, bool), CliError> {
    let transcript_tree = subtree(storage, inner, "transcript").map_err(|_| {
        CliError::fatal(
            "checkpoint has no manifest.json (legacy layout not exportable)".to_string(),
        )
    })?;
    let mut files: Vec<_> = transcript_tree
        .tree_items
        .iter()
        .filter(|item| item.mode == TreeItemMode::Blob)
        .collect();
    files.sort_by(|left, right| left.name.cmp(&right.name));
    if files.is_empty() {
        return Err(CliError::fatal(
            "checkpoint has no manifest.json (legacy layout not exportable)".to_string(),
        ));
    }
    let mut bytes = Vec::new();
    let mut truncated = false;
    for item in files {
        let remaining = cap.saturating_sub(bytes.len() as u64);
        if remaining == 0 {
            truncated = true;
            break;
        }
        let (part, part_truncated) = read_checkpoint_object_bounded(storage, &item.id, remaining)
            .map_err(|_| {
            CliError::fatal(
                "legacy checkpoint transcript could not be read; run `libra agent doctor`"
                    .to_string(),
            )
        })?;
        bytes.extend_from_slice(&part);
        if part_truncated {
            truncated = true;
            break;
        }
    }
    Ok((bytes, truncated))
}

/// Metadata may omit the provider in old checkpoints. A present value must
/// agree with the catalog, and the metadata must belong to this ordinary tree.
#[cfg(feature = "storage-sqlite")]
async fn checkpoint_ordinary_kind(
    conn: &DatabaseConnection,
    row: &CheckpointRow,
) -> CliResult<crate::internal::ai::observed_agents::AgentKind> {
    let metadata =
        load_checkpoint_metadata_blob(&row.checkpoint_id, &row.tree_oid, &row.metadata_blob_oid)?;
    let document = crate::internal::ai::observed_agents::parse_canon_value(metadata.as_bytes())
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    let session = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT agent_kind FROM agent_session WHERE session_id = ?",
            [row.session_id.as_str().into()],
        ))
        .await
        .map_err(|_| checkpoint_show_store_inconsistent())?
        .ok_or_else(checkpoint_show_store_inconsistent)?;
    let kind = session
        .try_get_by::<String, _>("agent_kind")
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    if document
        .get("agent_kind")
        .is_some_and(|value| value.as_str() != Some(kind.as_str()))
    {
        return Err(checkpoint_show_store_inconsistent());
    }
    crate::internal::ai::observed_agents::AgentKind::from_db_str(&kind)
        .ok_or_else(checkpoint_show_store_inconsistent)
}

#[cfg(feature = "storage-sqlite")]
async fn checkpoint_reasoning(
    conn: &DatabaseConnection,
    row: &sea_orm::QueryResult,
    checkpoint_id: &str,
) -> Option<serde_json::Value> {
    let session_id = row.try_get_by::<String, _>("session_id").ok()?;
    let session = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            "SELECT agent_kind FROM agent_session WHERE session_id = ?",
            [session_id.into()],
        ))
        .await
        .ok()
        .flatten()?;
    let kind = session.try_get_by::<String, _>("agent_kind").ok()?;
    if kind == "codex" {
        // Failed reads are visible as a fixed, content-free facet. Never use
        // metadata strings or original object bytes as a fallback body.
        return Some(
            match codex_checkpoint_reasoning(conn, checkpoint_id).await {
                Ok(reasoning) => reasoning,
                Err(_) => serde_json::json!({
                    "availability": "unavailable", "readable": [],
                    "encrypted_content": [], "readable_obtained": false,
                    "reason": "checkpoint_unreadable",
                    "hint": "run libra agent doctor and check agent.max_transcript_read_bytes before retrying",
                }),
            },
        );
    }
    if kind != "claude_code" {
        return None;
    }
    let tree_oid = row.try_get_by::<String, _>("tree_oid").ok()?;
    let cap = crate::internal::ai::observed_agents::compliance::max_transcript_read_bytes()
        .await
        .unwrap_or(1_048_576);
    let storage = util::try_get_storage_path(None).ok()?;
    let (bytes, _) =
        load_checkpoint_transcript_bytes_from_storage(&storage, checkpoint_id, &tree_oid, cap)
            .ok()?;
    claude_show_reasoning(&bytes)
}

#[cfg(feature = "storage-sqlite")]
async fn codex_checkpoint_reasoning(
    conn: &DatabaseConnection,
    checkpoint_id: &str,
) -> CliResult<serde_json::Value> {
    use crate::internal::ai::observed_agents::{
        AgentKind, CanonValue, SemanticRecord, TRANSCRIPT_READ_HARD_CAP_BYTES, codex_reasoning,
        compliance::max_transcript_read_bytes, parse_canon_value,
    };
    let row = load_checkpoint_row(conn, checkpoint_id).await?;
    if checkpoint_ordinary_kind(conn, &row).await? != AgentKind::Codex {
        return Err(checkpoint_show_store_inconsistent());
    }
    let cap = max_transcript_read_bytes()
        .await
        .map_err(|_| checkpoint_show_store_inconsistent())?
        .min(TRANSCRIPT_READ_HARD_CAP_BYTES);
    let (bytes, truncated) = load_checkpoint_transcript_bytes(&row, cap)?;
    if bytes.is_empty() {
        return Ok(serde_json::json!({
            "availability": "unavailable", "reason": "no_transcript",
            "readable": [], "encrypted_content": [],
            "readable_obtained": false, "redacted": false,
        }));
    }
    let (prepared, decoded_report, source_partial) =
        codex_reasoning::prepare_ordinary_for_read(&bytes, None, cap)
            .map_err(|_| checkpoint_show_store_inconsistent())?;
    let (redacted, byte_report) =
        crate::internal::ai::observed_agents::Redactor::new_default().redact(&prepared);
    let mut partial = truncated || source_partial;
    let mut readable = Vec::new();
    let mut encrypted_content = Vec::new();
    for line in redacted.bytes().split(|byte| *byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        // Bound parsing allocations independently of the full transcript cap.
        if line.len() > 1_048_576 {
            partial = true;
            continue;
        }
        let Ok(document) = parse_canon_value(line) else {
            partial = true;
            continue;
        };
        if document.get("type").and_then(CanonValue::as_str) != Some("response_item") {
            continue;
        }
        let Some(payload) = document.get("payload") else {
            partial = true;
            continue;
        };
        let Some(classified) = codex_reasoning::classify_payload(payload) else {
            continue;
        };
        partial |= classified.unsupported();
        for record in classified.records {
            if let SemanticRecord::Reasoning { text, .. } = record {
                readable.push(text.as_str().to_owned());
            }
        }
        if let Some(CanonValue::Str(text)) = payload.get("encrypted_content")
            && !text.is_empty()
        {
            encrypted_content.push(text.clone());
        }
    }
    Ok(serde_json::json!({
        "availability": if partial { "partial" } else { "unproven" },
        "redacted": decoded_report.match_count() != 0 || byte_report.match_count() != 0,
        "readable_obtained": !readable.is_empty(), "readable": readable,
        "encrypted_content": encrypted_content,
    }))
}

fn claude_show_reasoning(bytes: &[u8]) -> Option<serde_json::Value> {
    let (redacted, _) = crate::internal::ai::observed_agents::Redactor::new_default().redact(bytes);
    let assessment =
        crate::internal::ai::observed_agents::assess_claude_ordinary_transcript(redacted.bytes());
    if !assessment.data_obtained() {
        return None;
    }
    Some(serde_json::json!({
        "availability": "unproven",
        "readable": assessment.readable,
        "signatures": assessment.signatures,
        "redacted_data": assessment.redacted_data,
        "readable_obtained": assessment.readable_obtained(),
    }))
}

/// Append one `agent_audit_log` row for a raw checkpoint export (or its
/// fail-closed refusal). Actor identity is resolved from the committer
/// env vars (never the checkpoint's hardcoded `Libra <ai@libra>`).
#[cfg(feature = "storage-sqlite")]
async fn write_export_audit(
    conn: &DatabaseConnection,
    checkpoint_id: &str,
    export_path: Option<&str>,
    justification: Option<&str>,
    granted: bool,
) -> Result<(), CliError> {
    write_export_audit_action(
        conn,
        checkpoint_id,
        export_path,
        justification,
        "raw_export",
        granted,
    )
    .await
}

#[cfg(feature = "storage-sqlite")]
async fn write_export_audit_action(
    conn: &DatabaseConnection,
    checkpoint_id: &str,
    export_path: Option<&str>,
    justification: Option<&str>,
    action: &'static str,
    granted: bool,
) -> Result<(), CliError> {
    use crate::internal::ai::observed_agents::compliance::{
        AuditRecord, AuditScope, write_audit_record,
    };
    let user_name = std::env::var("GIT_COMMITTER_NAME")
        .ok()
        .or_else(|| std::env::var("GIT_AUTHOR_NAME").ok())
        .or_else(|| std::env::var("LIBRA_COMMITTER_NAME").ok())
        .filter(|s| !s.is_empty());
    let user_email = std::env::var("GIT_COMMITTER_EMAIL")
        .ok()
        .or_else(|| std::env::var("EMAIL").ok())
        .or_else(|| std::env::var("LIBRA_COMMITTER_EMAIL").ok())
        .filter(|s| !s.is_empty());
    let record = AuditRecord::new(
        uuid::Uuid::new_v4().to_string(),
        chrono::Utc::now().to_rfc3339(),
        (user_email, user_name),
        action,
        checkpoint_id,
        AuditScope::Transcript,
        export_path.map(str::to_string),
        justification.map(str::to_string),
        granted,
    );
    write_audit_record(conn, &record)
        .await
        .map_err(|e| CliError::fatal(format!("append audit record: {e:#}")))
}

pub(super) fn load_checkpoint_metadata_blob(
    checkpoint_id: &str,
    tree_oid: &str,
    oid: &str,
) -> Result<String, CliError> {
    let storage = util::try_get_storage_path(None)
        .map_err(|e| CliError::fatal(format!("not in a libra repository: {e}")))?;
    load_checkpoint_metadata_blob_from_storage(&storage, checkpoint_id, tree_oid, oid)
}

fn load_checkpoint_metadata_blob_from_storage(
    storage: &Path,
    checkpoint_id: &str,
    tree_oid: &str,
    oid: &str,
) -> Result<String, CliError> {
    let hash = crate::internal::object_format::parse_repo_oid(oid)
        .map_err(|e| CliError::fatal(format!("invalid metadata_blob_oid '{oid}': {e}")))?;
    let root = read_tree_object(storage, tree_oid).map_err(CliError::fatal)?;
    // Historical v1 catalog rows may point directly at the checkpoint leaf.
    // This exception is restricted to layouts that predate reasoning artifacts.
    let inner = if tree_entry(&root, "checkpoint").is_none()
        && tree_entry(&root, "metadata.json").is_some_and(|item| item.mode == TreeItemMode::Blob)
        && tree_entry(&root, "transcript").is_some_and(|item| item.mode == TreeItemMode::Tree)
        && tree_entry(&root, "manifest.json").is_none()
        && tree_entry(&root, "reasoning").is_none()
    {
        root
    } else {
        let checkpoint = subtree(storage, &root, "checkpoint").map_err(CliError::fatal)?;
        let prefix = checkpoint_id.get(..2).ok_or_else(|| {
            CliError::fatal("checkpoint id is too short to resolve metadata".to_string())
        })?;
        let prefix_tree = subtree(storage, &checkpoint, prefix).map_err(CliError::fatal)?;
        subtree(storage, &prefix_tree, &checkpoint_id[2..]).map_err(CliError::fatal)?
    };
    let metadata =
        tree_entry(&inner, "metadata.json").ok_or_else(checkpoint_show_store_inconsistent)?;
    if metadata.mode != TreeItemMode::Blob || metadata.id != hash {
        return Err(checkpoint_show_store_inconsistent());
    }
    let artifacts = reasoning_artifact_tree_oids(storage, &inner)?;
    reject_artifact_alias(&hash, &artifacts)?;
    let ordinary = checkpoint_plain_files(storage, &inner, &artifacts)?;
    if let Some(manifest) = checkpoint_plain_manifest(storage, &inner, &artifacts, &ordinary)? {
        let binding = manifest
            .get("entries")
            .and_then(|entries| entries.get("metadata"))
            .ok_or_else(checkpoint_show_store_inconsistent)?;
        if binding.get("path").and_then(|value| value.as_str()) != Some("metadata.json")
            || binding.get("oid").and_then(|value| value.as_str()) != Some(oid)
        {
            return Err(checkpoint_show_store_inconsistent());
        }
        checkpoint_transcript_oids(storage, &inner, &manifest, &artifacts)?;
    }
    let (raw, truncated) = read_checkpoint_object_bounded(
        storage,
        &hash,
        crate::internal::ai::checkpoint_reader::CHECKPOINT_METADATA_READ_MAX_BYTES,
    )
    .map_err(|e| {
        CliError::fatal(format!(
            "failed to read metadata blob {oid} from object store: {e}"
        ))
    })?;
    if truncated {
        return Err(CliError::fatal(format!(
            "metadata blob {oid} exceeds the metadata size cap; refusing (corrupt or hostile checkpoint)"
        )));
    }
    let metadata = String::from_utf8(raw)
        .map_err(|e| CliError::fatal(format!("metadata blob {oid} is not UTF-8: {e}")))?;
    let value = crate::internal::ai::observed_agents::parse_canon_value(metadata.as_bytes())
        .map_err(|_| checkpoint_show_store_inconsistent())?;
    if value.get("agent_kind").and_then(|value| value.as_str()) == Some("opencode") {
        let safe = crate::internal::ai::observed_agents::opencode_export::strip_legacy_opencode_reader_bytes(metadata.as_bytes())
            .map_err(|_| checkpoint_show_store_inconsistent())?;
        String::from_utf8(safe).map_err(|_| checkpoint_show_store_inconsistent())
    } else {
        Ok(metadata)
    }
}

/// Legacy catalog summaries do not require a hydrated root object. Missing
/// root objects with a valid repository OID omit the optional artifact proof,
/// with a fixed diagnostic; present corrupt objects and incomplete layouts
/// still refuse. The separately audited export never uses this fallback.
fn load_reasoning_artifact_entries_for_show(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
) -> CliResult<Option<Vec<crate::internal::ai::checkpoint_reader::ReasoningArtifactMetadata>>> {
    let oid = crate::internal::object_format::parse_repo_oid(tree_oid)
        .map_err(|_| checkpoint_show_store_inconsistent())?
        .to_string();
    // INVARIANT: a parsed ObjectHash formats as ASCII hex of at least 40 bytes.
    let path = storage.join("objects").join(&oid[..2]).join(&oid[2..]);
    match std::fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                reason = "root_object_missing",
                "checkpoint reasoning metadata unavailable; safe summary only; run libra agent doctor"
            );
            Ok(None)
        }
        Err(_) => Err(checkpoint_show_store_inconsistent()),
        Ok(_) => load_reasoning_artifact_entries(storage, tree_oid, checkpoint_id).map(Some),
    }
}

fn load_reasoning_artifact_entries(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
) -> Result<Vec<crate::internal::ai::checkpoint_reader::ReasoningArtifactMetadata>, CliError> {
    let root = read_tree_object(storage, tree_oid).map_err(CliError::fatal)?;
    // A v1 catalog tree may point directly at the checkpoint leaf. Such
    // checkpoints predate artifact manifests and retain their safe summary.
    if tree_entry(&root, "checkpoint").is_none()
        && tree_entry(&root, "metadata.json").is_some_and(|item| item.mode == TreeItemMode::Blob)
        && tree_entry(&root, "transcript").is_some_and(|item| item.mode == TreeItemMode::Tree)
        && tree_entry(&root, "manifest.json").is_none()
        && tree_entry(&root, "reasoning").is_none()
    {
        return Ok(Vec::new());
    }
    let checkpoint_tree = subtree(storage, &root, "checkpoint").map_err(CliError::fatal)?;
    let prefix = checkpoint_id
        .get(..2)
        .ok_or_else(|| CliError::fatal(format!("checkpoint id '{checkpoint_id}' too short")))?;
    let prefix_tree = subtree(storage, &checkpoint_tree, prefix).map_err(CliError::fatal)?;
    let inner = subtree(storage, &prefix_tree, &checkpoint_id[2..]).map_err(CliError::fatal)?;
    let artifacts = reasoning_artifact_tree_oids(storage, &inner)?;
    let ordinary = checkpoint_plain_files(storage, &inner, &artifacts)?;
    let Some(manifest) = checkpoint_plain_manifest(storage, &inner, &artifacts, &ordinary)? else {
        return Ok(Vec::new());
    };
    reasoning_artifact_metadata(&manifest).map_err(Into::into)
}

#[cfg(test)]
fn load_checkpoint_manifest_metadata_only(
    storage: &Path,
    tree_oid: &str,
    checkpoint_id: &str,
) -> Result<serde_json::Value, CliError> {
    serde_json::to_value(load_reasoning_artifact_entries(
        storage,
        tree_oid,
        checkpoint_id,
    )?)
    .map_err(|_| checkpoint_show_store_inconsistent())
}

fn emit_list(page: &CheckpointListPage, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("agent_checkpoints", page, output);
    }
    if output.quiet {
        return Ok(());
    }
    if page.checkpoints.is_empty() {
        println!("(no captured checkpoints)");
        return Ok(());
    }
    println!(
        "{:<37}  {:<37}  {:<10}  {:<20}",
        "checkpoint_id", "session_id", "scope", "created_at"
    );
    for r in &page.checkpoints {
        println!(
            "{:<37}  {:<37}  {:<10}  {:<20}",
            r.checkpoint_id, r.session_id, r.scope, r.created_at
        );
    }
    if let Some(cursor) = &page.next_cursor {
        println!("(more rows available — next page: --cursor {cursor})");
    }
    Ok(())
}

fn emit_one(
    summary: &CheckpointShowSummary,
    artifacts: Option<&serde_json::Value>,
    reasoning: Option<&serde_json::Value>,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        let mut payload = serde_json::json!({
            "checkpoint": summary,
        });
        if let Some(artifacts) = artifacts {
            payload["reasoning_artifacts"] = artifacts.clone();
        }
        if let Some(reasoning) = reasoning {
            payload["reasoning"] = reasoning.clone();
        }
        return emit_json_data("agent_checkpoint", &payload, output);
    }
    if output.quiet {
        return Ok(());
    }
    println!("checkpoint_id             : {}", summary.checkpoint_id);
    println!("scope                     : {}", summary.scope.as_str());
    println!("created_at                : {}", summary.created_at);
    println!(
        "parent_snapshot_recorded  : {}",
        if summary.parent_snapshot_recorded {
            "yes"
        } else {
            "no"
        }
    );
    Ok(())
}

#[cfg(feature = "storage-sqlite")]
pub(super) async fn table_exists(
    conn: &(impl ConnectionTrait + ?Sized),
    name: &str,
) -> CliResult<bool> {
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
    use std::fs;

    use sea_orm::{ConnectOptions, Database, ExecResult};
    use tempfile::TempDir;

    use super::*;
    use crate::internal::{
        ai::checkpoint_reader::test_helpers::*,
        db::{ensure_ai_runtime_contract_schema, migration::run_builtin_migrations},
    };

    #[tokio::test]
    async fn fix_rg_scoped_01_fresh_error_mapping() {
        use std::time::{Duration, Instant};

        use crate::internal::ai::checkpoint_reader::{
            CheckpointReadBudget, CheckpointReaderError, load_checkpoint_catalog,
            resolve_fresh_checkpoint_input,
        };
        let legacy_default = checkpoint_show_store_inconsistent();
        let default_budget = CliError::from(CheckpointReaderError::Budget);
        assert_eq!(default_budget.message(), legacy_default.message());
        assert_eq!(default_budget.stable_code(), legacy_default.stable_code());
        for reader_error in [
            CheckpointReaderError::UnknownLayout,
            CheckpointReaderError::ObjectIntegrity,
            CheckpointReaderError::Budget,
        ] {
            let expected = format!(
                "checkpoint 'mapper-checkpoint' cannot be materialized as a scoped input: {reader_error}"
            );
            let error = checkpoint_scoped_reader_error("mapper-checkpoint", reader_error);
            assert_eq!(error.message(), expected);
            assert_eq!(error.stable_code(), CliError::fatal(expected).stable_code());
            assert_ne!(
                error.stable_code(),
                StableErrorCode::AgentCheckpointStoreInconsistent
            );
        }
        let role =
            checkpoint_scoped_reader_error("mapper-checkpoint", CheckpointReaderError::RoleProof);
        assert_eq!(role.message(), legacy_default.message());
        assert_eq!(role.stable_code(), legacy_default.stable_code());
        let mut failures = Vec::new();
        for shape in ["traversal_limit", "empty_leaf", "payload_cap"] {
            let (fixture, writer) = fresh_db().await;
            let tree_oid = if shape == "traversal_limit" {
                rg04_root_with_extra_tree(fixture.path(), rg04_shared_dag(fixture.path(), 13)).0
            } else {
                let leaf = if shape == "empty_leaf" {
                    crate::utils::object::write_git_object(fixture.path(), "tree", b"")
                        .expect("valid empty Git tree fixture")
                } else {
                    let bytes = vec![
                        b'p';
                        (crate::internal::ai::checkpoint_input::CHECKPOINT_INPUT_MAX_FILE_BYTES + 1)
                            as usize
                    ];
                    let blob = rg03_blob(fixture.path(), &bytes);
                    rg03_tree(
                        fixture.path(),
                        vec![TreeItem::new(TreeItemMode::Blob, blob, "large.txt".into())],
                    )
                };
                let prefix = rg03_tree(
                    fixture.path(),
                    vec![TreeItem::new(
                        TreeItemMode::Tree,
                        leaf,
                        RG03_CHECKPOINT_ID[2..].into(),
                    )],
                );
                let checkpoints = rg03_tree(
                    fixture.path(),
                    vec![TreeItem::new(
                        TreeItemMode::Tree,
                        prefix,
                        RG03_CHECKPOINT_ID[..2].into(),
                    )],
                );
                rg03_tree(
                    fixture.path(),
                    vec![TreeItem::new(
                        TreeItemMode::Tree,
                        checkpoints,
                        "checkpoint".into(),
                    )],
                )
                .to_string()
            };
            let backend = writer.get_database_backend();
            writer.execute_raw(Statement::from_string(backend,
                "INSERT INTO agent_session (session_id, agent_kind, provider_session_id, state, working_dir, metadata_json, redaction_report, started_at, last_event_at) VALUES ('mapper-fixture', 'claude_code', 'mapper-fixture', 'stopped', 'synthetic', '{}', '{}', 0, 0)"
            )).await.unwrap();
            writer.execute_raw(Statement::from_sql_and_values(backend,
                "INSERT INTO agent_checkpoint (checkpoint_id, session_id, scope, parent_commit, tree_oid, metadata_blob_oid, traces_commit, created_at) VALUES (?, 'mapper-fixture', 'committed', NULL, ?, ?, ?, 0)",
                [RG03_CHECKPOINT_ID.into(), tree_oid.clone().into(), tree_oid.clone().into(), tree_oid.into()],
            )).await.unwrap();
            writer.close().await.unwrap();
            let result = resolve_fresh_checkpoint_input(fixture.path(), RG03_CHECKPOINT_ID).await;
            let error = match result {
                Ok(_) => {
                    failures.push(format!(
                        "{shape}: unexpectedly returned materialization authority"
                    ));
                    continue;
                }
                Err(error) => checkpoint_scoped_reader_error(RG03_CHECKPOINT_ID, error),
            };
            let matched = match shape {
                "traversal_limit" => {
                    error.message() == legacy_default.message()
                        && error.stable_code() == StableErrorCode::AgentCheckpointStoreInconsistent
                }
                "empty_leaf" => {
                    error.message()
                        == format!(
                            "checkpoint '{RG03_CHECKPOINT_ID}' cannot be materialized as a scoped input: the checkpoint tree carries no files"
                        )
                        && error.stable_code() == StableErrorCode::InternalInvariant
                }
                "payload_cap" => error.message().starts_with(&format!(
                    "checkpoint '{RG03_CHECKPOINT_ID}' cannot be materialized as a scoped input: "
                )) && error.stable_code() == StableErrorCode::InternalInvariant,
                _ => unreachable!(),
            };
            eprintln!(
                "FRESH_ERROR_PHASE shape={shape} matched={matched} code={:?}",
                error.stable_code()
            );
            if !matched {
                failures.push(format!(
                    "{shape}: {} ({:?})",
                    error.message(),
                    error.stable_code()
                ));
            }
        }
        let (dir, conn) = fresh_db().await;
        let budget = CheckpointReadBudget::new(
            Instant::now() + Duration::from_secs(2),
            std::sync::Arc::new(|| false),
        );
        let error = match load_checkpoint_catalog(dir.path(), "unknown-checkpoint", &budget).await {
            Ok(_) => panic!("unknown checkpoint must not return authority"),
            Err(error) => CliError::from(error),
        };
        let expected = "no checkpoint matches id 'unknown-checkpoint'; list captured checkpoints with `libra agent checkpoint list`";
        assert_eq!(error.message(), expected);
        assert_eq!(error.stable_code(), CliError::fatal(expected).stable_code());
        assert_ne!(
            error.stable_code(),
            StableErrorCode::AgentCheckpointStoreInconsistent
        );
        conn.execute_raw(Statement::from_string(
            conn.get_database_backend(),
            "DROP TABLE agent_checkpoint",
        ))
        .await
        .unwrap();
        conn.close().await.unwrap();
        let error = match load_checkpoint_catalog(dir.path(), "unknown-checkpoint", &budget).await {
            Ok(_) => panic!("missing table must not return authority"),
            Err(error) => CliError::from(error),
        };
        let expected = "no checkpoint matches 'unknown-checkpoint': agent_checkpoint table not yet present (run `libra init`?)";
        assert_eq!(error.message(), expected);
        assert_eq!(error.stable_code(), CliError::fatal(expected).stable_code());
        assert_ne!(
            error.stable_code(),
            StableErrorCode::AgentCheckpointStoreInconsistent
        );
        assert!(
            failures.is_empty(),
            "fresh resolver compatibility failures: {failures:?}"
        );
    }

    #[test]
    fn rg04_actual_readers_reject_content_addressed_dag_before_ordinary_body_reads() {
        let dir = TempDir::new().unwrap();
        let dag = rg04_shared_dag(dir.path(), 13);
        let (root, artifact) = rg04_root_with_extra_tree(dir.path(), dag);
        let metadata = rg03_blob(dir.path(), b"{}");
        let transcript = rg03_blob(dir.path(), b"ordinary transcript");
        let ordinary = rg03_blob(dir.path(), b"ordinary DAG payload");
        let mut failures = Vec::new();
        for caller in [
            "default_transcript",
            "metadata_projection_gate",
            "skill_metadata",
            "scoped_input",
        ] {
            rg03_clear_body_reads();
            let rejected = match caller {
                "default_transcript" => load_checkpoint_transcript_bytes_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                    1024,
                )
                .is_err(),
                "metadata_projection_gate" => {
                    load_checkpoint_manifest_metadata_only(dir.path(), &root, RG03_CHECKPOINT_ID)
                        .is_err()
                }
                "skill_metadata" => load_checkpoint_metadata_blob_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                    &metadata.to_string(),
                )
                .is_err(),
                _ => resolve_checkpoint_input_spec_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                )
                .is_err(),
            };
            let reads = CHECKPOINT_BODY_READS.with(|reads| reads.borrow().clone());
            let ordinary_reads = reads
                .iter()
                .filter(|oid| {
                    [
                        metadata.to_string(),
                        transcript.to_string(),
                        ordinary.to_string(),
                    ]
                    .contains(oid)
                })
                .count();
            let artifact_reads = reads
                .iter()
                .filter(|oid| *oid == &artifact.to_string())
                .count();
            eprintln!(
                "RG04_DAG_ACTUAL_CALLER caller={caller} paths=8195 unique_DAG_trees=14 rejected={rejected} ordinary_payload_attempts={ordinary_reads} artifact_payload_attempts={artifact_reads} total_payload_attempts={}",
                reads.len()
            );
            if !rejected
                || ordinary_reads != 0
                || artifact_reads != 0
                || reads.len() > CHECKPOINT_ORDINARY_MAX_TREES + 6
            {
                failures.push(caller);
            }
        }
        assert!(
            failures.is_empty(),
            "unbounded DAG accepted/read by actual checkpoint callers: {failures:?}"
        );
    }

    #[test]
    fn rg04_traversal_limits_have_real_boundary_controls() {
        let dir = TempDir::new().unwrap();
        let blob = rg03_blob(dir.path(), b"budget ordinary body");
        let child_items = vec![
            TreeItem::new(TreeItemMode::Blob, blob, "a".into()),
            TreeItem::new(TreeItemMode::Blob, blob, "b".into()),
        ];
        let child = rg03_tree(dir.path(), child_items);
        let inner_oid = rg03_tree(
            dir.path(),
            vec![TreeItem::new(TreeItemMode::Tree, child, "dir".into())],
        );
        let inner = read_tree_object(dir.path(), &inner_oid.to_string()).unwrap();
        let child_bytes = read_tree_object_with_cap(dir.path(), &child.to_string(), 1024)
            .unwrap()
            .1;
        let artifacts = std::collections::BTreeSet::new();
        let exact = CheckpointTraversalLimits {
            entries: 3,
            files: 2,
            trees: 2,
            depth: 2,
            path_bytes: 5,
            total_path_bytes: 13,
            child_tree_bytes: child_bytes,
        };
        for axis in [
            "entries",
            "files",
            "trees",
            "depth",
            "path_bytes",
            "total_path_bytes",
            "child_tree_bytes",
        ] {
            let mut limits = exact;
            rg03_clear_body_reads();
            let accepted =
                checkpoint_plain_files_with_limits(dir.path(), &inner, &artifacts, limits).unwrap();
            assert_eq!(accepted.len(), 2, "accepted exact {axis} boundary");
            CHECKPOINT_BODY_READS.with(|reads| {
                assert!(
                    reads.borrow().contains(&child.to_string()),
                    "actual permitted tree decode"
                )
            });
            match axis {
                "entries" => limits.entries -= 1,
                "files" => limits.files -= 1,
                "trees" => limits.trees -= 1,
                "depth" => limits.depth -= 1,
                "path_bytes" => limits.path_bytes -= 1,
                "total_path_bytes" => limits.total_path_bytes -= 1,
                _ => limits.child_tree_bytes -= 1,
            }
            rg03_clear_body_reads();
            assert!(
                checkpoint_plain_files_with_limits(dir.path(), &inner, &artifacts, limits).is_err(),
                "over {axis} budget must refuse"
            );
            CHECKPOINT_BODY_READS.with(|reads| {
                assert!(
                    !reads.borrow().contains(&blob.to_string()),
                    "ordinary body0 at {axis} limit"
                );
                if matches!(axis, "trees" | "child_tree_bytes") {
                    assert!(
                        !reads.borrow().contains(&child.to_string()),
                        "rejected tree was decoded before reservation/header limit"
                    );
                }
            });
            eprintln!(
                "RG04_BUDGET_BOUNDARY axis={axis} exact_accepted=2 over_refused=true ordinary_payload_attempts=0"
            );
        }
    }

    #[test]
    fn rg04_production_bounds_reject_wide_deep_and_long_paths_before_blobs() {
        let dir = TempDir::new().unwrap();
        let blob = rg03_blob(dir.path(), b"budget body canary");
        let wide = rg03_tree(
            dir.path(),
            (0..=CHECKPOINT_ORDINARY_MAX_FILES)
                .map(|n| TreeItem::new(TreeItemMode::Blob, blob, format!("file-{n:05}")))
                .collect(),
        );
        let mut deep = rg03_tree(
            dir.path(),
            vec![TreeItem::new(TreeItemMode::Blob, blob, "leaf".into())],
        );
        for _ in 0..CHECKPOINT_ORDINARY_MAX_DEPTH {
            deep = rg03_tree(
                dir.path(),
                vec![TreeItem::new(TreeItemMode::Tree, deep, "dir".into())],
            );
        }
        let long = rg03_tree(
            dir.path(),
            vec![TreeItem::new(
                TreeItemMode::Blob,
                blob,
                "x".repeat(CHECKPOINT_ORDINARY_MAX_PATH_BYTES + 1),
            )],
        );
        let artifacts = std::collections::BTreeSet::new();
        for (shape, oid) in [
            ("wide_files", wide),
            ("deep_chain", deep),
            ("long_path", long),
        ] {
            let inner = read_tree_object(dir.path(), &oid.to_string()).unwrap();
            rg03_clear_body_reads();
            assert!(
                checkpoint_plain_files(dir.path(), &inner, &artifacts).is_err(),
                "production limit {shape}"
            );
            CHECKPOINT_BODY_READS
                .with(|reads| assert!(!reads.borrow().contains(&blob.to_string())));
            eprintln!(
                "RG04_PRODUCTION_BUDGET shape={shape} rejected=true ordinary_payload_attempts=0"
            );
        }
    }

    #[test]
    fn rg03_skill_metadata_rejects_catalog_artifact_alias_before_body_read() {
        for chunked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (root, artifact) = rg03_read_fixture(dir.path(), "normal", chunked);
            rg03_clear_body_reads();
            let result = load_checkpoint_metadata_blob_from_storage(
                dir.path(),
                RG03_CHECKPOINT_ID,
                &root,
                &artifact.to_string(),
            );
            let reads = CHECKPOINT_BODY_READS.with(|reads| reads.borrow().clone());
            eprintln!(
                "RG03_SKILL_CATALOG_ALIAS chunked={chunked} rejected={} artifact_payload_attempts={}",
                result.is_err(),
                reads
                    .iter()
                    .filter(|oid| *oid == &artifact.to_string())
                    .count()
            );
            assert!(
                result.is_err(),
                "skill catalog must not authorize a reasoning artifact"
            );
            // Only the four wrapper/leaf trees are needed to reject an
            // unbound metadata OID; no ordinary child or manifest is read.
            assert_eq!(reads.len(), 4);
            rg03_assert_no_artifact_body_reads(artifact);
        }
    }

    #[test]
    fn opencode_legacy_metadata_reader_strips_bound_fields_and_refuses_invalid_json() {
        for bytes in [
            br#"{"agent_kind":"opencode","metadata":{"anthropic":{"signature":"OG13_META_SIGNATURE"},"openai":{"reasoningEncryptedContent":"OG13_META_ENCRYPTED"}},"encrypted_content":"OG13_META_LEGACY","skill_events":[],"keep":17}"#.as_slice(),
            br#"{"agent_kind":"opencode","metadata":{"anthropic":{"signature":"OG13_META_INVALID"}}"#.as_slice(),
        ] {
            let dir = TempDir::new().unwrap();
            let metadata = rg03_blob(dir.path(), bytes);
            let transcript = rg03_blob(dir.path(), b"");
            let transcript_tree = rg03_tree(
                dir.path(),
                vec![TreeItem::new(TreeItemMode::Blob, transcript, "opencode.jsonl".into())],
            );
            let leaf = rg03_tree(
                dir.path(),
                vec![
                    TreeItem::new(TreeItemMode::Blob, metadata, "metadata.json".into()),
                    TreeItem::new(TreeItemMode::Tree, transcript_tree, "transcript".into()),
                ],
            );
            let result = load_checkpoint_metadata_blob_from_storage(
                dir.path(), RG03_CHECKPOINT_ID, &leaf.to_string(), &metadata.to_string(),
            );
            if bytes.ends_with(b"\"keep\":17}") {
                let safe = result.expect("bound legacy metadata");
                for canary in ["OG13_META_SIGNATURE", "OG13_META_ENCRYPTED", "OG13_META_LEGACY"] {
                    assert!(!safe.contains(canary));
                }
                let value: serde_json::Value = serde_json::from_str(&safe).unwrap();
                assert_eq!(value["keep"], 17);
                assert_eq!(value["skill_events"], serde_json::json!([]));
            } else {
                let error = result.expect_err("invalid ordinary metadata must be refused");
                assert!(!error.message().contains("OG13_META_INVALID"));
                assert_eq!(error.stable_code(), StableErrorCode::AgentCheckpointStoreInconsistent);
            }
        }
    }

    #[test]
    fn rg03_skill_metadata_preserves_bound_and_legacy_metadata() {
        for chunked in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let (root_oid, artifact) = rg03_read_fixture(dir.path(), "normal", chunked);
            let root = read_tree_object(dir.path(), &root_oid).unwrap();
            let checkpoints = subtree(dir.path(), &root, "checkpoint").unwrap();
            let prefix = subtree(dir.path(), &checkpoints, &RG03_CHECKPOINT_ID[..2]).unwrap();
            let leaf = subtree(dir.path(), &prefix, &RG03_CHECKPOINT_ID[2..]).unwrap();
            let metadata_oid = tree_entry(&leaf, "metadata.json").unwrap().id;
            let legacy_leaf = rg03_tree(
                dir.path(),
                leaf.tree_items
                    .into_iter()
                    .filter(|item| !matches!(item.name.as_str(), "manifest.json" | "reasoning"))
                    .collect(),
            );
            let legacy_prefix = rg03_tree(
                dir.path(),
                vec![TreeItem::new(
                    TreeItemMode::Tree,
                    legacy_leaf,
                    RG03_CHECKPOINT_ID[2..].into(),
                )],
            );
            let legacy_checkpoints = rg03_tree(
                dir.path(),
                vec![TreeItem::new(
                    TreeItemMode::Tree,
                    legacy_prefix,
                    RG03_CHECKPOINT_ID[..2].into(),
                )],
            );
            let legacy_root = rg03_tree(
                dir.path(),
                vec![TreeItem::new(
                    TreeItemMode::Tree,
                    legacy_checkpoints,
                    "checkpoint".into(),
                )],
            );
            for (layout, tree_oid) in [
                ("canonical", root_oid),
                ("legacy_direct", legacy_leaf.to_string()),
                ("legacy_wrapped", legacy_root.to_string()),
            ] {
                rg03_clear_body_reads();
                let metadata = load_checkpoint_metadata_blob_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &tree_oid,
                    &metadata_oid.to_string(),
                )
                .unwrap();
                assert_eq!(metadata, "{}");
                CHECKPOINT_BODY_READS.with(|reads| {
                    assert!(
                        reads.borrow().contains(&metadata_oid.to_string()),
                        "live ordinary metadata read hook"
                    )
                });
                rg03_assert_no_artifact_body_reads(artifact);
                eprintln!(
                    "RG03_SKILL_BOUND_POSITIVE chunked={chunked} layout={layout} metadata_body_observed=true artifact_payload_attempts=0"
                );
            }
        }
    }

    #[test]
    fn rg03_skill_metadata_rejects_wrong_roles_and_unknown_layouts_before_payload() {
        for chunked in [false, true] {
            for shape in [
                "manifest_metadata_alias",
                "metadata_body_alias",
                "manifest_body_alias",
                "unknown_reasoning",
                "reasoning_root_alias",
                "encrypted_root_alias",
                "manifest_metadata_other",
                "manifest_metadata_path",
            ] {
                let dir = tempfile::tempdir().unwrap();
                let (root, artifact) = rg03_read_fixture(dir.path(), shape, chunked);
                let metadata = rg03_blob(dir.path(), b"{}");
                rg03_clear_body_reads();
                let result = load_checkpoint_metadata_blob_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                    &metadata.to_string(),
                );
                assert!(
                    result.is_err(),
                    "skill metadata role/layout must fail closed: {shape}"
                );
                rg03_assert_no_artifact_body_reads(artifact);
                CHECKPOINT_BODY_READS.with(|reads| {
                    assert!(
                        !reads.borrow().contains(&metadata.to_string()),
                        "metadata read before binding: {shape}"
                    )
                });
                eprintln!(
                    "RG03_SKILL_ROLE_REJECTION chunked={chunked} shape={shape} metadata_payload_attempts=0 artifact_payload_attempts=0"
                );
            }
        }
    }

    #[test]
    fn rg03_default_transcript_rejects_artifact_aliases_before_body_read() {
        let mut failures = Vec::new();
        for chunked in [false, true] {
            for shape in [
                "manifest_alias",
                "tree_alias",
                "transcript_root_alias",
                "manifest_body_alias",
                "metadata_body_alias",
                "nested_tree_alias",
                "unknown_reasoning",
                "manifest_metadata_alias",
                "reasoning_root_alias",
                "encrypted_root_alias",
            ] {
                let dir = TempDir::new().unwrap();
                let (root, artifact) = rg03_read_fixture(dir.path(), shape, chunked);
                rg03_clear_body_reads();
                let result = load_checkpoint_transcript_bytes_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                    1024,
                );
                let body_reads = CHECKPOINT_BODY_READS.with(|reads| {
                    reads
                        .borrow()
                        .iter()
                        .filter(|oid| **oid == artifact.to_string())
                        .count()
                });
                eprintln!(
                    "default shape={shape} chunked={chunked} rejected={} artifact_payload_attempts={body_reads}",
                    result.is_err()
                );
                if result.is_ok() || body_reads != 0 {
                    failures.push(format!(
                        "{shape} chunked={chunked} rejected={} body_reads={body_reads}",
                        result.is_err()
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "default isolation failures: {failures:?}"
        );
    }

    #[test]
    fn rg03_scoped_input_omits_reasoning_body_and_preserves_plain_content() {
        for chunked in [false, true] {
            let dir = TempDir::new().unwrap();
            let (root, artifact) = rg03_read_fixture(dir.path(), "canonical", chunked);
            rg03_clear_body_reads();
            let spec =
                resolve_checkpoint_input_spec_from_storage(dir.path(), RG03_CHECKPOINT_ID, &root)
                    .expect("normal scoped input");
            rg03_assert_no_artifact_body_reads(artifact);
            assert!(
                spec.files
                    .iter()
                    .all(|file| !file.rel_path.starts_with("reasoning/"))
            );
            assert!(
                spec.files
                    .iter()
                    .any(|file| file.rel_path == "manifest.json")
            );
            assert!(
                spec.files
                    .iter()
                    .any(|file| file.rel_path.starts_with("transcript/"))
            );
            // The same observable hook must record a real permitted body read.
            CHECKPOINT_BODY_READS.with(|reads| assert!(reads.borrow().len() >= 7));
            let run = TempDir::new().unwrap();
            let materialized = crate::internal::ai::checkpoint_input::materialize_checkpoint_input(
                dir.path(),
                &spec,
                run.path(),
            )
            .expect("plain materialization");
            assert!(!materialized.join("reasoning").exists());
            let name = if chunked {
                "claude_code.jsonl.001"
            } else {
                "claude_code.jsonl"
            };
            assert_eq!(
                std::fs::read(materialized.join("transcript").join(name)).unwrap(),
                b"ordinary transcript"
            );
        }
    }

    #[test]
    fn rg03_scoped_input_rejects_artifact_aliases_before_body_read() {
        let mut failures = Vec::new();
        for chunked in [false, true] {
            for shape in [
                "manifest_alias",
                "tree_alias",
                "transcript_root_alias",
                "manifest_body_alias",
                "metadata_body_alias",
                "nested_tree_alias",
                "unknown_reasoning",
                "manifest_metadata_alias",
                "reasoning_root_alias",
                "encrypted_root_alias",
            ] {
                let dir = TempDir::new().unwrap();
                let (root, artifact) = rg03_read_fixture(dir.path(), shape, chunked);
                rg03_clear_body_reads();
                let result = resolve_checkpoint_input_spec_from_storage(
                    dir.path(),
                    RG03_CHECKPOINT_ID,
                    &root,
                );
                let body_reads = CHECKPOINT_BODY_READS.with(|reads| {
                    reads
                        .borrow()
                        .iter()
                        .filter(|oid| **oid == artifact.to_string())
                        .count()
                });
                eprintln!(
                    "scoped shape={shape} chunked={chunked} rejected={} artifact_payload_attempts={body_reads}",
                    result.is_err()
                );
                if result.is_ok() || body_reads != 0 {
                    failures.push(format!(
                        "{shape} chunked={chunked} rejected={} body_reads={body_reads}",
                        result.is_err()
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "scoped isolation failures: {failures:?}"
        );
    }

    #[test]
    fn rg03_metadata_show_rejects_manifest_body_alias_without_reading_it() {
        let dir = TempDir::new().unwrap();
        let (root, artifact) = rg03_read_fixture(dir.path(), "manifest_body_alias", false);
        rg03_clear_body_reads();
        assert!(
            load_checkpoint_manifest_metadata_only(dir.path(), &root, RG03_CHECKPOINT_ID).is_err()
        );
        rg03_assert_no_artifact_body_reads(artifact);
    }

    const LEGACY_BOOTSTRAP_SQL: &str = include_str!("../../../sql/sqlite_20260309_init.sql");

    /// Isolate Claude's provider-root lookup for tests that exercise the
    /// durable-identity source resolver.  The production resolver consults
    /// `LIBRA_TEST_HOME` only in tests; the named env lane prevents another
    /// test from observing this temporary provider root.
    struct TestHomeGuard {
        prior: Option<std::ffi::OsString>,
    }

    impl TestHomeGuard {
        fn set(path: &std::path::Path) -> Self {
            let prior = std::env::var_os("LIBRA_TEST_HOME");
            // SAFETY: test-only process environment mutation, restored by
            // Drop; each caller holds the serial `env` lane.
            unsafe { std::env::set_var("LIBRA_TEST_HOME", path) };
            Self { prior }
        }
    }

    impl Drop for TestHomeGuard {
        fn drop(&mut self) {
            // SAFETY: paired with `set`; this test-only guard restores the
            // prior process environment value before releasing the env lane.
            unsafe {
                match &self.prior {
                    Some(value) => std::env::set_var("LIBRA_TEST_HOME", value),
                    None => std::env::remove_var("LIBRA_TEST_HOME"),
                }
            }
        }
    }

    /// Spin up a freshly-migrated SQLite at `<dir>/libra.db`. Mirrors the
    /// fixture used by the hook runtime tests so the schema is identical
    /// to production (legacy bootstrap → AI runtime contract → registered
    /// migrations).
    async fn fresh_db() -> (TempDir, sea_orm::DatabaseConnection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("libra.db");
        std::fs::File::create(&path).unwrap();
        let url = format!("sqlite://{}", path.display());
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
        (dir, conn)
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    async fn reasoning_artifact_audit_failure_has_zero_body_reads() {
        let (temp, conn) = fresh_db().await;
        conn.execute_raw(Statement::from_string(conn.get_database_backend(),
            "CREATE TRIGGER rg03_audit_failure BEFORE INSERT ON agent_audit_log BEGIN SELECT RAISE(ABORT, 'synthetic audit failure'); END".to_owned())).await.unwrap();
        rg03_clear_body_reads();
        let destination = temp.path().join("unpublished-output");
        let args = super::super::CheckpointExportArgs {
            checkpoint_id: RG03_CHECKPOINT_ID.into(),
            allow_raw: true,
            raw: false,
            justification: Some("operator recovery".into()),
            reasoning_artifact: Some("a".repeat(64)),
            thinking: false,
            output_path: Some(destination.to_str().unwrap().to_owned()),
            force: false,
        };
        let error = export_reasoning_artifact(&conn, &args, &OutputConfig::default())
            .await
            .unwrap_err();
        assert!(error.message().contains("append audit record"));
        CHECKPOINT_BODY_READS.with(|reads| {
            assert!(
                reads.borrow().is_empty(),
                "failed audit must precede every object payload read"
            )
        });
        assert!(!destination.exists());
        conn.close().await.unwrap();
    }

    #[test]
    fn reasoning_artifact_metadata_reads_zero_body_with_positive_control() {
        let dir = TempDir::new().unwrap();
        let (root, artifact) = rg03_read_fixture(dir.path(), "canonical", false);
        rg03_clear_body_reads();
        let entries =
            load_reasoning_artifact_entries(dir.path(), &root, RG03_CHECKPOINT_ID).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].oid, artifact.to_string());
        rg03_assert_no_artifact_body_reads(artifact);
        let ordinary = load_checkpoint_transcript_bytes_from_storage(
            dir.path(),
            RG03_CHECKPOINT_ID,
            &root,
            1024,
        )
        .unwrap();
        assert_eq!(ordinary.0, b"ordinary transcript");
        rg03_assert_no_artifact_body_reads(artifact);
        CHECKPOINT_BODY_READS.with(|reads| {
            assert!(
                !reads.borrow().is_empty(),
                "observer records real permitted ordinary/proof reads"
            )
        });
    }

    #[test]
    fn reasoning_artifact_show_missing_root_keeps_legacy_summary_without_body() {
        let temp = TempDir::new().unwrap();
        let oid = "a".repeat(40);
        rg03_clear_body_reads();
        assert!(
            load_reasoning_artifact_entries_for_show(temp.path(), &oid, RG03_CHECKPOINT_ID)
                .unwrap()
                .is_none()
        );
        CHECKPOINT_BODY_READS.with(|reads| assert!(reads.borrow().is_empty()));
        let path = temp.path().join("objects").join(&oid[..2]).join(&oid[2..]);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"corrupt existing object").unwrap();
        assert!(
            load_reasoning_artifact_entries_for_show(temp.path(), &oid, RG03_CHECKPOINT_ID)
                .is_err()
        );
        CHECKPOINT_BODY_READS.with(|reads| assert!(reads.borrow().is_empty()));
        assert!(
            load_reasoning_artifact_bytes(temp.path(), &oid, RG03_CHECKPOINT_ID, &"b".repeat(64))
                .is_err()
        );
    }

    fn reasoning_export_fixture(
        storage: &Path,
        body: &[u8],
        declared_sha: &str,
        declared_len: Option<u64>,
    ) -> (String, ObjectHash) {
        let artifact = rg03_blob(storage, body);
        let metadata = rg03_blob(storage, b"{}");
        let transcript = rg03_blob(storage, b"ordinary transcript");
        let transcript_tree = rg03_tree(
            storage,
            vec![TreeItem::new(
                TreeItemMode::Blob,
                transcript,
                "claude_code.jsonl".into(),
            )],
        );
        let encrypted = rg03_tree(
            storage,
            vec![TreeItem::new(
                TreeItemMode::Blob,
                artifact,
                declared_sha.into(),
            )],
        );
        let reasoning = rg03_tree(
            storage,
            vec![TreeItem::new(
                TreeItemMode::Tree,
                encrypted,
                "encrypted".into(),
            )],
        );
        let mut entry = serde_json::json!({
            "path": format!("reasoning/encrypted/{declared_sha}"),
            "oid": artifact.to_string(), "sha256": declared_sha,
            "locator": "claude_code:msg=0/part=0/metadata=signature",
            "provider": "claude_code", "source_kind": "signature",
            "availability": "encrypted_unavailable", "decrypt_capability": "none"
        });
        if let Some(len) = declared_len {
            entry["byte_len"] = serde_json::json!(len);
        }
        let manifest = rg03_blob(storage, &serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "entries": {
                "metadata": {"path": "metadata.json", "oid": metadata.to_string()},
                "transcript": {"path": "transcript/claude_code.jsonl", "oid": transcript.to_string()}
            },
            "reasoning_artifacts": [entry]
        })).unwrap());
        let leaf = rg03_tree(
            storage,
            vec![
                TreeItem::new(TreeItemMode::Blob, metadata, "metadata.json".into()),
                TreeItem::new(TreeItemMode::Blob, manifest, "manifest.json".into()),
                TreeItem::new(TreeItemMode::Tree, transcript_tree, "transcript".into()),
                TreeItem::new(TreeItemMode::Tree, reasoning, "reasoning".into()),
            ],
        );
        let prefix = rg03_tree(
            storage,
            vec![TreeItem::new(
                TreeItemMode::Tree,
                leaf,
                RG03_CHECKPOINT_ID[2..].into(),
            )],
        );
        let checkpoints = rg03_tree(
            storage,
            vec![TreeItem::new(
                TreeItemMode::Tree,
                prefix,
                RG03_CHECKPOINT_ID[..2].into(),
            )],
        );
        (
            rg03_tree(
                storage,
                vec![TreeItem::new(
                    TreeItemMode::Tree,
                    checkpoints,
                    "checkpoint".into(),
                )],
            )
            .to_string(),
            artifact,
        )
    }

    #[test]
    fn reasoning_artifact_export_integrity_matrix() {
        use std::io::Write;

        use sha2::{Digest, Sha256};

        let digest = hex::encode(Sha256::digest(RG03_OPAQUE_BODY));
        for shape in [
            "valid",
            "legacy_size",
            "sha_mismatch",
            "size_mismatch",
            "missing",
            "oid_mismatch",
            "wrong_type",
            "wrong_header_size",
            "foreign_checkpoint",
            "undeclared_selector",
        ] {
            let temp = TempDir::new().unwrap();
            let declared_sha = if shape == "sha_mismatch" {
                "b".repeat(64)
            } else {
                digest.clone()
            };
            let declared_len = match shape {
                "legacy_size" => None,
                "size_mismatch" => Some(0),
                _ => Some(RG03_OPAQUE_BODY.len() as u64),
            };
            let (root, artifact) = reasoning_export_fixture(
                temp.path(),
                RG03_OPAQUE_BODY,
                &declared_sha,
                declared_len,
            );
            let oid = artifact.to_string();
            let object_path = temp.path().join("objects").join(&oid[..2]).join(&oid[2..]);
            match shape {
                "missing" => fs::remove_file(&object_path).unwrap(),
                "oid_mismatch" | "wrong_type" => {
                    let other = if shape == "wrong_type" {
                        let ordinary = rg03_blob(temp.path(), b"ordinary tree entry");
                        rg03_tree(
                            temp.path(),
                            vec![TreeItem::new(TreeItemMode::Blob, ordinary, "entry".into())],
                        )
                    } else {
                        rg03_blob(temp.path(), b"different ciphertext")
                    }
                    .to_string();
                    fs::copy(
                        temp.path()
                            .join("objects")
                            .join(&other[..2])
                            .join(&other[2..]),
                        &object_path,
                    )
                    .unwrap();
                }
                "wrong_header_size" => {
                    let mut encoder =
                        flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
                    write!(encoder, "blob {}\0", RG03_OPAQUE_BODY.len() + 1).unwrap();
                    encoder.write_all(RG03_OPAQUE_BODY).unwrap();
                    fs::write(&object_path, encoder.finish().unwrap()).unwrap();
                }
                _ => {}
            }
            rg03_clear_body_reads();
            let selected_checkpoint = if shape == "foreign_checkpoint" {
                "00foreign"
            } else {
                RG03_CHECKPOINT_ID
            };
            let selector = if shape == "undeclared_selector" {
                "c".repeat(64)
            } else {
                declared_sha
            };
            let result =
                load_reasoning_artifact_bytes(temp.path(), &root, selected_checkpoint, &selector);
            if matches!(shape, "valid" | "legacy_size") {
                assert_eq!(result.unwrap(), RG03_OPAQUE_BODY, "{shape}");
                CHECKPOINT_BODY_READS.with(|reads| assert!(reads.borrow().contains(&oid)));
            } else {
                let error = result.unwrap_err();
                assert!(
                    !error
                        .message()
                        .contains(std::str::from_utf8(RG03_OPAQUE_BODY).unwrap()),
                    "{shape}: payload-free error"
                );
                if matches!(
                    shape,
                    "foreign_checkpoint" | "undeclared_selector" | "wrong_type"
                ) {
                    rg03_assert_no_artifact_body_reads(artifact);
                }
            }
        }
    }

    #[test]
    fn reasoning_artifact_export_enforces_actual_byte_cap_without_truncation() {
        use sha2::{Digest, Sha256};

        let cap = crate::internal::ai::traces::REASONING_ARTIFACT_TOTAL_MAX_BYTES;
        for (extra, declared) in [(0, true), (1, true), (1, false)] {
            let temp = TempDir::new().unwrap();
            let body = vec![b'x'; usize::try_from(cap).unwrap() + extra];
            let digest = hex::encode(Sha256::digest(&body));
            let (root, artifact) = reasoning_export_fixture(
                temp.path(),
                &body,
                &digest,
                declared.then_some(body.len() as u64),
            );
            rg03_clear_body_reads();
            let result =
                load_reasoning_artifact_bytes(temp.path(), &root, RG03_CHECKPOINT_ID, &digest);
            if extra == 0 {
                assert_eq!(
                    result.unwrap(),
                    body,
                    "exact cap is a complete verified blob"
                );
            } else {
                assert!(result.is_err(), "over cap must never return a prefix");
                if declared {
                    rg03_assert_no_artifact_body_reads(artifact);
                }
            }
        }
    }

    #[test]
    fn unsafe_provider_rewind_is_explicitly_unsupported_in_json() {
        let outcome = super::TranscriptTruncationOutcome::SkippedUnsafeMutation;
        let json = outcome.as_json();
        assert_eq!(json["supported"], false);
        assert_eq!(json["applied"], false);
        assert!(
            json["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("identity-checked replacement")),
            "the output names why the provider transcript was left untouched: {json}"
        );
    }

    /// Rewind must derive the Claude source from durable identity, ignoring a
    /// conflicting legacy metadata pointer, then fail closed because no safe
    /// atomic identity-checked provider rewrite primitive is available.
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn rewind_truncate_refuses_derived_claude_source_without_safe_rewrite() {
        let (dir, conn) = fresh_db().await;
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let _home = TestHomeGuard::set(&home);
        let working_dir = dir.path().join("workspace");
        fs::create_dir(&working_dir).unwrap();
        // Create an on-disk transcript whose later line would have been
        // dropped by the retired rewrite path. It must remain intact.
        let transcript_dir = crate::internal::ai::observed_agents::claude_session_dir(&working_dir)
            .expect("LIBRA_TEST_HOME provides a Claude session directory");
        fs::create_dir_all(&transcript_dir).unwrap();
        let transcript_path = transcript_dir.join("p-1.jsonl");
        fs::write(
            &transcript_path,
            b"{\"timestamp\":\"2026-05-05T10:00:00Z\",\"text\":\"keep\"}\n\
              {\"timestamp\":\"2026-05-05T11:00:00Z\",\"text\":\"drop\"}\n",
        )
        .unwrap();
        let forged_pointer = dir.path().join("unrelated.jsonl");
        fs::write(
            &forged_pointer,
            b"{\"timestamp\":\"2099-01-01T00:00:00Z\",\"text\":\"forged\"}\n",
        )
        .unwrap();
        let metadata_json = serde_json::json!({
            "transcript_path": forged_pointer,
        })
        .to_string();
        let created_at = 0i64;

        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at
             ) VALUES ('s-1', 'claude_code', 'p-1', 'stopped', ?, ?, '{}', 0, 0)",
            [
                working_dir.to_string_lossy().to_string().into(),
                metadata_json.into(),
            ],
        ))
        .await
        .unwrap();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_checkpoint (
                checkpoint_id, session_id, scope, parent_commit, tree_oid,
                metadata_blob_oid, traces_commit, created_at
             ) VALUES ('cp-1', 's-1', 'committed', NULL, 'tree', 'meta', 'commit', ?)",
            [created_at.into()],
        ))
        .await
        .unwrap();

        let outcome =
            super::truncate_agent_transcript_for_checkpoint_with_conn(&conn, "cp-1").await;
        assert!(matches!(
            outcome,
            super::TranscriptTruncationOutcome::SkippedUnsafeMutation
        ));

        let after = fs::read_to_string(&transcript_path).unwrap();
        assert!(after.contains("\"keep\""));
        assert!(after.contains("\"drop\""));
        assert!(
            fs::read_to_string(&forged_pointer)
                .unwrap()
                .contains("\"forged\""),
            "the untrusted metadata pointer must never be used or mutated"
        );
    }

    /// A valid durable session whose provider file is absent must surface a
    /// no-source outcome rather than reviving a metadata pointer fallback.
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn rewind_truncate_skips_when_no_derived_source_is_available() {
        let (dir, conn) = fresh_db().await;
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let _home = TestHomeGuard::set(&home);
        let working_dir = dir.path().join("workspace");
        fs::create_dir(&working_dir).unwrap();
        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at
             ) VALUES ('s-2', 'claude_code', 'p-2', 'stopped', ?, '{}', '{}', 0, 0)",
            [working_dir.to_string_lossy().to_string().into()],
        ))
        .await
        .unwrap();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_checkpoint (
                checkpoint_id, session_id, scope, parent_commit, tree_oid,
                metadata_blob_oid, traces_commit, created_at
             ) VALUES ('cp-2', 's-2', 'committed', NULL, 't', 'm', 'c', 0)",
            [],
        ))
        .await
        .unwrap();

        let outcome =
            super::truncate_agent_transcript_for_checkpoint_with_conn(&conn, "cp-2").await;
        assert!(matches!(
            outcome,
            super::TranscriptTruncationOutcome::SkippedNoDerivedSource
        ));
    }

    /// Dry-run must remain faithful to the fail-closed apply policy even when
    /// a derived Claude source exists and legacy metadata names another file.
    #[tokio::test]
    #[serial_test::serial(env)]
    async fn lookup_truncation_support_is_false_without_safe_mutation_primitive() {
        let (dir, conn) = fresh_db().await;
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let _home = TestHomeGuard::set(&home);
        let working_dir = dir.path().join("workspace");
        fs::create_dir(&working_dir).unwrap();
        let backend = conn.get_database_backend();

        let transcript_dir = crate::internal::ai::observed_agents::claude_session_dir(&working_dir)
            .expect("LIBRA_TEST_HOME provides a Claude session directory");
        fs::create_dir_all(&transcript_dir).unwrap();
        let transcript_path = transcript_dir.join("p-0.jsonl");
        fs::write(&transcript_path, b"").unwrap();
        let path_meta = serde_json::json!({
            "transcript_path": dir.path().join("forged.jsonl"),
        })
        .to_string();

        // Even Claude Code plus a valid derived source cannot report support
        // until an atomic identity-checked rewrite primitive exists.
        for (idx, (kind, meta)) in [
            ("claude_code", path_meta.as_str()), // derived source exists
            ("claude_code", "{}"),               // skipped (no derived file)
            ("cursor", path_meta.as_str()),      // skipped (kind)
            ("cursor", "{}"),                    // skipped (both)
        ]
        .iter()
        .enumerate()
        {
            let session_id = format!("s-{idx}");
            let provider_session_id = format!("p-{idx}");
            let checkpoint_id = format!("cp-{idx}");
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_session (
                    session_id, agent_kind, provider_session_id, state, working_dir,
                    metadata_json, redaction_report, started_at, last_event_at
                 ) VALUES (?, ?, ?, 'stopped', ?, ?, '{}', 0, 0)",
                [
                    session_id.clone().into(),
                    (*kind).into(),
                    provider_session_id.into(),
                    working_dir.to_string_lossy().to_string().into(),
                    (*meta).into(),
                ],
            ))
            .await
            .unwrap();
            conn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO agent_checkpoint (
                    checkpoint_id, session_id, scope, parent_commit, tree_oid,
                    metadata_blob_oid, traces_commit, created_at
                 ) VALUES (?, ?, 'committed', NULL, 't', 'm', 'c', 0)",
                [checkpoint_id.clone().into(), session_id.into()],
            ))
            .await
            .unwrap();

            let supported = super::lookup_truncation_support(&conn, &checkpoint_id)
                .await
                .unwrap();
            let expected = false;
            assert_eq!(
                supported, expected,
                "case {idx} (kind={kind}, meta={meta}) supported={supported}, expected={expected}"
            );
        }
    }

    /// When `agent_kind` isn't `claude_code` (e.g. preview adapters that
    /// have no truncator yet), the helper must report
    /// `SkippedUnsupportedKind` so the operator knows the transcript
    /// was deliberately not touched.
    #[tokio::test]
    async fn rewind_truncate_skips_unsupported_agent_kind() {
        let (_dir, conn) = fresh_db().await;

        let backend = conn.get_database_backend();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at
             ) VALUES ('s-3', 'cursor', 'p-3', 'stopped', '/tmp', '{}', '{}', 0, 0)",
            [],
        ))
        .await
        .unwrap();
        conn.execute_raw(Statement::from_sql_and_values(
            backend,
            "INSERT INTO agent_checkpoint (
                checkpoint_id, session_id, scope, parent_commit, tree_oid,
                metadata_blob_oid, traces_commit, created_at
             ) VALUES ('cp-3', 's-3', 'committed', NULL, 't', 'm', 'c', 0)",
            [],
        ))
        .await
        .unwrap();

        let outcome =
            super::truncate_agent_transcript_for_checkpoint_with_conn(&conn, "cp-3").await;
        match outcome {
            super::TranscriptTruncationOutcome::SkippedUnsupportedKind => {}
            other => panic!("expected SkippedUnsupportedKind, got {:?}", other.as_json()),
        }
    }

    /// A corrupt catalog identity must be surfaced as a failed truncation,
    /// not silently decoded as an empty path/source and reported as a safe
    /// skip. SQLite permits a BLOB in a TEXT-affinity column, which models a
    /// malformed durable row from a damaged or manually edited catalog.
    #[tokio::test]
    async fn rewind_truncate_reports_corrupt_durable_identity_field() {
        let (_dir, conn) = fresh_db().await;
        let backend = conn.get_database_backend();

        conn.execute_raw(Statement::from_string(
            backend,
            "INSERT INTO agent_session (
                session_id, agent_kind, provider_session_id, state, working_dir,
                metadata_json, redaction_report, started_at, last_event_at
             ) VALUES (
                's-corrupt', 'claude_code', 'p-corrupt', 'stopped', X'FF',
                '{}', '{}', 0, 0
             )"
            .to_string(),
        ))
        .await
        .unwrap();
        conn.execute_raw(Statement::from_string(
            backend,
            "INSERT INTO agent_checkpoint (
                checkpoint_id, session_id, scope, parent_commit, tree_oid,
                metadata_blob_oid, traces_commit, created_at
             ) VALUES (
                'cp-corrupt', 's-corrupt', 'committed', NULL, 't', 'm', 'c', 0
             )"
            .to_string(),
        ))
        .await
        .unwrap();

        let outcome =
            super::truncate_agent_transcript_for_checkpoint_with_conn(&conn, "cp-corrupt").await;
        match outcome {
            super::TranscriptTruncationOutcome::Failed => {}
            other => panic!(
                "expected corrupt catalog failure, got {:?}",
                other.as_json()
            ),
        }
    }

    // -----------------------------------------------------------------
    // AG-20 keyset pagination helpers
    // -----------------------------------------------------------------

    /// The opaque cursor round-trips `(timestamp, id)` losslessly,
    /// including ids that themselves contain `:` separators.
    #[test]
    fn page_cursor_round_trips() {
        for (timestamp, id) in [
            (0i64, "a"),
            (1_783_206_712, "85ae75d2-4c53-465a-b890-a9f861a50cc7"),
            (-5, "claude__sess:with:colons"),
        ] {
            let cursor = super::encode_page_cursor(timestamp, id);
            let (got_ts, got_id) = super::decode_page_cursor(&cursor).expect("round trip");
            assert_eq!(got_ts, timestamp);
            assert_eq!(got_id, id);
        }
    }

    /// Every malformation class fails closed with one actionable usage
    /// error naming `--cursor` — never a silent restart of the listing.
    #[test]
    fn page_cursor_rejects_malformed_values() {
        use base64::{Engine as _, engine::general_purpose::STANDARD};
        let cases = [
            "not-base64!!".to_string(),               // invalid base64
            STANDARD.encode("v2:1:x"),                // wrong version tag
            STANDARD.encode("v1:notanumber:x"),       // non-numeric timestamp
            STANDARD.encode("v1:12"),                 // missing id separator
            STANDARD.encode("v1:12:"),                // empty id
            STANDARD.encode([0xffu8, 0xfe, 0x00, 1]), // not UTF-8
        ];
        for cursor in cases {
            let err = super::decode_page_cursor(&cursor)
                .expect_err(&format!("cursor '{cursor}' must be rejected"));
            assert!(
                err.to_string().contains("--cursor"),
                "error must name --cursor: {err}"
            );
        }
    }

    /// Limit semantics: default 50, `0` → 1 (no note), `500` accepted
    /// as-is, anything above 500 clamps and produces a stderr note.
    #[test]
    fn page_limit_defaults_clamps_and_floors() {
        assert_eq!(super::resolve_page_limit(None), (50, None));
        assert_eq!(super::resolve_page_limit(Some(0)), (1, None));
        assert_eq!(super::resolve_page_limit(Some(7)), (7, None));
        assert_eq!(super::resolve_page_limit(Some(500)), (500, None));
        let (limit, note) = super::resolve_page_limit(Some(501));
        assert_eq!(limit, 500);
        let note = note.expect("clamp must produce a note");
        assert!(note.contains("501") && note.contains("500"), "{note}");
        let (limit, note) = super::resolve_page_limit(Some(u64::MAX));
        assert_eq!(limit, 500);
        assert!(note.is_some());
    }

    /// AG-20 index-hit guard on the REAL SQL builders (plan.md A5
    /// validation): every cursored page query must be a pure index SEARCH
    /// on the 2026070802 pagination indexes — no `SCAN <table>` without
    /// an index and no temp B-tree sort step.
    #[tokio::test]
    async fn paginated_list_queries_hit_keyset_indexes() {
        let (_dir, conn) = fresh_db().await;
        let backend = conn.get_database_backend();
        let cursor_values = |id: &str| -> Vec<sea_orm::Value> {
            vec![
                100i64.into(),
                100i64.into(),
                id.to_string().into(),
                51i64.into(),
            ]
        };
        let cases: Vec<(String, Vec<sea_orm::Value>, &str, &str)> = vec![
            (
                super::checkpoint_page_sql(false, true),
                cursor_values("cp"),
                "idx_agent_checkpoint_created_paging",
                "agent_checkpoint",
            ),
            (
                super::super::session::session_page_sql(false, false, true),
                cursor_values("sess"),
                "idx_agent_session_started_paging",
                "agent_session",
            ),
        ];
        for (sql, values, index_name, table) in cases {
            let rows = conn
                .query_all_raw(Statement::from_sql_and_values(
                    backend,
                    format!("EXPLAIN QUERY PLAN {sql}"),
                    values,
                ))
                .await
                .expect("explain query plan");
            let plan = rows
                .iter()
                .map(|row| row.try_get_by::<String, _>("detail").unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                plan.contains(index_name),
                "plan for `{sql}` must use {index_name}, got:\n{plan}"
            );
            assert!(
                !plan.contains("TEMP B-TREE"),
                "plan for `{sql}` must not sort via temp B-tree, got:\n{plan}"
            );
            assert!(
                !plan.contains(&format!("SCAN {table}\n"))
                    && !plan.ends_with(&format!("SCAN {table}")),
                "plan for `{sql}` must not full-scan {table}, got:\n{plan}"
            );
        }
    }
}
