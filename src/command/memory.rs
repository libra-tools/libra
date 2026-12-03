//! `libra memory` — the deterministic Agent development-history projection.
//!
//! DM-03 registers the public command surface; DM-11 delivers the read-only
//! behavior. Every subcommand is `ReadOnly` (verified by
//! `memory_writes_no_operation_row`) and never answers from a stale projection
//! (ADR-DM-10): `status`/`list`/`show` fail-closed with `LBR-MEMORY-001` unless
//! `--allow-stale` is passed, in which case the `--json` envelope marks
//! `"stale": true` and human output prints a banner.
//!
//! The command never introduces new behavior outside `src/internal/ai/memory/`:
//! it is the read/rebuild face on top of the GC-DM-01 zero-authority projection
//! (DM-01/DM-10/DM-02/DM-13). `--json` output is deterministic and never
//! contains host-absolute paths (ER-11).

use std::ffi::OsString;

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::{
    internal::{
        ai::memory::{
            DEFAULT_RECALL_LIMIT, EpisodeView, MAX_RECALL_LIMIT, MemoryError, list_episodes,
            list_episodes_with_store, projection_is_stale_with_capture,
            projection_is_stale_with_stores, read_episode, read_episode_with_store,
            read_status_with_capture, read_status_with_stores, rebuild_all, rebuild_all_with_store,
            recall_by_path, recall_by_path_with_store, render_recall_hit_human,
            resolve_current_head_tree,
        },
        config::ConfigKv,
        db,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

pub const MEMORY_EXAMPLES: &str = "\
EXAMPLES:
    libra memory status                    Show the projection freshness / horizon state
    libra memory list                      List derived memory episodes in the window
    libra memory show <id>                 Show a single derived memory episode
    libra memory recall --path <path>      Recall episodes for a path with read-time drift
    libra memory rebuild                   Rebuild the zero-authority projection (GC-DM-01)
    libra --json memory status             Structured JSON envelope for agents

NOTES:
    The projection is zero-authority and fully rebuildable. Read subcommands
    refuse to answer from a stale projection (ADR-DM-10); pass --allow-stale
    to read anyway, which marks \"stale\": true in the JSON envelope.";

/// Inspect / rebuild the deterministic Agent development-history projection.
#[derive(Parser, Debug)]
#[command(after_help = MEMORY_EXAMPLES)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub command: MemoryCommand,

    /// Answer from the projection even when it is stale (ADR-DM-10).
    #[arg(long, global = true)]
    pub allow_stale: bool,
}

/// Read-only subcommands; behavior is DM-11 / DM-04 / DM-05.
#[derive(Subcommand, Debug)]
pub enum MemoryCommand {
    /// Report projection freshness / horizon state.
    Status,
    /// List derived memory episodes in the current window.
    List,
    /// Show a single derived memory episode.
    Show {
        /// The Episode id.
        #[arg(value_name = "EPISODE_ID")]
        episode_id: String,
        /// Reveal secrets / long bodies.
        #[arg(long)]
        reveal: bool,
    },
    /// Recall memory episodes touching a code path with read-time drift.
    Recall {
        /// Repository-relative code path (raw Unix bytes preserved).
        #[arg(
            long,
            value_name = "PATH",
            value_parser = clap::builder::OsStringValueParser::new()
        )]
        path: OsString,
        /// Maximum number of recalled episodes (and drift checks) to return.
        #[arg(long, default_value_t = DEFAULT_RECALL_LIMIT)]
        limit: usize,
    },
    /// Rebuild the zero-authority projection.
    Rebuild,
}

fn os_str_to_raw_bytes(value: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        value.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        value.to_string_lossy().into_owned().into_bytes()
    }
}

fn validate_cli_recall_limit(limit: usize) -> CliResult<()> {
    if limit == 0 || limit > MAX_RECALL_LIMIT {
        return Err(CliError::failure(format!(
            "invalid --limit value '{limit}': expected an integer between 1 and {MAX_RECALL_LIMIT}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

/// Resolve the repository database connection and repo id, then dispatch.
///
/// Wraps the real implementation in `execute_safe` so the `output` config
/// (notably `--json`) and any `--allow-stale` flag flow to the subcommands.
pub async fn execute(args: MemoryArgs) -> CliResult<()> {
    execute_safe(args, &OutputConfig::default()).await
}

pub async fn execute_safe(args: MemoryArgs, output: &OutputConfig) -> CliResult<()> {
    if let MemoryCommand::Recall { limit, .. } = &args.command {
        validate_cli_recall_limit(*limit)?;
    }
    if util::require_repo().is_err() {
        return Err(CliError::repo_not_found());
    }
    match crate::storage::runtime::detect_current_repo_backend() {
        Ok(crate::storage::StorageBackendKind::Redb) => {
            let repo_id = ConfigKv::get("libra.repoid")
                .await
                .map_err(|e| CliError::fatal(format!("failed to read repository id: {e}")))?
                .map(|entry| entry.value)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    CliError::fatal("repository id is missing")
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_hint("run 'libra init' to initialize repository metadata")
                })?;
            match args.command {
                MemoryCommand::Status => status_redb(&repo_id, args.allow_stale, output).await,
                MemoryCommand::List => list_redb(&repo_id, args.allow_stale, output).await,
                MemoryCommand::Show { episode_id, reveal } => {
                    show_redb(&repo_id, &episode_id, reveal, args.allow_stale, output).await
                }
                MemoryCommand::Recall { path, limit } => {
                    let raw_path = os_str_to_raw_bytes(path.as_os_str());
                    recall_redb(&repo_id, &raw_path, limit, args.allow_stale, output).await
                }
                MemoryCommand::Rebuild => rebuild_redb(&repo_id, output).await,
            }
        }
        Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => {
            let (connection, capture_conn) = open_repo_and_capture_dbs().await?;
            let repo_id = current_repo_id(&connection).await?;
            let effective_capture = capture_conn.as_ref().unwrap_or(&connection);

            match args.command {
                MemoryCommand::Status => {
                    status(
                        &connection,
                        effective_capture,
                        &repo_id,
                        args.allow_stale,
                        output,
                    )
                    .await
                }
                MemoryCommand::List => {
                    list(
                        &connection,
                        effective_capture,
                        &repo_id,
                        args.allow_stale,
                        output,
                    )
                    .await
                }
                MemoryCommand::Show { episode_id, reveal } => {
                    show(
                        &connection,
                        effective_capture,
                        &repo_id,
                        &episode_id,
                        reveal,
                        args.allow_stale,
                        output,
                    )
                    .await
                }
                MemoryCommand::Recall { path, limit } => {
                    let raw_path = os_str_to_raw_bytes(path.as_os_str());
                    recall(
                        &connection,
                        effective_capture,
                        &repo_id,
                        &raw_path,
                        limit,
                        args.allow_stale,
                        output,
                    )
                    .await
                }
                MemoryCommand::Rebuild => {
                    rebuild(&connection, effective_capture, &repo_id, output).await
                }
            }
        }
    }
}

async fn open_optional_capture_store_redb()
-> CliResult<Option<std::sync::Arc<dyn crate::storage::CaptureStore>>> {
    #[cfg(feature = "storage-redb")]
    {
        let storage = crate::storage::runtime::current_repo_storage_dir()
            .map_err(|e| CliError::fatal(format!("failed to resolve repository storage: {e}")))?;
        let capture_path = crate::storage::runtime::resolve_repo_capture_redb_path(&storage)
            .map_err(|e| CliError::fatal(format!("failed to resolve capture store path: {e}")))?;
        if !capture_path.exists() {
            return Ok(None);
        }
        let store = crate::storage::runtime::open_capture_store_read_only(&storage)
            .await
            .map_err(|e| CliError::fatal(format!("failed to open redb capture store: {e}")))?;
        Ok(Some(store))
    }
    #[cfg(not(feature = "storage-redb"))]
    {
        Ok(None)
    }
}

async fn status_redb(repo_id: &str, allow_stale: bool, output: &OutputConfig) -> CliResult<()> {
    let state_store = crate::storage::runtime::open_current_git_state_store_read_only()
        .await
        .map_err(|e| CliError::fatal(format!("failed to open redb memory store: {e}")))?;
    let capture_store = open_optional_capture_store_redb().await?;
    let projection =
        read_status_with_stores(state_store.as_ref(), capture_store.as_deref(), repo_id)
            .await
            .map_err(|e| map_memory_error("failed to read memory projection status", e))?;
    let Some(projection) = projection else {
        let report = StatusOutput {
            schema_version: 0,
            stale: true,
            selector_version: crate::internal::ai::memory::EPISODE_SELECTOR_VERSION,
            rules_version: 0,
            horizon_truncated: false,
            revoked_count: 0,
            aged_out_count: 0,
            rebuilt_at: 0,
        };
        return emit_status(report, true, allow_stale, output);
    };
    let stale = !projection.is_fresh;
    if stale && !allow_stale {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }
    let report = StatusOutput {
        schema_version: projection.schema_version,
        stale,
        selector_version: crate::internal::ai::memory::EPISODE_SELECTOR_VERSION,
        rules_version: projection.rules_version,
        horizon_truncated: projection.horizon_truncated,
        revoked_count: projection.revoked_count,
        aged_out_count: projection.aged_out_count,
        rebuilt_at: projection.rebuilt_at,
    };
    emit_status(report, stale, allow_stale, output)
}

async fn list_redb(repo_id: &str, allow_stale: bool, output: &OutputConfig) -> CliResult<()> {
    let state_store = crate::storage::runtime::open_current_git_state_store_read_only()
        .await
        .map_err(|e| CliError::fatal(format!("failed to open redb memory store: {e}")))?;
    let capture_store = open_optional_capture_store_redb().await?;
    let stale =
        projection_is_stale_with_stores(state_store.as_ref(), capture_store.as_deref(), repo_id)
            .await
            .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    if let Some(true) = stale
        && !allow_stale
    {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }
    let rows = list_episodes_with_store(state_store.as_ref(), repo_id)
        .await
        .map_err(|e| map_memory_error("failed to list memory episodes", e))?;
    let report = ListOutput {
        episodes: rows.iter().map(EpisodeView::from_episode).collect(),
    };
    if output.is_json() {
        return emit_json_data("memory", &report, output);
    }
    if output.quiet {
        return Ok(());
    }
    for episode in &report.episodes {
        println!(
            "{}\t{}\t{}",
            episode.episode_id, episode.source_kind, episode.title
        );
    }
    Ok(())
}

async fn show_redb(
    repo_id: &str,
    episode_id: &str,
    reveal: bool,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let state_store = crate::storage::runtime::open_current_git_state_store_read_only()
        .await
        .map_err(|e| CliError::fatal(format!("failed to open redb memory store: {e}")))?;
    let capture_store = open_optional_capture_store_redb().await?;
    let episode = read_episode_with_store(state_store.as_ref(), repo_id, episode_id)
        .await
        .map_err(|e| map_memory_error("failed to read memory episode", e))?;
    let Some(episode) = episode else {
        return Err(CliError::failure(format!(
            "memory episode '{episode_id}' not found in this repository"
        ))
        .with_stable_code(StableErrorCode::MemoryEpisodeNotFound)
        .with_hint("run 'libra memory list' to see available episode ids"));
    };
    let stale =
        projection_is_stale_with_stores(state_store.as_ref(), capture_store.as_deref(), repo_id)
            .await
            .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    if let Some(true) = stale
        && !allow_stale
    {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }
    let view = EpisodeView::from_episode(&episode);
    if output.is_json() {
        return emit_json_data("memory", &view, output);
    }
    if output.quiet {
        return Ok(());
    }
    print_episode_human(&view, reveal);
    Ok(())
}

async fn recall_redb(
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    validate_cli_recall_limit(limit)?;
    let state_store = crate::storage::runtime::open_current_git_state_store_read_only()
        .await
        .map_err(|e| CliError::fatal(format!("failed to open redb memory store: {e}")))?;
    let capture_store = open_optional_capture_store_redb().await?;
    let stale_opt =
        projection_is_stale_with_stores(state_store.as_ref(), capture_store.as_deref(), repo_id)
            .await
            .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    let stale = stale_opt.unwrap_or(false);
    if stale && !allow_stale {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }
    let (storage, head_tree) = resolve_current_head_tree()
        .await
        .map_err(|e| map_memory_error("failed to resolve HEAD tree for drift", e))?;
    let result = recall_by_path_with_store(
        state_store.as_ref(),
        repo_id,
        query_path,
        limit,
        stale,
        &storage,
        head_tree.as_ref(),
        None,
    )
    .await
    .map_err(|e| map_memory_error("memory recall failed", e))?;
    emit_recall_result(result, output)
}

async fn rebuild_redb(repo_id: &str, output: &OutputConfig) -> CliResult<()> {
    let horizon = match ConfigKv::get("memory.horizon").await {
        Ok(Some(entry)) => entry
            .value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                CliError::failure(format!(
                    "invalid memory.horizon value '{}': expected a positive integer",
                    entry.value
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?,
        Ok(None) => DEFAULT_HORIZON,
        Err(error) => {
            return Err(
                CliError::failure(format!("failed to read memory.horizon: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    };
    let state_store = crate::storage::runtime::open_current_git_state_store_read_write()
        .await
        .map_err(|e| CliError::fatal(format!("failed to open redb memory store: {e}")))?;
    let capture_store = open_optional_capture_store_redb().await?;
    let report = rebuild_all_with_store(
        state_store.as_ref(),
        capture_store.as_deref(),
        repo_id,
        horizon,
    )
    .await
    .map_err(|e| map_memory_error("memory rebuild failed", e))?;
    if output.is_json() {
        return emit_json_data("memory", &report, output);
    }
    if output.quiet {
        return Ok(());
    }
    println!("memory projection rebuilt");
    println!("projected:         {}", report.projected);
    println!("horizon_truncated: {}", report.horizon_truncated);
    println!("revoked_count:     {}", report.revoked_count);
    println!("aged_out_count:    {}", report.aged_out_count);
    Ok(())
}

/// Open the SQLite repository database and, when present, `.libra/private/capture.db`
/// without creating a missing capture database on read-only commands.
async fn open_repo_and_capture_dbs() -> CliResult<(
    sea_orm::DatabaseConnection,
    Option<sea_orm::DatabaseConnection>,
)> {
    let storage = util::try_get_storage_path(None).map_err(|error| {
        CliError::repo_not_found()
            .with_hint(format!("failed to resolve repository storage: {error}"))
    })?;
    match crate::storage::runtime::detect_repo_backend(&storage) {
        Ok(crate::storage::StorageBackendKind::Redb) => Err(CliError::failure(
            "SQLite repository database is unavailable on a redb repository; use Redb memory helpers",
        )),
        Ok(crate::storage::StorageBackendKind::Sqlite) => {
            let db_path = storage.join(util::DATABASE);
            let repo_conn = db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|error| {
                    CliError::failure(format!(
                        "failed to open repository database {}: {error}",
                        db_path.display()
                    ))
                })?;
            let capture_path = storage.join("private").join("capture.db");
            let capture_conn = if capture_path.is_file() {
                Some(
                    db::get_db_conn_instance_for_path(&capture_path)
                        .await
                        .map_err(|error| {
                            CliError::failure(format!(
                                "failed to open capture database {}: {error}",
                                capture_path.display()
                            ))
                        })?,
                )
            } else {
                None
            };
            Ok((repo_conn, capture_conn))
        }
        Err(error) => Err(CliError::failure(format!(
            "failed to detect repository backend: {error}"
        ))),
    }
}

/// Resolve the repository id (`libra.repoid`), mirroring `libra op`.
async fn current_repo_id<C: sea_orm::ConnectionTrait>(connection: &C) -> CliResult<String> {
    ConfigKv::get_with_conn(connection, "libra.repoid")
        .await
        .map_err(|e| CliError::fatal(format!("failed to read repository id: {e}")))?
        .map(|entry| entry.value)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            CliError::fatal("repository id is missing")
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra init' to initialize repository metadata")
        })
}

/// Map a memory-layer error into a user-friendly CLI error.
fn map_memory_error(context: &str, error: MemoryError) -> CliError {
    CliError::fatal(format!("{context}: {error}"))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_hint("run 'libra memory rebuild' to re-derive the projection")
}

#[derive(Debug, Serialize)]
struct StatusOutput {
    schema_version: i64,
    stale: bool,
    selector_version: i64,
    rules_version: i64,
    horizon_truncated: bool,
    revoked_count: i64,
    aged_out_count: i64,
    rebuilt_at: i64,
}

async fn status(
    connection: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    repo_id: &str,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let projection = read_status_with_capture(connection, Some(capture_conn), repo_id)
        .await
        .map_err(|e| map_memory_error("failed to read memory projection status", e))?;
    let Some(projection) = projection else {
        // No projection yet — that is the "never built" state, which is stale
        // by construction but not an error; report it as a baseline.
        let report = StatusOutput {
            schema_version: 0,
            stale: true,
            selector_version: crate::internal::ai::memory::EPISODE_SELECTOR_VERSION,
            rules_version: 0,
            horizon_truncated: false,
            revoked_count: 0,
            aged_out_count: 0,
            rebuilt_at: 0,
        };
        return emit_status(report, true, allow_stale, output);
    };

    let stale = !projection.is_fresh;
    if stale && !allow_stale {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }

    let report = StatusOutput {
        schema_version: projection.schema_version,
        stale,
        selector_version: crate::internal::ai::memory::EPISODE_SELECTOR_VERSION,
        rules_version: projection.rules_version,
        horizon_truncated: projection.horizon_truncated,
        revoked_count: projection.revoked_count,
        aged_out_count: projection.aged_out_count,
        rebuilt_at: projection.rebuilt_at,
    };
    emit_status(report, stale, allow_stale, output)
}

fn emit_status(
    report: StatusOutput,
    stale: bool,
    _allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("memory", &report, output);
    }
    if output.quiet {
        return Ok(());
    }
    if stale {
        println!("memory projection is stale");
    }
    println!("schema_version:   {}", report.schema_version);
    println!("selector_version: {}", report.selector_version);
    println!("rules_version:    {}", report.rules_version);
    println!("horizon_truncated: {}", report.horizon_truncated);
    println!("revoked_count:     {}", report.revoked_count);
    println!("aged_out_count:    {}", report.aged_out_count);
    println!("rebuilt_at:        {}", report.rebuilt_at);
    Ok(())
}

fn emit_recall_result(
    result: crate::internal::ai::memory::RecallResult,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("memory", &result, output);
    }
    if output.quiet {
        return Ok(());
    }
    if result.stale {
        println!("memory projection is stale");
    }
    for hit in &result.hits {
        println!("{}", render_recall_hit_human(hit));
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct ListOutput {
    episodes: Vec<EpisodeView>,
}

async fn list(
    connection: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    repo_id: &str,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let episodes = list_episodes(connection, repo_id)
        .await
        .map_err(|e| map_memory_error("failed to list memory episodes", e))?;

    // Fail-closed when there is a projection but it is stale. If there is no
    // projection at all (nothing derived yet), list an empty window gracefully.
    let stale = projection_is_stale_with_capture(connection, Some(capture_conn), repo_id)
        .await
        .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    if let Some(true) = stale
        && !allow_stale
    {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }

    let report = ListOutput {
        episodes: episodes.iter().map(EpisodeView::from_episode).collect(),
    };
    if output.is_json() {
        return emit_json_data("memory", &report, output);
    }
    if output.quiet {
        return Ok(());
    }
    for episode in &report.episodes {
        println!(
            "{}\t{}\t{}",
            episode.episode_id, episode.source_kind, episode.title
        );
    }
    Ok(())
}

async fn show(
    connection: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    repo_id: &str,
    episode_id: &str,
    reveal: bool,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let episode = read_episode(connection, repo_id, episode_id)
        .await
        .map_err(|e| map_memory_error("failed to read memory episode", e))?;
    let Some(episode) = episode else {
        return Err(CliError::failure(format!(
            "memory episode '{episode_id}' not found in this repository"
        ))
        .with_stable_code(StableErrorCode::MemoryEpisodeNotFound)
        .with_hint("run 'libra memory list' to see available episode ids"));
    };

    // Fail-closed when stale, unless --allow-stale.
    let stale = projection_is_stale_with_capture(connection, Some(capture_conn), repo_id)
        .await
        .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    if let Some(true) = stale
        && !allow_stale
    {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }

    let view = EpisodeView::from_episode(&episode);
    if output.is_json() {
        return emit_json_data("memory", &view, output);
    }
    if output.quiet {
        return Ok(());
    }
    print_episode_human(&view, reveal);
    Ok(())
}

async fn recall(
    connection: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    allow_stale: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    validate_cli_recall_limit(limit)?;
    let stale_opt = projection_is_stale_with_capture(connection, Some(capture_conn), repo_id)
        .await
        .map_err(|e| map_memory_error("failed to check memory projection freshness", e))?;
    let stale = stale_opt.unwrap_or(false);
    if stale && !allow_stale {
        return Err(CliError::failure(
            "the memory projection is stale; run 'libra memory rebuild' or pass --allow-stale",
        )
        .with_stable_code(StableErrorCode::MemoryProjectionStale)
        .with_hint("run 'libra memory rebuild' to refresh the projection"));
    }
    let (storage, head_tree) = resolve_current_head_tree()
        .await
        .map_err(|e| map_memory_error("failed to resolve HEAD tree for drift", e))?;
    let result = recall_by_path(
        connection,
        repo_id,
        query_path,
        limit,
        stale,
        &storage,
        head_tree.as_ref(),
        None,
    )
    .await
    .map_err(|e| map_memory_error("memory recall failed", e))?;
    emit_recall_result(result, output)
}

fn print_episode_human(view: &EpisodeView, reveal: bool) {
    println!("episode_id:  {}", view.episode_id);
    println!("source_kind: {}", view.source_kind);
    println!("outcome:     {}", view.outcome);
    println!("title:       {}", view.title);
    if reveal || !view.body.is_empty() {
        println!("body:        {}", view.body);
    } else {
        println!("body:        (use --reveal for full body)");
    }
    if !view.citations.is_empty() {
        let rendered: Vec<String> = view
            .citations
            .iter()
            .map(|c| format!("{}:{} ({})", c.kind, c.ref_id, c.resolution_status))
            .collect();
        println!("citations:   {}", rendered.join(", "));
    }
    let temporal: Vec<_> = view.evidence.iter().filter(|e| e.is_temporal()).collect();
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
        println!("temporal:    {}", rendered.join(", "));
    }
    if !view.paths.is_empty() {
        let rendered: Vec<&str> = view.paths.iter().map(|p| p.code_path.as_str()).collect();
        println!("paths:       {}", rendered.join(", "));
    }
}

async fn rebuild(
    connection: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    repo_id: &str,
    output: &OutputConfig,
) -> CliResult<()> {
    let horizon = memory_horizon(connection).await?;
    let report = rebuild_all(connection, Some(capture_conn), repo_id, horizon)
        .await
        .map_err(|e| map_memory_error("memory rebuild failed", e))?;
    if output.is_json() {
        return emit_json_data("memory", &report, output);
    }
    if output.quiet {
        return Ok(());
    }
    println!("memory projection rebuilt");
    println!("projected:         {}", report.projected);
    println!("horizon_truncated: {}", report.horizon_truncated);
    println!("revoked_count:     {}", report.revoked_count);
    println!("aged_out_count:    {}", report.aged_out_count);
    Ok(())
}

/// Read `memory.horizon` (default 5000), clamped to a sane positive bound.
async fn memory_horizon(connection: &sea_orm::DatabaseConnection) -> CliResult<usize> {
    match ConfigKv::get_with_conn(connection, "memory.horizon").await {
        Ok(Some(entry)) => entry
            .value
            .trim()
            .parse::<usize>()
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                CliError::failure(format!(
                    "invalid memory.horizon value '{}': expected a positive integer",
                    entry.value
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            }),
        Ok(None) => Ok(DEFAULT_HORIZON),
        Err(error) => Err(
            CliError::failure(format!("failed to read memory.horizon: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

const DEFAULT_HORIZON: usize = 5000;
